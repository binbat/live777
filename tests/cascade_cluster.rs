//! Regression tests for liveman's cascade routing on the edge-cloud
//! topology (`conf/livenil/edge-cloud/` made into an in-process cluster):
//!
//! - the first WHEP viewer of a stream is proxied to the edge node directly;
//! - a second viewer overflows the edge (`sub_max = 1` on liveman), so the
//!   stream is cascaded to the cloud node and the direct viewer is kicked
//!   (`close_other_sub`) while the hop itself is spared;
//! - further viewers land on the cloud; the edge never carries more than
//!   one outbound copy of the stream;
//! - after the last cloud viewer leaves, the hop is torn down and the next
//!   viewer goes direct to the edge again.
//!
//! Both cascade modes are covered: pull (the cloud WHEP-pulls the edge) and
//! push (the edge WHIP-pushes through liveman to the cloud).
//!
//! All nodes run in-process on ephemeral ports; every client goes through
//! liveman, and ground truth is read from the nodes' own `/api/streams/`.

#[cfg(feature = "cascade")]
mod common;

#[cfg(feature = "cascade")]
mod cascade_cluster {
    use std::collections::VecDeque;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Once};
    use std::time::{Duration, Instant};

    use tokio::net::TcpListener;
    use tokio::sync::{Notify, oneshot, watch};
    use webrtc::media_stream::MediaStreamTrack;
    use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
    use webrtc::media_stream::track_local::{TrackLocal, TrackLocalEvent};
    use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
    use webrtc::peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceGatheringState, RTCPeerConnectionState,
        RTCSessionDescription,
    };
    use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};

    use rtc::interceptor::{
        Attribute, Interceptor, Packet as InterceptorPacket, Slot, StreamInfo, TaggedPacket,
    };
    use rtc::peer_connection::configuration::interceptor_registry::{
        Registry, register_default_interceptors,
    };
    use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
    use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
    use rtc::rtp::header::Header;
    use rtc::rtp::packet::Packet;
    use rtc::rtp_transceiver::rtp_sender::{
        RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
    };
    use rtc::sansio::Protocol;
    use rtc::shared::error::Error as RtcError;

    use liveman::config::{CascadeMode, CheckCascadeTickTime};

    use crate::common::shutdown_signal;

    static TRACING_INIT: Once = Once::new();

    /// Deliver only downstream keyframe requests to the test publisher's
    /// local track. The production peer installs the equivalent interceptor;
    /// without it inbound RTCP stops at the end of rtc's interceptor chain.
    struct KeyframeFeedbackToApplication {
        read_queue: VecDeque<TaggedPacket>,
        write_queue: VecDeque<TaggedPacket>,
    }

    impl KeyframeFeedbackToApplication {
        fn new() -> Self {
            Self {
                read_queue: VecDeque::new(),
                write_queue: VecDeque::new(),
            }
        }
    }

    impl Protocol<TaggedPacket, TaggedPacket, ()> for KeyframeFeedbackToApplication {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = ();
        type Time = Instant;
        type Error = RtcError;

        fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Self::Error> {
            if let InterceptorPacket::Rtcp(packets) = &msg.message.packet {
                let requests = packets
                    .iter()
                    .filter(|packet| {
                        let any = packet.as_any();
                        any.is::<PictureLossIndication>() || any.is::<FullIntraRequest>()
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if !requests.is_empty() {
                    msg.message.packet = InterceptorPacket::Rtcp(requests);
                    msg.message.add(Attribute::DeliverToApplication);
                }
            }
            self.read_queue.push_back(msg);
            Ok(())
        }

        fn poll_read(&mut self) -> Option<Self::Rout> {
            self.read_queue.pop_front()
        }

        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
            self.write_queue.push_back(msg);
            Ok(())
        }

        fn poll_write(&mut self) -> Option<Self::Wout> {
            self.write_queue.pop_front()
        }
    }

    impl Interceptor for KeyframeFeedbackToApplication {
        fn bind_local_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
        fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
    }

    fn init_test_environment() {
        TRACING_INIT.call_once(|| {
            // All WebRTC peers run in this process; pin ICE candidates to
            // loopback so CI runners cannot choose an unroutable interface.
            unsafe {
                std::env::set_var("LIVE777_WEBRTC_ICE_UDP_ADDRS", "127.0.0.1:0");
            }
            let filter = std::env::var("RUST_LOG")
                .unwrap_or_else(|_| "liveman=info,liveion=info".to_string());
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_test_writer()
                .try_init();
        });
    }

    struct Cluster {
        liveman: SocketAddr,
        liveman_token: Option<String>,
        edge0: SocketAddr,
        edge1: SocketAddr,
        cloud: SocketAddr,
        /// Kept alive for the cluster's lifetime; dropping it stops liveman.
        _liveman_shutdown: oneshot::Sender<()>,
    }

    async fn boot_liveion(strategy_edit: impl FnOnce(&mut liveion::config::Config)) -> SocketAddr {
        let mut cfg = liveion::config::Config::default();
        strategy_edit(&mut cfg);
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));
        addr
    }

    /// Build the liveman config for the three-node edge+cloud topology. The
    /// listener is bound separately so a test can restart liveman (new port,
    /// independent shutdown) against the same nodes.
    fn liveman_config_with_cloud_limit(
        mode: CascadeMode,
        liveman: SocketAddr,
        edge0: SocketAddr,
        edge1: SocketAddr,
        cloud: SocketAddr,
        cloud_sub_max: Option<u16>,
        liveman_token: Option<&str>,
    ) -> liveman::config::Config {
        let mut cfg = liveman::config::Config::default();
        cfg.http.listen = liveman;
        cfg.database.url = "sqlite::memory:".to_string();
        cfg.nodes = vec![
            liveman::config::Node {
                alias: "edge0".to_string(),
                url: format!("http://{edge0}"),
                mode: liveman::config::UpdateMode::Sse,
                sub_max: Some(1),
                ..Default::default()
            },
            liveman::config::Node {
                alias: "edge1".to_string(),
                url: format!("http://{edge1}"),
                mode: liveman::config::UpdateMode::Sse,
                sub_max: Some(1),
                ..Default::default()
            },
            liveman::config::Node {
                alias: "cloud".to_string(),
                url: format!("http://{cloud}"),
                mode: liveman::config::UpdateMode::Sse,
                sub_max: cloud_sub_max,
                ..Default::default()
            },
        ];
        cfg.cascade.mode = mode;
        cfg.cascade.close_other_sub = true;
        cfg.cascade.check_tick_time = CheckCascadeTickTime(1000);
        cfg.cascade.maximum_idle_time = 1000;
        cfg.auth.tokens = liveman_token.into_iter().map(str::to_owned).collect();
        cfg.validate().unwrap();
        cfg
    }

    /// Spawn a liveman on an ephemeral port; the returned shutdown sender
    /// stops just this instance when dropped (the nodes keep running).
    async fn boot_liveman(
        mode: CascadeMode,
        edge0: SocketAddr,
        edge1: SocketAddr,
        cloud: SocketAddr,
    ) -> (SocketAddr, oneshot::Sender<()>) {
        boot_liveman_with_cloud_limit(mode, edge0, edge1, cloud, None).await
    }

    async fn boot_liveman_with_cloud_limit(
        mode: CascadeMode,
        edge0: SocketAddr,
        edge1: SocketAddr,
        cloud: SocketAddr,
        cloud_sub_max: Option<u16>,
    ) -> (SocketAddr, oneshot::Sender<()>) {
        boot_liveman_with_options(mode, edge0, edge1, cloud, cloud_sub_max, None).await
    }

    async fn boot_liveman_with_options(
        mode: CascadeMode,
        edge0: SocketAddr,
        edge1: SocketAddr,
        cloud: SocketAddr,
        cloud_sub_max: Option<u16>,
        liveman_token: Option<&str>,
    ) -> (SocketAddr, oneshot::Sender<()>) {
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        // Bound first: `http.public` (the pinned cascade endpoint nodes push
        // to) is derived from the real address by validate().
        let cfg = liveman_config_with_cloud_limit(
            mode,
            addr,
            edge0,
            edge1,
            cloud,
            cloud_sub_max,
            liveman_token,
        );
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(liveman::serve(cfg, listener, async {
            let _ = rx.await;
        }));
        (addr, tx)
    }

    /// Two edge nodes (subscriber-capped via liveman's `sub_max`) plus one
    /// cloud node behind a single liveman. Nodes update liveman over SSE so
    /// routing decisions see fresh state.
    async fn boot_cluster(mode: CascadeMode) -> Cluster {
        boot_cluster_with_cloud_limit(mode, None).await
    }

    async fn boot_cluster_with_cloud_limit(
        mode: CascadeMode,
        cloud_sub_max: Option<u16>,
    ) -> Cluster {
        boot_cluster_with_options(mode, cloud_sub_max, None).await
    }

    async fn boot_cluster_with_options(
        mode: CascadeMode,
        cloud_sub_max: Option<u16>,
        liveman_token: Option<&str>,
    ) -> Cluster {
        let edge0 = boot_liveion(|_| {}).await;
        let edge1 = boot_liveion(|_| {}).await;
        let cloud = boot_liveion(|cfg| {
            // Torn-down cascaded streams must vanish quickly so the next
            // viewer goes direct to the edge again.
            cfg.strategy.auto_delete_whep = api::strategy::AutoDestrayTime(500);
        })
        .await;

        let (liveman, shutdown) =
            boot_liveman_with_options(mode, edge0, edge1, cloud, cloud_sub_max, liveman_token)
                .await;
        Cluster {
            liveman,
            liveman_token: liveman_token.map(str::to_owned),
            edge0,
            edge1,
            cloud,
            _liveman_shutdown: shutdown,
        }
    }

    #[derive(Clone)]
    struct StateHandler {
        state_tx: watch::Sender<RTCPeerConnectionState>,
        gather_complete: Arc<Notify>,
        packets: Option<Arc<AtomicU64>>,
    }

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for StateHandler {
        async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
            let _ = self.state_tx.send(state);
        }
        async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
            if state == RTCIceGatheringState::Complete {
                self.gather_complete.notify_one();
            }
        }

        async fn on_track(&self, track: Arc<dyn TrackRemote>) {
            let Some(packets) = self.packets.clone() else {
                return;
            };
            tokio::spawn(async move {
                while let Some(event) = track.poll().await {
                    if let TrackRemoteEvent::OnRtpPacket(_) = event {
                        packets.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    }

    async fn build_peer() -> (
        Arc<dyn PeerConnection>,
        watch::Receiver<RTCPeerConnectionState>,
        Arc<Notify>,
    ) {
        let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
        let gather_complete = Arc::new(Notify::new());
        let handler: Arc<dyn PeerConnectionEventHandler> = Arc::new(StateHandler {
            state_tx,
            gather_complete: gather_complete.clone(),
            packets: None,
        });
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media_engine).unwrap();
        let registry = registry.with(Slot::from(1000), KeyframeFeedbackToApplication::new());
        let peer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::<SocketAddr>::new()
                .with_media_engine(media_engine)
                .with_interceptor_registry(registry)
                .with_handler(handler)
                .with_udp_addrs(livetwo::utils::webrtc::ice_udp_addrs())
                .with_configuration(RTCConfigurationBuilder::new().build())
                .build()
                .await
                .unwrap(),
        );
        (peer, state_rx, gather_complete)
    }

    async fn build_counting_peer() -> (
        Arc<dyn PeerConnection>,
        watch::Receiver<RTCPeerConnectionState>,
        Arc<Notify>,
        Arc<AtomicU64>,
    ) {
        let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
        let gather_complete = Arc::new(Notify::new());
        let packets = Arc::new(AtomicU64::new(0));
        let handler: Arc<dyn PeerConnectionEventHandler> = Arc::new(StateHandler {
            state_tx,
            gather_complete: gather_complete.clone(),
            packets: Some(packets.clone()),
        });
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media_engine).unwrap();
        let peer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::<SocketAddr>::new()
                .with_media_engine(media_engine)
                .with_interceptor_registry(registry)
                .with_handler(handler)
                .with_udp_addrs(livetwo::utils::webrtc::ice_udp_addrs())
                .with_configuration(RTCConfigurationBuilder::new().build())
                .build()
                .await
                .unwrap(),
        );
        (peer, state_rx, gather_complete, packets)
    }

    /// Wait for local ICE gathering to complete (bounded) so the offer
    /// carries candidates — no fixed sleeps.
    async fn gather_fully(gather_complete: &Notify) {
        tokio::time::timeout(Duration::from_secs(5), gather_complete.notified())
            .await
            .expect("ICE gathering did not complete");
    }

    async fn wait_connected(mut state_rx: watch::Receiver<RTCPeerConnectionState>, who: &str) {
        let ok = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                state_rx.changed().await.unwrap();
                match *state_rx.borrow() {
                    RTCPeerConnectionState::Connected => return true,
                    RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => {
                        return false;
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            ok,
            "{who} did not reach Connected; last state: {:?}",
            state_rx.borrow()
        );
    }

    async fn post_sdp(
        client: &reqwest::Client,
        url: String,
        sdp: String,
        token: Option<&str>,
    ) -> String {
        let mut request = client
            .post(url)
            .header(http::header::CONTENT_TYPE, "application/sdp")
            .body(sdp);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let res = request.send().await.unwrap();
        assert_eq!(http::StatusCode::CREATED, res.status());
        res.text().await.unwrap()
    }

    /// A WHEP viewer attached through liveman (never directly to a node).
    /// The returned state receiver lets callers assert what the viewer's own
    /// peer observes later (e.g. being kicked).
    async fn whep_viewer(
        cluster: &Cluster,
        stream: &str,
        who: &str,
    ) -> (
        Arc<dyn PeerConnection>,
        watch::Receiver<RTCPeerConnectionState>,
    ) {
        let (peer, state_rx, gather_complete) = build_peer().await;
        peer.add_transceiver_from_kind(
            RtpCodecKind::Video,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                streams: vec![],
                send_encodings: vec![],
            }),
        )
        .await
        .unwrap();
        let offer = peer.create_offer(None).await.unwrap();
        peer.set_local_description(offer).await.unwrap();
        // Gather fully so the offer carries candidates (no trickle needed).
        gather_fully(&gather_complete).await;
        let offer_sdp = peer.local_description().await.unwrap().sdp;

        let answer = post_sdp(
            &reqwest::Client::new(),
            format!("http://{}{}", cluster.liveman, api::path::whep(stream)),
            offer_sdp,
            cluster.liveman_token.as_deref(),
        )
        .await;
        peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
            .await
            .unwrap();
        wait_connected(state_rx.clone(), who).await;
        (peer, state_rx)
    }

    async fn whep_viewer_with_packet_count(
        cluster: &Cluster,
        stream: &str,
        who: &str,
    ) -> (Arc<dyn PeerConnection>, Arc<AtomicU64>) {
        let (peer, state_rx, gather_complete, packets) = build_counting_peer().await;
        peer.add_transceiver_from_kind(
            RtpCodecKind::Video,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                streams: vec![],
                send_encodings: vec![],
            }),
        )
        .await
        .unwrap();
        let offer = peer.create_offer(None).await.unwrap();
        peer.set_local_description(offer).await.unwrap();
        gather_fully(&gather_complete).await;

        let answer = post_sdp(
            &reqwest::Client::new(),
            format!("http://{}{}", cluster.liveman, api::path::whep(stream)),
            peer.local_description().await.unwrap().sdp,
            cluster.liveman_token.as_deref(),
        )
        .await;
        peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
            .await
            .unwrap();
        wait_connected(state_rx, who).await;
        (peer, packets)
    }

    /// The camera: a WHIP publisher pinned to its edge node through liveman,
    /// so a new stream can never land on the cloud directly.
    async fn whip_publish_with_track(
        cluster: &Cluster,
        alias: &str,
        stream: &str,
    ) -> (Arc<dyn PeerConnection>, Arc<dyn TrackLocal>) {
        whip_publish_with_codec(cluster, alias, stream, "video/VP8", true).await
    }

    async fn whip_publish_with_codec(
        cluster: &Cluster,
        alias: &str,
        stream: &str,
        mime_type: &str,
        start_pump_immediately: bool,
    ) -> (Arc<dyn PeerConnection>, Arc<dyn TrackLocal>) {
        let (peer, state_rx, gather_complete) = build_peer().await;
        let codec = RTCRtpCodec {
            mime_type: mime_type.to_owned(),
            clock_rate: 90000,
            channels: 0,
            sdp_fmtp_line: if mime_type.eq_ignore_ascii_case("video/H264") {
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f".to_owned()
            } else {
                String::new()
            },
            rtcp_feedback: vec![],
        };
        let encodings = vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(0xca5cade0),
                ..Default::default()
            },
            codec,
            ..Default::default()
        }];
        let track: Arc<dyn TrackLocal> = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            stream.to_string(),
            format!("{stream}-video"),
            stream.to_string(),
            RtpCodecKind::Video,
            encodings,
        )));
        peer.add_track(track.clone()).await.unwrap();
        let offer = peer.create_offer(None).await.unwrap();
        peer.set_local_description(offer).await.unwrap();
        gather_fully(&gather_complete).await;
        let mut offer_sdp = peer.local_description().await.unwrap().sdp;
        if mime_type.eq_ignore_ascii_case("video/H264") {
            offer_sdp = prefer_vp8_in_offer(&offer_sdp);
        }

        let answer = post_sdp(
            &reqwest::Client::new(),
            format!(
                "http://{}{}",
                cluster.liveman,
                api::path::whip_with_node(stream, alias)
            ),
            offer_sdp,
            cluster.liveman_token.as_deref(),
        )
        .await;
        peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
            .await
            .unwrap();
        wait_connected(state_rx, "publisher").await;

        if start_pump_immediately {
            spawn_packet_pump(
                track.clone(),
                if mime_type.eq_ignore_ascii_case("video/H264") {
                    102
                } else {
                    96
                },
            );
        }
        (peer, track)
    }

    fn prefer_vp8_in_offer(sdp: &str) -> String {
        let mut lines = Vec::new();
        let has_vp8 = sdp
            .lines()
            .any(|line| line.eq_ignore_ascii_case("a=rtpmap:96 VP8/90000"));
        for line in sdp.lines() {
            if let Some(rest) = line.strip_prefix("m=video ") {
                let mut parts = rest.split_whitespace();
                let port = parts.next().unwrap();
                let proto = parts.next().unwrap();
                let payloads = parts.filter(|pt| *pt != "96").collect::<Vec<_>>();
                lines.push(format!("m=video {port} {proto} 96 {}", payloads.join(" ")));
                if !has_vp8 {
                    lines.push("a=rtpmap:96 VP8/90000".to_owned());
                }
            } else {
                lines.push(line.to_owned());
            }
        }
        lines.join("\r\n") + "\r\n"
    }

    fn spawn_packet_pump(track: Arc<dyn TrackLocal>, payload_type: u8) {
        tokio::spawn(async move {
            let mut sequence_number: u16 = 0;
            let mut timestamp: u32 = 0;
            loop {
                let packet = Packet {
                    header: Header {
                        version: 2,
                        payload_type,
                        sequence_number,
                        timestamp,
                        ssrc: 0xca5cade0,
                        ..Default::default()
                    },
                    // Dummy media payload; the SFU forwards RTP without
                    // parsing the codec payload.
                    payload: vec![0x10, 0x80, 0x01, 0x02, 0x03, 0x04].into(),
                };
                if track.write_rtp(packet).await.is_err() {
                    break;
                }
                sequence_number = sequence_number.wrapping_add(1);
                timestamp = timestamp.wrapping_add(3000);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
    }

    async fn whip_publish(cluster: &Cluster, alias: &str, stream: &str) -> Arc<dyn PeerConnection> {
        whip_publish_with_track(cluster, alias, stream).await.0
    }

    async fn streams_of(addr: SocketAddr) -> Vec<api::response::Stream> {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("http://{addr}{}", api::path::streams("")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    fn find_stream<'a>(
        streams: &'a [api::response::Stream],
        id: &str,
    ) -> Option<&'a api::response::Stream> {
        streams.iter().find(|s| s.id == id)
    }

    /// Subscribe sessions that still hold capacity: Closed sessions linger in
    /// the node listing for a display TTL but must not count.
    fn active_subs(stream: &api::response::Stream) -> Vec<&api::response::Session> {
        stream
            .subscribe
            .sessions
            .iter()
            .filter(|s| s.state != api::response::RTCPeerConnectionState::Closed)
            .collect()
    }

    async fn wait_until<F, Fut>(what: &str, timeout: Duration, mut f: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let ok = tokio::time::timeout(timeout, async {
            loop {
                if f().await {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .is_ok();
        assert!(ok, "timed out waiting for: {what}");
    }

    async fn delete_viewer(cluster: &Cluster, stream: &str, session: &str) {
        let client = reqwest::Client::new();
        let mut request = client.delete(format!(
            "http://{}/session/{}/{}",
            cluster.liveman, stream, session
        ));
        if let Some(token) = cluster.liveman_token.as_deref() {
            request = request.bearer_auth(token);
        }
        let res = request.send().await.unwrap();
        assert_eq!(http::StatusCode::NO_CONTENT, res.status());
    }

    /// liveman learns a stream exists (on any node) via SSE/poll snapshots.
    async fn wait_liveman_sees(cluster: &Cluster, stream: &str) {
        wait_until(
            "liveman sees the stream",
            Duration::from_secs(10),
            || async {
                let client = reqwest::Client::new();
                let mut request = client.get(format!(
                    "http://{}{}",
                    cluster.liveman,
                    api::path::streams("")
                ));
                if let Some(token) = cluster.liveman_token.as_deref() {
                    request = request.bearer_auth(token);
                }
                let res = request.send().await.unwrap();
                let body: Vec<serde_json::Value> = res.json().await.unwrap();
                body.iter().any(|s| s["id"] == stream)
            },
        )
        .await;
    }

    async fn run_edge_cloud_loop(mode: CascadeMode) {
        init_test_environment();
        let pull = matches!(mode, CascadeMode::Pull);
        let cluster = boot_cluster(mode).await;
        let stream = "cam0";

        // --- camera publishes to its edge node (pinned through liveman) ---
        let publisher = whip_publish(&cluster, "edge0", stream).await;

        // liveman learns the stream over SSE before the first viewer.
        wait_liveman_sees(&cluster, stream).await;

        // --- viewer 1 goes direct to the edge ---
        let (v1, mut v1_state) = whep_viewer(&cluster, stream, "viewer1").await;
        wait_until(
            "edge0 has exactly one direct viewer",
            Duration::from_secs(10),
            || async {
                let streams = streams_of(cluster.edge0).await;
                match find_stream(&streams, stream) {
                    Some(s) => active_subs(s).len() == 1,
                    None => false,
                }
            },
        )
        .await;
        assert!(
            find_stream(&streams_of(cluster.cloud).await, stream).is_none(),
            "cloud must not host the stream while a single viewer is direct"
        );

        // --- viewer 2 overflows the edge: cascade to the cloud, kick viewer 1 ---
        let (v2, _) = whep_viewer(&cluster, stream, "viewer2").await;
        wait_until(
            "cloud has the cascaded stream with a connected publisher",
            Duration::from_secs(20),
            || async {
                let streams = streams_of(cluster.cloud).await;
                match find_stream(&streams, stream) {
                    Some(s) => s
                        .publish
                        .sessions
                        .iter()
                        .any(|p| p.state == api::response::RTCPeerConnectionState::Connected),
                    None => false,
                }
            },
        )
        .await;

        // The direct viewer is kicked; the hop itself survives on the edge —
        // exactly one outbound copy of the stream leaves the edge.
        wait_until(
            "viewer1 kicked off the edge, hop spared",
            Duration::from_secs(15),
            || async {
                let streams = streams_of(cluster.edge0).await;
                match find_stream(&streams, stream) {
                    Some(s) => {
                        let active = active_subs(s);
                        let kicked = s
                            .subscribe
                            .sessions
                            .iter()
                            .any(|x| x.state == api::response::RTCPeerConnectionState::Closed);
                        active.len() == 1 && kicked
                    }
                    None => false,
                }
            },
        )
        .await;
        let streams = streams_of(cluster.edge0).await;
        let hop = active_subs(find_stream(&streams, stream).unwrap());
        if pull {
            // A pull hop is an unmarked, ordinary subscriber on the source;
            // liveman spares it via the destination's cascade.session_url.
            assert!(hop[0].cascade.is_none());
        } else {
            // A push hop is self-marked by the source node.
            assert!(hop[0].cascade.is_some());
        }

        // The kicked viewer's own peer must observe the disconnect — a kick
        // that only updates server-side listings would leave the player
        // silently stuck instead of reconnecting onto the cloud.
        let observed = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                v1_state.changed().await.unwrap();
                if matches!(
                    *v1_state.borrow(),
                    RTCPeerConnectionState::Closed
                        | RTCPeerConnectionState::Failed
                        | RTCPeerConnectionState::Disconnected
                ) {
                    return;
                }
            }
        })
        .await;
        assert!(
            observed.is_ok(),
            "kicked viewer1 never observed a terminal state; last state: {:?}",
            v1_state.borrow()
        );

        // --- viewer 3 (e.g. viewer1's player reconnecting) lands on the cloud ---
        let (v3, _) = whep_viewer(&cluster, stream, "viewer3").await;
        wait_until(
            "cloud serves both viewers",
            Duration::from_secs(10),
            || async {
                let streams = streams_of(cluster.cloud).await;
                match find_stream(&streams, stream) {
                    Some(s) => active_subs(s).len() == 2,
                    None => false,
                }
            },
        )
        .await;
        let streams = streams_of(cluster.edge0).await;
        assert_eq!(
            active_subs(find_stream(&streams, stream).unwrap()).len(),
            1,
            "the edge must still carry exactly one outbound copy (the hop)"
        );

        // --- a broken hop is healed by the supervisor (pull mode) ---
        // Kill the hop on its edge side (the cloud's incoming WHEP session).
        // The viewers stay attached to the cloud throughout: the pull's dead
        // incumbent is replaced via the media-generation machinery, so there
        // is no publisher-leave teardown.
        //
        // Push mode is not covered here: a push hop killed through the
        // session API shuts down gracefully — the push client DELETEs the
        // session it created on the destination, and the destination's
        // publisher-leave teardown drops the viewers by design. The seamless
        // path (override-displacing a network-dead incoming push) cannot be
        // simulated over HTTP in-process.
        if pull {
            let streams = streams_of(cluster.edge0).await;
            let hop_id = active_subs(find_stream(&streams, stream).unwrap())
                .first()
                .map(|s| s.id.clone())
                .expect("the hop is the only active subscriber on the edge");
            let pre_kill_publish = find_stream(&streams_of(cluster.cloud).await, stream)
                .and_then(|s| s.publish.sessions.first().map(|p| p.id.clone()))
                .expect("cloud must have a publish session before the kill");
            let res = reqwest::Client::new()
                .delete(format!(
                    "http://{}/session/{}/{}",
                    cluster.edge0, stream, hop_id
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(http::StatusCode::NO_CONTENT, res.status());

            wait_until(
                "supervisor re-establishes the killed hop",
                Duration::from_secs(20),
                || async {
                    let streams = streams_of(cluster.cloud).await;
                    match find_stream(&streams, stream) {
                        Some(s) => s.publish.sessions.iter().any(|p| {
                            p.state == api::response::RTCPeerConnectionState::Connected
                                && p.id != pre_kill_publish
                        }),
                        None => false,
                    }
                },
            )
            .await;
            wait_until(
                "both viewers still attached after the hop rebuild",
                Duration::from_secs(10),
                || async {
                    let streams = streams_of(cluster.cloud).await;
                    match find_stream(&streams, stream) {
                        Some(s) => active_subs(s).len() == 2,
                        None => false,
                    }
                },
            )
            .await;
        }

        // --- all viewers leave gracefully: the hop is torn down ---
        let ids: Vec<String> = find_stream(&streams_of(cluster.cloud).await, stream)
            .unwrap()
            .subscribe
            .sessions
            .iter()
            .map(|s| s.id.clone())
            .collect();
        assert_eq!(ids.len(), 2);
        for id in ids {
            delete_viewer(&cluster, stream, &id).await;
        }
        wait_until(
            "cloud destroys the leftover stream (auto_delete_whep)",
            Duration::from_secs(15),
            || async { find_stream(&streams_of(cluster.cloud).await, stream).is_none() },
        )
        .await;
        wait_until(
            "the hop on the edge is gone",
            Duration::from_secs(20),
            || async {
                let streams = streams_of(cluster.edge0).await;
                active_subs(find_stream(&streams, stream).unwrap()).is_empty()
            },
        )
        .await;

        // --- the next viewer goes direct to the edge again ---
        let (v4, _) = whep_viewer(&cluster, stream, "viewer4").await;
        wait_until(
            "viewer4 is direct on the edge",
            Duration::from_secs(10),
            || async {
                let streams = streams_of(cluster.edge0).await;
                active_subs(find_stream(&streams, stream).unwrap()).len() == 1
            },
        )
        .await;
        assert!(find_stream(&streams_of(cluster.cloud).await, stream).is_none());

        for peer in [publisher, v1, v2, v3, v4] {
            let _ = peer.close().await;
        }
    }

    #[tokio::test]
    async fn cascade_pull_mode_overflow_migration_loop() {
        run_edge_cloud_loop(CascadeMode::Pull).await;
    }

    #[tokio::test]
    async fn cascade_push_mode_overflow_migration_loop() {
        run_edge_cloud_loop(CascadeMode::Push).await;
    }

    /// A push cascade re-enters liveman through its alias-pinned WHIP API.
    /// When liveman protects that API, the cascade command must pass one of
    /// liveman's own accepted tokens to the source node for the WHIP leg.
    #[tokio::test]
    async fn cascade_push_authenticates_the_liveman_whip_leg() {
        init_test_environment();
        let token = "cascade-service-token";
        let cluster = boot_cluster_with_options(CascadeMode::Push, None, Some(token)).await;
        let stream = "protected-cascade";

        let publisher = whip_publish(&cluster, "edge0", stream).await;
        wait_liveman_sees(&cluster, stream).await;
        let (direct_viewer, _) = whep_viewer(&cluster, stream, "direct-viewer").await;
        let (overflow_viewer, _) = whep_viewer(&cluster, stream, "overflow-viewer").await;

        wait_until(
            "authenticated push cascade publishes on the destination",
            Duration::from_secs(15),
            || async {
                let streams = streams_of(cluster.cloud).await;
                find_stream(&streams, stream).is_some_and(|stream| {
                    stream.publish.sessions.iter().any(|publisher| {
                        publisher.state == api::response::RTCPeerConnectionState::Connected
                    })
                })
            },
        )
        .await;

        for peer in [publisher, direct_viewer, overflow_viewer] {
            let _ = peer.close().await;
        }
    }

    /// Liveman replicas deliver cascade intents at least once. The source
    /// live777 node owns idempotency: concurrent commands for the same
    /// `(stream, target)` must converge on one outbound cascade session.
    #[tokio::test]
    async fn concurrent_identical_push_commands_create_one_cascade() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Push).await;
        let stream = "idempotent-push";
        let publisher = whip_publish(&cluster, "edge0", stream).await;
        wait_liveman_sees(&cluster, stream).await;

        let target_url = format!(
            "http://{}{}",
            cluster.liveman,
            api::path::whip_with_node(stream, "cloud")
        );
        let source_url = format!("http://{}{}", cluster.edge0, api::path::cascade(stream));
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let source_url = source_url.clone();
            let target_url = target_url.clone();
            requests.spawn(async move {
                reqwest::Client::new()
                    .post(source_url)
                    .json(&api::request::Cascade {
                        source_url: None,
                        target_url: Some(target_url),
                        token: None,
                    })
                    .send()
                    .await
                    .unwrap()
                    .status()
            });
        }
        while let Some(result) = requests.join_next().await {
            assert!(result.unwrap().is_success());
        }

        wait_until(
            "one connected push cascade on the destination",
            Duration::from_secs(15),
            || async {
                find_stream(&streams_of(cluster.cloud).await, stream).is_some_and(|stream| {
                    stream.publish.sessions.iter().any(|publisher| {
                        publisher.state == api::response::RTCPeerConnectionState::Connected
                    })
                })
            },
        )
        .await;

        let edge_streams = streams_of(cluster.edge0).await;
        let edge_stream = find_stream(&edge_streams, stream).unwrap();
        let active_matching = active_subs(edge_stream)
            .into_iter()
            .filter(|session| {
                session
                    .cascade
                    .as_ref()
                    .and_then(|cascade| cascade.target_url.as_deref())
                    == Some(target_url.as_str())
            })
            .count();
        assert_eq!(1, active_matching);

        let _ = publisher.close().await;
    }

    #[tokio::test]
    async fn push_idempotency_is_scoped_to_each_destination() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Push).await;
        let stream = "two-push-targets";
        let publisher = whip_publish(&cluster, "edge0", stream).await;
        wait_liveman_sees(&cluster, stream).await;

        let targets = [
            format!(
                "http://{}{}",
                cluster.liveman,
                api::path::whip_with_node(stream, "edge1")
            ),
            format!(
                "http://{}{}",
                cluster.liveman,
                api::path::whip_with_node(stream, "cloud")
            ),
        ];
        let source_url = format!("http://{}{}", cluster.edge0, api::path::cascade(stream));
        let mut requests = tokio::task::JoinSet::new();
        for target_url in targets.clone() {
            let source_url = source_url.clone();
            requests.spawn(async move {
                reqwest::Client::new()
                    .post(source_url)
                    .json(&api::request::Cascade {
                        source_url: None,
                        target_url: Some(target_url),
                        token: None,
                    })
                    .send()
                    .await
                    .unwrap()
                    .status()
            });
        }
        while let Some(result) = requests.join_next().await {
            assert!(result.unwrap().is_success());
        }

        for (address, target_url) in [cluster.edge1, cluster.cloud]
            .into_iter()
            .zip(targets.iter())
        {
            wait_until(
                "each push destination has a connected publisher",
                Duration::from_secs(15),
                || async {
                    find_stream(&streams_of(address).await, stream).is_some_and(|stream| {
                        stream.publish.sessions.iter().any(|publisher| {
                            publisher.state == api::response::RTCPeerConnectionState::Connected
                        })
                    })
                },
            )
            .await;

            let edge_streams = streams_of(cluster.edge0).await;
            let edge_stream = find_stream(&edge_streams, stream).unwrap();
            let matching = active_subs(edge_stream)
                .into_iter()
                .filter(|session| {
                    session
                        .cascade
                        .as_ref()
                        .and_then(|cascade| cascade.target_url.as_deref())
                        == Some(target_url.as_str())
                })
                .count();
            assert_eq!(1, matching);
        }

        let _ = publisher.close().await;
    }

    /// A viewer that joins the cascade destination after the source node's
    /// startup PLI burst still needs a fresh keyframe. Its PLI/FIR must cross
    /// the cascade subscriber and reach the original WHIP publisher.
    #[tokio::test]
    async fn cascade_push_relays_late_viewer_keyframe_requests() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Push).await;
        let stream = "late-viewer-keyframe";
        let (publisher, publisher_track) = whip_publish_with_track(&cluster, "edge0", stream).await;
        let keyframe_requests = Arc::new(AtomicU64::new(0));
        let keyframe_requests_task = keyframe_requests.clone();
        tokio::spawn(async move {
            while let Some(event) = publisher_track.poll().await {
                let TrackLocalEvent::OnRtcpPacket(packets) = event else {
                    continue;
                };
                let count = packets
                    .iter()
                    .filter(|packet| {
                        let any = packet.as_any();
                        any.is::<PictureLossIndication>() || any.is::<FullIntraRequest>()
                    })
                    .count() as u64;
                keyframe_requests_task.fetch_add(count, Ordering::Relaxed);
            }
        });

        wait_liveman_sees(&cluster, stream).await;
        let (direct_viewer, _) = whep_viewer(&cluster, stream, "direct-viewer").await;
        let (overflow_viewer, _) = whep_viewer(&cluster, stream, "overflow-viewer").await;
        wait_until(
            "push cascade is connected before the late viewer",
            Duration::from_secs(15),
            || async {
                find_stream(&streams_of(cluster.cloud).await, stream).is_some_and(|stream| {
                    stream.publish.sessions.iter().any(|publisher| {
                        publisher.state == api::response::RTCPeerConnectionState::Connected
                    })
                })
            },
        )
        .await;

        // The source subscriber's startup requests end after 7.5 seconds.
        // Reset after that window so the assertion can only be satisfied by
        // feedback caused by the newly attached destination viewer.
        tokio::time::sleep(Duration::from_secs(9)).await;
        keyframe_requests.store(0, Ordering::Relaxed);
        let (late_viewer, _) = whep_viewer(&cluster, stream, "late-viewer").await;
        wait_until(
            "late destination viewer keyframe request reaches original publisher",
            Duration::from_secs(5),
            || async { keyframe_requests.load(Ordering::Relaxed) > 0 },
        )
        .await;

        for peer in [publisher, direct_viewer, overflow_viewer, late_viewer] {
            let _ = peer.close().await;
        }
    }

    /// A push cascade can be requested as soon as the WHIP session is
    /// connected, before the publisher's first RTP packet exposes the real
    /// codec. The cascade offer must wait for that track instead of falling
    /// back to VP8: otherwise an H264 publisher produces a Connected
    /// destination peer that receives no RTP.
    #[tokio::test]
    async fn cascade_push_waits_for_h264_track_before_offering() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Push).await;
        let stream = "delayed-h264-cascade";
        let (publisher, publisher_track) =
            whip_publish_with_codec(&cluster, "edge0", stream, "video/H264", false).await;
        wait_liveman_sees(&cluster, stream).await;

        // Fill the source node's direct-viewer slot without sending media.
        let (direct_viewer, _) = whep_viewer(&cluster, stream, "direct-viewer").await;

        // Let the overflow request start the cascade before exposing the
        // H264 track. One second is intentionally much longer than the
        // in-process cascade-control path and still keeps the test bounded.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            spawn_packet_pump(publisher_track, 102);
        });
        let (overflow_viewer, packets) =
            whep_viewer_with_packet_count(&cluster, stream, "overflow-viewer").await;

        wait_until(
            "H264 RTP crosses the cascade",
            Duration::from_secs(10),
            || {
                let packets = packets.clone();
                async move { packets.load(Ordering::Relaxed) > 0 }
            },
        )
        .await;

        for peer in [publisher, direct_viewer, overflow_viewer] {
            let _ = peer.close().await;
        }
    }

    /// Cluster operators manage per-node sources through liveman only
    /// (alias-pinned proxy of liveion's `/api/sources/...`): create a WHEP
    /// source on the cloud pulling from the edge, watch the bridge come up,
    /// query state, then delete it — all without touching the node directly.
    #[cfg(feature = "source-whep")]
    #[tokio::test]
    async fn liveman_proxies_source_management() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Pull).await;
        let stream = "cam0";
        let publisher = whip_publish(&cluster, "edge0", stream).await;

        wait_liveman_sees(&cluster, stream).await;

        // Create a WHEP source on the cloud through liveman (alias-pinned).
        let res = reqwest::Client::new()
            .post(format!(
                "http://{}/api/sources/cloud/{}",
                cluster.liveman, stream
            ))
            .json(&serde_json::json!({
                "url": format!("whep://{}/whep/{}", cluster.edge0, stream)
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(http::StatusCode::OK, res.status());

        // The source bridges the stream onto the cloud.
        wait_until(
            "cloud hosts cam0 via the source",
            Duration::from_secs(15),
            || async {
                let streams = streams_of(cluster.cloud).await;
                match find_stream(&streams, stream) {
                    Some(s) => s
                        .publish
                        .sessions
                        .iter()
                        .any(|p| p.state == api::response::RTCPeerConnectionState::Connected),
                    None => false,
                }
            },
        )
        .await;

        // Query source info and the node-wide list through liveman.
        for url in [
            format!("http://{}/api/sources/cloud/{}", cluster.liveman, stream),
            format!("http://{}/api/sources/cloud", cluster.liveman),
        ] {
            let res = reqwest::get(url).await.unwrap();
            assert_eq!(http::StatusCode::OK, res.status());
        }

        // Eager registration: a viewer through liveman lands on the cloud
        // (whose source-bridge publish beats the edge's capped capacity).
        let (viewer, _) = whep_viewer(&cluster, stream, "source-viewer").await;
        wait_until(
            "cloud serves the viewer through its source",
            Duration::from_secs(10),
            || async {
                let streams = streams_of(cluster.cloud).await;
                match find_stream(&streams, stream) {
                    Some(s) => active_subs(s).len() == 1,
                    None => false,
                }
            },
        )
        .await;
        let _ = viewer.close().await;

        // Delete the source through liveman: the bridge and the stream's
        // virtual publisher go away.
        let res = reqwest::Client::new()
            .delete(format!(
                "http://{}/api/sources/cloud/{}",
                cluster.liveman, stream
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(http::StatusCode::OK, res.status());
        wait_until(
            "source removed from the cloud",
            Duration::from_secs(15),
            || async {
                let res = reqwest::get(format!("http://{}/api/sources", cluster.cloud))
                    .await
                    .unwrap();
                let body: serde_json::Value = res.json().await.unwrap();
                body["sources"].as_array().unwrap().is_empty()
            },
        )
        .await;

        let _ = publisher.close().await;
    }

    /// Two viewers arriving inside the same snapshot-propagation window must
    /// not both win direct routing to the capped edge: WHEP admission is
    /// serialized per stream and eagerly-recorded sessions count toward
    /// capacity, so the second viewer overflows to the cloud immediately.
    /// Runs in push mode, where the hop is self-marked and direct viewers
    /// stay distinguishable.
    #[tokio::test]
    async fn concurrent_viewers_never_oversubscribe_the_edge() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Push).await;
        let stream = "cam0";
        let publisher = whip_publish(&cluster, "edge0", stream).await;
        wait_liveman_sees(&cluster, stream).await;

        let ((v1, _), (v2, _)) = tokio::join!(
            whep_viewer(&cluster, stream, "race-viewer-1"),
            whep_viewer(&cluster, stream, "race-viewer-2"),
        );

        // At no instant may the edge carry two direct (unmarked) viewers —
        // before serialized admission, both raced viewers landed on the edge.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let streams = streams_of(cluster.edge0).await;
            if let Some(s) = find_stream(&streams, stream) {
                let direct = s
                    .subscribe
                    .sessions
                    .iter()
                    .filter(|x| {
                        x.state != api::response::RTCPeerConnectionState::Closed
                            && x.cascade.is_none()
                    })
                    .count();
                assert!(
                    direct <= 1,
                    "edge oversubscribed with {direct} direct viewers"
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // And the overflow viewer did land on the cloud (through the hop).
        wait_until(
            "cloud serves a raced viewer",
            Duration::from_secs(20),
            || async {
                let streams = streams_of(cluster.cloud).await;
                match find_stream(&streams, stream) {
                    Some(s) => !active_subs(s).is_empty(),
                    None => false,
                }
            },
        )
        .await;

        for peer in [publisher, v1, v2] {
            let _ = peer.close().await;
        }
    }

    /// After a liveman restart, a hop found on the nodes without an intent
    /// is adopted while viewers remain (nobody tears it down), and once the
    /// last viewer leaves the adopted intent is reaped like any other.
    #[tokio::test]
    async fn liveman_restart_adopts_live_hop_and_reaps_it_when_idle() {
        init_test_environment();
        let edge0 = boot_liveion(|_| {}).await;
        let edge1 = boot_liveion(|_| {}).await;
        let cloud = boot_liveion(|cfg| {
            // No auto_delete_whep here: the assertions below must measure
            // liveman's reaping, not the node's own stream teardown.
            cfg.strategy.auto_delete_whep = api::strategy::AutoDestrayTime(-1);
        })
        .await;
        let stream = "cam0";

        // --- first liveman: publish, overflow, establish the push hop ---
        let (liveman, shutdown) = boot_liveman(CascadeMode::Push, edge0, edge1, cloud).await;
        let cluster1 = Cluster {
            liveman,
            liveman_token: None,
            edge0,
            edge1,
            cloud,
            _liveman_shutdown: shutdown,
        };
        let publisher = whip_publish(&cluster1, "edge0", stream).await;
        wait_liveman_sees(&cluster1, stream).await;

        let (v1, _) = whep_viewer(&cluster1, stream, "viewer1").await;
        wait_until(
            "viewer1 direct on the edge",
            Duration::from_secs(10),
            || async {
                let streams = streams_of(edge0).await;
                match find_stream(&streams, stream) {
                    Some(s) => active_subs(s).len() == 1,
                    None => false,
                }
            },
        )
        .await;
        let (v2, _) = whep_viewer(&cluster1, stream, "viewer2").await;
        let hop_on_edge = |streams: &[api::response::Stream]| {
            find_stream(streams, stream)
                .map(|s| {
                    s.subscribe
                        .sessions
                        .iter()
                        .filter(|x| x.state != api::response::RTCPeerConnectionState::Closed)
                        .any(|x| x.cascade.is_some())
                })
                .unwrap_or(false)
        };
        wait_until(
            "push hop established on the edge (self-marked)",
            Duration::from_secs(20),
            || async { hop_on_edge(&streams_of(edge0).await) },
        )
        .await;

        // --- kill liveman; the hop and the viewers are unaffected ---
        drop(cluster1);
        // --- a fresh liveman on a new port adopts the live hop ---
        let (liveman, shutdown) = boot_liveman(CascadeMode::Push, edge0, edge1, cloud).await;
        let _cluster2 = Cluster {
            liveman,
            liveman_token: None,
            edge0,
            edge1,
            cloud,
            _liveman_shutdown: shutdown,
        };
        // Several reaper ticks pass (check_tick_time = 1s); with adoption
        // the hop survives all of them — without it, the untracked-hop
        // reaper deletes it at the first tick.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            hop_on_edge(&streams_of(edge0).await),
            "the hop must survive the liveman restart (adopted)"
        );
        let streams = streams_of(cloud).await;
        assert_eq!(
            active_subs(find_stream(&streams, stream).unwrap()).len(),
            1,
            "viewer2 must still be attached to the cloud"
        );

        // --- the last viewer leaves: the adopted intent is reaped ---
        let _ = v2.close().await;
        wait_until(
            "the adopted hop is reaped once viewer-less",
            Duration::from_secs(20),
            || async { !hop_on_edge(&streams_of(edge0).await) },
        )
        .await;

        let _ = publisher.close().await;
        let _ = v1.close().await;
    }

    /// A designated recording node is an independent consumer of a cascade.
    /// Losing the last WHEP viewer must not reap that hop until WOOM releases
    /// the durable recording lease.
    #[tokio::test]
    async fn recording_lease_keeps_a_viewerless_cascade_alive() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Push).await;
        let stream = "recorded-cam";
        let publisher = whip_publish(&cluster, "edge0", stream).await;
        wait_liveman_sees(&cluster, stream).await;
        let (viewer1, _) = whep_viewer(&cluster, stream, "record-viewer1").await;
        let (viewer2, _) = whep_viewer(&cluster, stream, "record-viewer2").await;

        let destinations = [("edge1", cluster.edge1), ("cloud", cluster.cloud)];
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let destination = loop {
            let mut found = None;
            for (alias, address) in destinations {
                if find_stream(&streams_of(address).await, stream).is_some_and(|info| {
                    info.publish.sessions.iter().any(|session| {
                        session.state == api::response::RTCPeerConnectionState::Connected
                    })
                }) {
                    found = Some((alias, address));
                    break;
                }
            }
            if let Some(destination) = found {
                break destination;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for recording cascade destination"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        let client = reqwest::Client::new();
        let retained = client
            .put(format!(
                "http://{}/api/cascades/{stream}/{}",
                cluster.liveman, destination.0
            ))
            .json(&serde_json::json!({
                "sourceNode": "edge0",
                "recordingRequired": true
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(retained.status(), http::StatusCode::NO_CONTENT);

        let _ = viewer1.close().await;
        let _ = viewer2.close().await;
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(
            find_stream(&streams_of(destination.1).await, stream).is_some_and(|info| {
                info.publish.sessions.iter().any(|session| {
                    session.state == api::response::RTCPeerConnectionState::Connected
                })
            }),
            "recording lease must outlive the one-second viewer idle timeout"
        );

        let released = client
            .delete(format!(
                "http://{}/api/cascades/{stream}/{}/recording",
                cluster.liveman, destination.0
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(released.status(), http::StatusCode::NO_CONTENT);
        wait_until(
            "released recording cascade is reaped",
            Duration::from_secs(20),
            || async {
                find_stream(&streams_of(destination.1).await, stream).is_none_or(|info| {
                    !info.publish.sessions.iter().any(|session| {
                        session.state != api::response::RTCPeerConnectionState::Closed
                    })
                })
            },
        )
        .await;
        let _ = publisher.close().await;
    }

    /// A single stream may fan out to more than one destination. Every node
    /// is capped at one viewer so the third viewer must create a second hop
    /// instead of being returned to the already-full first destination.
    #[tokio::test]
    async fn one_stream_cascades_to_two_destinations() {
        init_test_environment();
        let cluster = boot_cluster_with_cloud_limit(CascadeMode::Pull, Some(1)).await;
        let stream = "large-meeting";
        let publisher = whip_publish(&cluster, "edge0", stream).await;
        wait_liveman_sees(&cluster, stream).await;

        let (viewer1, _) = whep_viewer(&cluster, stream, "viewer1").await;
        let (viewer2, _) = whep_viewer(&cluster, stream, "viewer2").await;
        let (viewer3, _) = whep_viewer(&cluster, stream, "viewer3").await;

        for (address, destination) in [(cluster.edge1, "edge1"), (cluster.cloud, "cloud")] {
            wait_until(
                "destination has a connected cascade publisher and viewer",
                Duration::from_secs(20),
                || async {
                    let streams = streams_of(address).await;
                    find_stream(&streams, stream).is_some_and(|info| {
                        info.publish.sessions.iter().any(|session| {
                            session.state == api::response::RTCPeerConnectionState::Connected
                        }) && active_subs(info).len() == 1
                    })
                },
            )
            .await;
            assert!(
                find_stream(&streams_of(address).await, stream).is_some(),
                "{destination} must host the cascaded stream"
            );
        }
        wait_until(
            "anchor preserves both outbound cascade hops",
            Duration::from_secs(20),
            || async {
                find_stream(&streams_of(cluster.edge0).await, stream)
                    .is_some_and(|info| active_subs(info).len() == 2)
            },
        )
        .await;

        for peer in [publisher, viewer1, viewer2, viewer3] {
            let _ = peer.close().await;
        }
    }

    /// Cascade intents are keyed by stream and destination: two streams on two edges
    /// overflow independently, each cascades to the cloud, and neither
    /// edge ever carries the other's stream.
    #[tokio::test]
    async fn per_stream_cascade_intents_are_isolated() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Pull).await;
        let pub0 = whip_publish(&cluster, "edge0", "cam0").await;
        let pub1 = whip_publish(&cluster, "edge1", "cam1").await;
        wait_liveman_sees(&cluster, "cam0").await;
        wait_liveman_sees(&cluster, "cam1").await;

        // One direct viewer per stream fills each edge; the next viewer of
        // each stream overflows it.
        let (v0, _) = whep_viewer(&cluster, "cam0", "cam0-viewer1").await;
        let (v1, _) = whep_viewer(&cluster, "cam1", "cam1-viewer1").await;
        let (w0, _) = whep_viewer(&cluster, "cam0", "cam0-viewer2").await;
        let (w1, _) = whep_viewer(&cluster, "cam1", "cam1-viewer2").await;

        // Both streams cascade to the cloud with connected publishers.
        for stream in ["cam0", "cam1"] {
            wait_until(
                "cloud has the cascaded stream with a connected publisher",
                Duration::from_secs(20),
                || async {
                    let streams = streams_of(cluster.cloud).await;
                    match find_stream(&streams, stream) {
                        Some(s) => {
                            s.publish.sessions.iter().any(|p| {
                                p.state == api::response::RTCPeerConnectionState::Connected
                            })
                        }
                        None => false,
                    }
                },
            )
            .await;
        }

        // Each edge settles at exactly one outbound copy (its own hop), and
        // neither edge ever carries the other stream.
        for (addr, stream) in [(cluster.edge0, "cam0"), (cluster.edge1, "cam1")] {
            wait_until(
                "edge carries exactly one outbound copy of its own stream",
                Duration::from_secs(15),
                || async {
                    let streams = streams_of(addr).await;
                    match find_stream(&streams, stream) {
                        Some(s) => active_subs(s).len() == 1,
                        None => false,
                    }
                },
            )
            .await;
        }
        assert!(find_stream(&streams_of(cluster.edge0).await, "cam1").is_none());
        assert!(find_stream(&streams_of(cluster.edge1).await, "cam0").is_none());

        for peer in [pub0, pub1, v0, v1, w0, w1] {
            let _ = peer.close().await;
        }
    }

    /// A viewer that overflows the edge and immediately leaves must not
    /// cause create/destroy thrash: the supervisor may build the hop once,
    /// but the idle reaper tears it down and the edge settles back to a
    /// single outbound copy — and stays there.
    #[tokio::test]
    async fn viewer_churn_does_not_thrash_the_cascade() {
        init_test_environment();
        let cluster = boot_cluster(CascadeMode::Pull).await;
        let stream = "cam0";
        let publisher = whip_publish(&cluster, "edge0", stream).await;
        wait_liveman_sees(&cluster, stream).await;

        let (v1, _) = whep_viewer(&cluster, stream, "viewer1").await;
        wait_until(
            "viewer1 direct on the edge",
            Duration::from_secs(10),
            || async {
                let streams = streams_of(cluster.edge0).await;
                match find_stream(&streams, stream) {
                    Some(s) => active_subs(s).len() == 1,
                    None => false,
                }
            },
        )
        .await;

        // Overflow, then leave before the hop establishes.
        let (v2, _) = whep_viewer(&cluster, stream, "churn-viewer").await;
        let _ = v2.close().await;

        // Within a few idle/reaper cycles the cascade (if it was ever built)
        // is torn down and the edge settles back to the one direct viewer.
        wait_until(
            "cascade settled after churn",
            Duration::from_secs(20),
            || async {
                let streams = streams_of(cluster.edge0).await;
                match find_stream(&streams, stream) {
                    Some(s) => active_subs(s).len() == 1,
                    None => false,
                }
            },
        )
        .await;
        // No late re-establishment: still exactly one outbound copy seconds
        // later.
        tokio::time::sleep(Duration::from_secs(5)).await;
        let streams = streams_of(cluster.edge0).await;
        assert_eq!(
            active_subs(find_stream(&streams, stream).unwrap()).len(),
            1,
            "the edge must keep exactly one outbound copy (no re-cascade)"
        );
        // The leftover cloud stream is reaped too — liveman's idle teardown
        // kills the hop, and the node's own auto_delete_whep / orphan reaper
        // removes the empty stream after its grace.
        wait_until(
            "the cloud holds no leftover shell after churn",
            Duration::from_secs(20),
            || async { find_stream(&streams_of(cluster.cloud).await, stream).is_none() },
        )
        .await;

        let _ = publisher.close().await;
        let _ = v1.close().await;
    }
}
