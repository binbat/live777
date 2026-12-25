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

#[cfg(all(feature = "cascade", feature = "sqlite"))]
mod common;

#[cfg(all(feature = "cascade", feature = "sqlite"))]
mod cascade_cluster {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Once};
    use std::time::Duration;

    use tokio::net::TcpListener;
    use tokio::sync::{Notify, oneshot, watch};
    use webrtc::media_stream::MediaStreamTrack;
    use webrtc::media_stream::track_local::TrackLocal;
    use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
    use webrtc::peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceGatheringState, RTCPeerConnectionState,
        RTCSessionDescription,
    };
    use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};

    use rtc::rtp::header::Header;
    use rtc::rtp::packet::Packet;
    use rtc::rtp_transceiver::rtp_sender::{
        RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
    };

    use liveman::config::{CascadeMode, CheckCascadeTickTime};

    use crate::common::shutdown_signal;

    static TRACING_INIT: Once = Once::new();

    fn init_test_environment() {
        TRACING_INIT.call_once(|| {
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
        edge0: SocketAddr,
        edge1: SocketAddr,
        cloud: SocketAddr,
        /// Kept alive for the cluster's lifetime; dropping it stops liveman.
        _liveman_shutdown: oneshot::Sender<()>,
    }

    async fn boot_liveion(strategy_edit: impl FnOnce(&mut liveion::config::Config)) -> SocketAddr {
        let mut cfg = liveion::config::Config::default();
        cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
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
    fn liveman_config(
        mode: CascadeMode,
        liveman: SocketAddr,
        edge0: SocketAddr,
        edge1: SocketAddr,
        cloud: SocketAddr,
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
                ..Default::default()
            },
        ];
        cfg.cascade.mode = mode;
        cfg.cascade.close_other_sub = true;
        cfg.cascade.check_tick_time = CheckCascadeTickTime(1000);
        cfg.cascade.maximum_idle_time = 1000;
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
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        // Bound first: `http.public` (the pinned cascade endpoint nodes push
        // to) is derived from the real address by validate().
        let cfg = liveman_config(mode, addr, edge0, edge1, cloud);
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
        let edge0 = boot_liveion(|_| {}).await;
        let edge1 = boot_liveion(|_| {}).await;
        let cloud = boot_liveion(|cfg| {
            // Torn-down cascaded streams must vanish quickly so the next
            // viewer goes direct to the edge again.
            cfg.strategy.auto_delete_whep = api::strategy::AutoDestrayTime(500);
        })
        .await;

        let (liveman, shutdown) = boot_liveman(mode, edge0, edge1, cloud).await;
        Cluster {
            liveman,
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
        });
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs().unwrap();
        let peer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_handler(handler)
                .with_udp_addrs(crate::common::loopback_ice_udp_addrs())
                .with_configuration(RTCConfigurationBuilder::new().build())
                .build()
                .await
                .unwrap(),
        );
        (peer, state_rx, gather_complete)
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

    async fn post_sdp(client: &reqwest::Client, url: String, sdp: String) -> String {
        let res = client
            .post(url)
            .header(http::header::CONTENT_TYPE, "application/sdp")
            .body(sdp)
            .send()
            .await
            .unwrap();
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
            Some(
                RTCRtpTransceiverInit::default()
                    .with_direction(RTCRtpTransceiverDirection::Recvonly)
                    .with_streams(vec![])
                    .with_send_encodings(vec![]),
            ),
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
        )
        .await;
        peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
            .await
            .unwrap();
        wait_connected(state_rx.clone(), who).await;
        (peer, state_rx)
    }

    /// The camera: a WHIP publisher pinned to its edge node through liveman,
    /// so a new stream can never land on the cloud directly.
    async fn whip_publish(cluster: &Cluster, alias: &str, stream: &str) -> Arc<dyn PeerConnection> {
        let (peer, state_rx, gather_complete) = build_peer().await;
        let track: Arc<dyn TrackLocal> = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            stream.to_string(),
            format!("{stream}-video"),
            stream.to_string(),
            RtpCodecKind::Video,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(
                        RTCRtpCodingParameters::default().with_ssrc(0xca5cade0),
                    )
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type("video/VP8".to_owned())
                            .with_clock_rate(90000)
                            .with_channels(0)
                            .with_sdp_fmtp_line(String::new())
                            .with_rtcp_feedback(vec![]),
                    ),
            ],
        )));
        peer.add_track(track.clone()).await.unwrap();
        let offer = peer.create_offer(None).await.unwrap();
        peer.set_local_description(offer).await.unwrap();
        gather_fully(&gather_complete).await;
        let offer_sdp = peer.local_description().await.unwrap().sdp;

        let answer = post_sdp(
            &reqwest::Client::new(),
            format!(
                "http://{}{}",
                cluster.liveman,
                api::path::whip_with_node(stream, alias)
            ),
            offer_sdp,
        )
        .await;
        peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
            .await
            .unwrap();
        wait_connected(state_rx, "publisher").await;

        // Pump dummy VP8 packets so codec-readiness checks (WHEP sources,
        // subscriber answers) see real media. Stops on its own when the
        // peer closes (writes start failing).
        tokio::spawn(async move {
            let mut sequence_number: u16 = 0;
            let mut timestamp: u32 = 0;
            loop {
                let packet = Packet::new(
                    Header::default()
                        .with_version(2)
                        .with_payload_type(96)
                        .with_sequence_number(sequence_number)
                        .with_timestamp(timestamp)
                        .with_ssrc(0xca5cade0),
                    // Minimal VP8 payload descriptor + dummy picture data;
                    // the SFU forwards RTP without parsing the payload.
                    vec![0x10, 0x80, 0x01, 0x02, 0x03, 0x04].into(),
                );
                if track.write_rtp(packet).await.is_err() {
                    break;
                }
                sequence_number = sequence_number.wrapping_add(1);
                timestamp = timestamp.wrapping_add(3000);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        peer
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
        let res = reqwest::Client::new()
            .delete(format!(
                "http://{}/session/{}/{}",
                cluster.liveman, stream, session
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(http::StatusCode::NO_CONTENT, res.status());
    }

    /// liveman learns a stream exists (on any node) via SSE/poll snapshots.
    async fn wait_liveman_sees(cluster: &Cluster, stream: &str) {
        wait_until(
            "liveman sees the stream",
            Duration::from_secs(10),
            || async {
                let res = reqwest::get(format!(
                    "http://{}{}",
                    cluster.liveman,
                    api::path::streams("")
                ))
                .await
                .unwrap();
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

    /// Pull-mode cascade between auth-protected nodes: liveman forwards the
    /// source node's raw token in `POST /api/cascade/{stream}`, and the
    /// destination node must emit `Authorization: Bearer <token>` on the
    /// upstream WHEP leg.
    #[tokio::test]
    async fn cascade_pull_authenticates_protected_nodes() {
        init_test_environment();
        const EDGE0_TOK: &str = "edge0-tok";
        const EDGE1_TOK: &str = "edge1-tok";
        const CLOUD_TOK: &str = "cloud-tok";
        let edge0 = boot_liveion(|cfg| {
            cfg.auth.tokens = vec![EDGE0_TOK.to_string()];
        })
        .await;
        let edge1 = boot_liveion(|cfg| {
            cfg.auth.tokens = vec![EDGE1_TOK.to_string()];
        })
        .await;
        let cloud = boot_liveion(|cfg| {
            cfg.auth.tokens = vec![CLOUD_TOK.to_string()];
            cfg.strategy.auto_delete_whep = api::strategy::AutoDestrayTime(500);
        })
        .await;

        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let liveman_addr = listener.local_addr().unwrap();
        let mut cfg = liveman_config(CascadeMode::Pull, liveman_addr, edge0, edge1, cloud);
        cfg.nodes[0].token = EDGE0_TOK.to_string();
        cfg.nodes[1].token = EDGE1_TOK.to_string();
        cfg.nodes[2].token = CLOUD_TOK.to_string();
        cfg.validate().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(liveman::serve(cfg, listener, async {
            let _ = rx.await;
        }));
        let cluster = Cluster {
            liveman: liveman_addr,
            edge0,
            edge1,
            cloud,
            _liveman_shutdown: tx,
        };

        let stream = "cam0";
        let publisher = whip_publish(&cluster, "edge0", stream).await;
        wait_liveman_sees(&cluster, stream).await;

        let (v1, _) = whep_viewer(&cluster, stream, "viewer1").await;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        wait_until(
            "edge0 has one direct viewer",
            Duration::from_secs(10),
            || async {
                let res = client
                    .get(format!("http://{edge0}{}", api::path::streams("")))
                    .bearer_auth(EDGE0_TOK)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(res.status(), http::StatusCode::OK);
                let streams: Vec<api::response::Stream> = res.json().await.unwrap();
                find_stream(&streams, stream).is_some_and(|s| active_subs(s).len() == 1)
            },
        )
        .await;

        let (v2, _) = whep_viewer(&cluster, stream, "viewer2").await;
        wait_until(
            "cloud establishes authenticated pull cascade from edge0",
            Duration::from_secs(20),
            || async {
                let res = client
                    .get(format!("http://{cloud}{}", api::path::streams("")))
                    .bearer_auth(CLOUD_TOK)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(res.status(), http::StatusCode::OK);
                let streams: Vec<api::response::Stream> = res.json().await.unwrap();
                find_stream(&streams, stream).is_some_and(|s| {
                    s.publish
                        .sessions
                        .iter()
                        .any(|p| p.state == api::response::RTCPeerConnectionState::Connected)
                })
            },
        )
        .await;

        for peer in [publisher, v1, v2] {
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

    /// Cascade intents are keyed by stream: two streams on two edges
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

    #[derive(Default)]
    struct KeyframeDeliverInterceptor {
        read_queue: std::collections::VecDeque<rtc::interceptor::TaggedPacket>,
        write_queue: std::collections::VecDeque<rtc::interceptor::TaggedPacket>,
    }

    impl
        rtc::sansio::Protocol<
            rtc::interceptor::TaggedPacket,
            rtc::interceptor::TaggedPacket,
            rtc::interceptor::TaggedInterceptorEvent,
        > for KeyframeDeliverInterceptor
    {
        type Rout = rtc::interceptor::TaggedPacket;
        type Wout = rtc::interceptor::TaggedPacket;
        type Eout = rtc::interceptor::TaggedInterceptorEvent;
        type Time = std::time::Instant;
        type Error = rtc::shared::error::Error;

        fn handle_read(
            &mut self,
            mut msg: rtc::interceptor::TaggedPacket,
        ) -> std::result::Result<(), Self::Error> {
            if let rtc::interceptor::Packet::Rtcp(ref packets) = msg.message.packet {
                let keyframes: Vec<_> = packets
                    .iter()
                    .filter(|p| {
                        let any = p.as_any();
                        any.is::<rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication>()
                            || any.is::<rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest>()
                    })
                    .map(|p| p.cloned())
                    .collect();
                if !keyframes.is_empty() {
                    msg.message.packet = rtc::interceptor::Packet::Rtcp(keyframes);
                    msg.message
                        .add(rtc::interceptor::Attribute::DeliverToApplication);
                }
            }
            self.read_queue.push_back(msg);
            Ok(())
        }

        fn poll_read(&mut self) -> Option<Self::Rout> {
            self.read_queue.pop_front()
        }

        fn handle_write(
            &mut self,
            msg: rtc::interceptor::TaggedPacket,
        ) -> std::result::Result<(), Self::Error> {
            self.write_queue.push_back(msg);
            Ok(())
        }

        fn poll_write(&mut self) -> Option<Self::Wout> {
            self.write_queue.pop_front()
        }

        fn handle_event(
            &mut self,
            _evt: rtc::interceptor::TaggedInterceptorEvent,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn poll_event(&mut self) -> Option<Self::Eout> {
            None
        }

        fn handle_timeout(
            &mut self,
            _now: std::time::Instant,
        ) -> std::result::Result<(), Self::Error> {
            Ok(())
        }

        fn poll_timeout(&mut self) -> Option<Self::Time> {
            None
        }

        fn close(&mut self, _now: std::time::Instant) -> std::result::Result<(), Self::Error> {
            self.read_queue.clear();
            self.write_queue.clear();
            Ok(())
        }
    }

    impl rtc::interceptor::Interceptor for KeyframeDeliverInterceptor {
        fn bind_local_stream(&mut self, _info: &rtc::interceptor::StreamInfo) {}
        fn unbind_local_stream(&mut self, _info: &rtc::interceptor::StreamInfo) {}
        fn bind_remote_stream(&mut self, _info: &rtc::interceptor::StreamInfo) {}
        fn unbind_remote_stream(&mut self, _info: &rtc::interceptor::StreamInfo) {}
    }

    #[derive(Clone)]
    struct TrackCapturingHandler {
        state_tx: watch::Sender<RTCPeerConnectionState>,
        gather_complete: Arc<Notify>,
        tracks_tx: tokio::sync::mpsc::UnboundedSender<
            Arc<dyn webrtc::media_stream::track_remote::TrackRemote>,
        >,
    }

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for TrackCapturingHandler {
        async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
            let _ = self.state_tx.send(state);
        }
        async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
            if state == RTCIceGatheringState::Complete {
                self.gather_complete.notify_one();
            }
        }
        async fn on_track(&self, track: Arc<dyn webrtc::media_stream::track_remote::TrackRemote>) {
            let _ = self.tracks_tx.send(track);
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ReceivedKeyframeFeedback {
        Pli {
            media_ssrc: u32,
        },
        Fir {
            media_ssrc: u32,
            fir: Vec<(u32, u8)>,
        },
    }

    /// A late-joining viewer behind a 2-hop cascade (`edge0 -> cloud ->
    /// viewer2`) sends RFC 5104 FIR and PLI keyframe requests; both SFU hops
    /// must relay and remap SSRCs all the way back to the edge publisher,
    /// emitting valid RFC 5104 FIR packets with monotonically incrementing
    /// sequence numbers.
    #[tokio::test]
    async fn cascaded_viewer_keyframe_feedback_reaches_edge_publisher() {
        use rtc::rtcp::payload_feedbacks::full_intra_request::{FirEntry, FullIntraRequest};
        use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
        use webrtc::media_stream::track_local::TrackLocalEvent;
        use webrtc::media_stream::track_remote::TrackRemoteEvent;

        init_test_environment();
        const PUB_SSRC: u32 = 0xca5cade0;

        for mode in [CascadeMode::Pull, CascadeMode::Push] {
            let cluster = boot_cluster(mode.clone()).await;
            let stream = "cam0";

            // Build WHIP publisher with a test interceptor that exposes
            // inbound PLI/FIR on TrackLocal::poll().
            let (pub_state_tx, pub_state_rx) = watch::channel(RTCPeerConnectionState::New);
            let pub_gather = Arc::new(Notify::new());
            let pub_handler: Arc<dyn PeerConnectionEventHandler> = Arc::new(StateHandler {
                state_tx: pub_state_tx,
                gather_complete: pub_gather.clone(),
            });
            let mut pub_me = MediaEngine::default();
            pub_me.register_default_codecs().unwrap();
            let pub_registry = rtc::interceptor::Registry::new().with(
                rtc::interceptor::Slot::App.wire_side(1),
                KeyframeDeliverInterceptor::default(),
            );
            let publisher: Arc<dyn PeerConnection> = Arc::new(
                PeerConnectionBuilder::new()
                    .with_media_engine(pub_me)
                    .with_interceptor_registry(pub_registry)
                    .with_handler(pub_handler)
                    .with_udp_addrs(crate::common::loopback_ice_udp_addrs())
                    .with_configuration(RTCConfigurationBuilder::new().build())
                    .build()
                    .await
                    .unwrap(),
            );
            let pub_track: Arc<dyn TrackLocal> =
                Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
                    stream.to_string(),
                    format!("{stream}-video"),
                    stream.to_string(),
                    RtpCodecKind::Video,
                    vec![
                        RTCRtpEncodingParameters::default()
                            .with_rtp_coding_parameters(
                                RTCRtpCodingParameters::default().with_ssrc(PUB_SSRC),
                            )
                            .with_codec(
                                RTCRtpCodec::default()
                                    .with_mime_type("video/VP8".to_owned())
                                    .with_clock_rate(90000)
                                    .with_channels(0)
                                    .with_sdp_fmtp_line(String::new())
                                    .with_rtcp_feedback(vec![]),
                            ),
                    ],
                )));
            publisher.add_track(pub_track.clone()).await.unwrap();
            let offer = publisher.create_offer(None).await.unwrap();
            publisher.set_local_description(offer).await.unwrap();
            gather_fully(&pub_gather).await;
            let answer = post_sdp(
                &reqwest::Client::new(),
                format!(
                    "http://{}{}",
                    cluster.liveman,
                    api::path::whip_with_node(stream, "edge0")
                ),
                publisher.local_description().await.unwrap().sdp,
            )
            .await;
            publisher
                .set_remote_description(RTCSessionDescription::answer(answer).unwrap())
                .await
                .unwrap();
            wait_connected(pub_state_rx, "feedback-publisher").await;

            let (fb_tx, mut fb_rx) = tokio::sync::mpsc::unbounded_channel();
            let fb_track = pub_track.clone();
            tokio::spawn(async move {
                while let Some(event) = fb_track.poll().await {
                    if let TrackLocalEvent::OnRtcpPacket(packets) = event {
                        for packet in packets {
                            let any = packet.as_any();
                            if let Some(pli) = any.downcast_ref::<PictureLossIndication>() {
                                let _ = fb_tx.send(ReceivedKeyframeFeedback::Pli {
                                    media_ssrc: pli.media_ssrc,
                                });
                            } else if let Some(fir) = any.downcast_ref::<FullIntraRequest>() {
                                let _ = fb_tx.send(ReceivedKeyframeFeedback::Fir {
                                    media_ssrc: fir.media_ssrc,
                                    fir: fir
                                        .fir
                                        .iter()
                                        .map(|e| (e.ssrc, e.sequence_number))
                                        .collect(),
                                });
                            }
                        }
                    }
                }
            });

            let rtp_track = pub_track.clone();
            tokio::spawn(async move {
                let mut seq: u16 = 0;
                let mut ts: u32 = 0;
                loop {
                    let pkt = Packet::new(
                        Header::default()
                            .with_version(2)
                            .with_payload_type(96)
                            .with_sequence_number(seq)
                            .with_timestamp(ts)
                            .with_ssrc(PUB_SSRC),
                        vec![0x10, 0x80, 0x01, 0x02, 0x03, 0x04].into(),
                    );
                    if rtp_track.write_rtp(pkt).await.is_err() {
                        break;
                    }
                    seq = seq.wrapping_add(1);
                    ts = ts.wrapping_add(3000);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });

            wait_liveman_sees(&cluster, stream).await;

            // Fill edge0 (sub_max = 1), then connect viewer2 so liveman
            // cascades cam0 to cloud and routes viewer2 there.
            let (v1, _) = whep_viewer(&cluster, stream, "viewer1").await;

            let (v2_state_tx, v2_state_rx) = watch::channel(RTCPeerConnectionState::New);
            let v2_gather = Arc::new(Notify::new());
            let (v2_tracks_tx, mut v2_tracks_rx) = tokio::sync::mpsc::unbounded_channel();
            let v2_handler: Arc<dyn PeerConnectionEventHandler> = Arc::new(TrackCapturingHandler {
                state_tx: v2_state_tx,
                gather_complete: v2_gather.clone(),
                tracks_tx: v2_tracks_tx,
            });
            let mut v2_me = MediaEngine::default();
            v2_me.register_default_codecs().unwrap();
            let v2: Arc<dyn PeerConnection> = Arc::new(
                PeerConnectionBuilder::new()
                    .with_media_engine(v2_me)
                    .with_handler(v2_handler)
                    .with_udp_addrs(crate::common::loopback_ice_udp_addrs())
                    .with_configuration(RTCConfigurationBuilder::new().build())
                    .build()
                    .await
                    .unwrap(),
            );
            v2.add_transceiver_from_kind(
                RtpCodecKind::Video,
                Some(
                    RTCRtpTransceiverInit::default()
                        .with_direction(RTCRtpTransceiverDirection::Recvonly)
                        .with_streams(vec![])
                        .with_send_encodings(vec![]),
                ),
            )
            .await
            .unwrap();
            let v2_offer = v2.create_offer(None).await.unwrap();
            v2.set_local_description(v2_offer).await.unwrap();
            gather_fully(&v2_gather).await;
            let v2_answer = post_sdp(
                &reqwest::Client::new(),
                format!("http://{}{}", cluster.liveman, api::path::whep(stream)),
                v2.local_description().await.unwrap().sdp,
            )
            .await;
            v2.set_remote_description(RTCSessionDescription::answer(v2_answer).unwrap())
                .await
                .unwrap();
            wait_connected(v2_state_rx, "viewer2").await;

            // Confirm the cascade actually landed on cloud and media is flowing
            // to viewer2 (so both SFU hops have bound source_ssrc).
            let remote_track = tokio::time::timeout(Duration::from_secs(15), v2_tracks_rx.recv())
                .await
                .expect("timed out waiting for viewer2 remote track")
                .expect("viewer2 track channel closed");
            tokio::time::timeout(Duration::from_secs(15), async {
                while let Some(evt) = remote_track.poll().await {
                    if matches!(evt, TrackRemoteEvent::OnRtpPacket(_)) {
                        break;
                    }
                }
            })
            .await
            .expect("timed out waiting for viewer2 first RTP packet");

            let viewer_ssrc = *remote_track
                .ssrcs()
                .await
                .first()
                .expect("viewer2 remote track must have an SSRC");
            assert_ne!(
                viewer_ssrc, PUB_SSRC,
                "mode={mode:?}: viewer2 must see cloud's remapped SSRC"
            );

            // Wait past the cumulative 7.5s (0.5+1+2+4s) `spawn_startup_pli_burst`
            // window on all hops (viewer1, edge0->cloud cascade hop, viewer2)
            // plus the 500ms egress throttle cooldown, then drain any startup
            // PLIs already delivered so assertions observe only viewer2's
            // requests — even under slow CI scheduling.
            tokio::time::sleep(Duration::from_millis(8200)).await;
            while fb_rx.try_recv().is_ok() {}

            // FIR #1 from viewer2 -> expects RFC 5104 FIR with seq 1.
            remote_track
                .write_rtcp(vec![Box::new(
                    FullIntraRequest::default()
                        .with_sender_ssrc(0)
                        .with_media_ssrc(0)
                        .with_fir(vec![
                            FirEntry::default()
                                .with_ssrc(viewer_ssrc)
                                .with_sequence_number(10),
                        ]),
                )])
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(fb) = fb_rx.recv().await {
                    if let ReceivedKeyframeFeedback::Fir { media_ssrc, fir } = fb {
                        assert_eq!(media_ssrc, 0, "mode={mode:?}: RFC 5104 FIR media_ssrc");
                        assert_eq!(
                            fir,
                            vec![(PUB_SSRC, 1)],
                            "mode={mode:?}: FIR #1 remapped SSRC and seq"
                        );
                        return;
                    }
                }
                panic!("mode={mode:?}: publisher feedback channel closed waiting for FIR #1");
            })
            .await
            .unwrap_or_else(|_| panic!("mode={mode:?}: timed out waiting for relayed FIR #1"));

            // Wait past the 500ms egress throttle, then FIR #2 -> seq 2.
            tokio::time::sleep(Duration::from_millis(550)).await;
            remote_track
                .write_rtcp(vec![Box::new(
                    FullIntraRequest::default()
                        .with_sender_ssrc(0)
                        .with_media_ssrc(0)
                        .with_fir(vec![
                            FirEntry::default()
                                .with_ssrc(viewer_ssrc)
                                .with_sequence_number(11),
                        ]),
                )])
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(fb) = fb_rx.recv().await {
                    if let ReceivedKeyframeFeedback::Fir { media_ssrc, fir } = fb {
                        assert_eq!(media_ssrc, 0, "mode={mode:?}: RFC 5104 FIR media_ssrc");
                        assert_eq!(
                            fir,
                            vec![(PUB_SSRC, 2)],
                            "mode={mode:?}: FIR #2 remapped SSRC and seq"
                        );
                        return;
                    }
                }
                panic!("mode={mode:?}: publisher feedback channel closed waiting for FIR #2");
            })
            .await
            .unwrap_or_else(|_| panic!("mode={mode:?}: timed out waiting for relayed FIR #2"));

            // Wait past the 500ms egress throttle, then drain any background
            // startup PLIs before sending viewer2's PLI.
            tokio::time::sleep(Duration::from_millis(550)).await;
            while fb_rx.try_recv().is_ok() {}
            remote_track
                .write_rtcp(vec![Box::new(
                    PictureLossIndication::default()
                        .with_sender_ssrc(0)
                        .with_media_ssrc(viewer_ssrc),
                )])
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(fb) = fb_rx.recv().await {
                    if fb
                        == (ReceivedKeyframeFeedback::Pli {
                            media_ssrc: PUB_SSRC,
                        })
                    {
                        return;
                    }
                }
                panic!("mode={mode:?}: publisher feedback channel closed waiting for PLI");
            })
            .await
            .unwrap_or_else(|_| panic!("mode={mode:?}: timed out waiting for relayed PLI"));

            for peer in [publisher, v1, v2] {
                let _ = peer.close().await;
            }
        }
    }
}
