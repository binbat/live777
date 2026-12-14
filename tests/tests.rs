#[cfg(any(feature = "metrics", feature = "usage"))]
use std::sync::Arc;
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Once,
};

#[cfg(any(feature = "metrics", feature = "usage"))]
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use tokio::net::TcpListener;
#[cfg(any(feature = "metrics", feature = "usage"))]
use tokio::sync::Notify;
#[cfg(any(feature = "rsmpeg", feature = "metrics"))]
use tokio_util::sync::CancellationToken;
#[cfg(any(feature = "metrics", feature = "usage"))]
use webrtc::media_stream::MediaStreamTrack;
#[cfg(any(feature = "metrics", feature = "usage"))]
use webrtc::media_stream::track_local::TrackLocal;
#[cfg(any(feature = "metrics", feature = "usage"))]
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
#[cfg(any(feature = "metrics", feature = "usage"))]
use webrtc::peer_connection::{PeerConnection, RTCSessionDescription};

#[cfg(feature = "metrics")]
use rtc::ice::network_type::NetworkType;
#[cfg(feature = "metrics")]
use webrtc::peer_connection::{
    MediaEngine, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceGatheringState, SettingEngineBuilder,
};
#[cfg(feature = "metrics")]
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};

mod common;
use common::shutdown_signal;

#[cfg(any(feature = "rsmpeg", feature = "metrics"))]
const CONNECTION_WAIT_ATTEMPTS: usize = 300;
const WEBRTC_ICE_UDP_ADDRS: &str = "127.0.0.1:0";

static TRACING_INIT: Once = Once::new();

/// Metrics registration is process-global and panics on a second call;
/// nextest isolates test processes, but plain `cargo test` shares one, so
/// every test that needs the registry must go through this single `Once`.
#[cfg(feature = "metrics")]
static METRICS_REGISTER: Once = Once::new();

fn init_liveion_test_environment() {
    TRACING_INIT.call_once(|| {
        // These tests run both WebRTC peers locally. Pin ICE candidates to
        // loopback so CI runners cannot choose an unroutable host interface.
        unsafe {
            std::env::set_var("LIVE777_WEBRTC_ICE_UDP_ADDRS", WEBRTC_ICE_UDP_ADDRS);
        }

        let filter = std::env::var("RUST_LOG")
            .unwrap_or_else(|_| "live777=info,liveion=info,livetwo=info,libwish=info".to_string());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_test_writer()
            .try_init();
    });
}

#[test]
fn liveion_test_environment_pins_webrtc_ice_to_loopback() {
    init_liveion_test_environment();

    assert_eq!(
        std::env::var("LIVE777_WEBRTC_ICE_UDP_ADDRS").as_deref(),
        Ok(WEBRTC_ICE_UDP_ADDRS)
    );
    assert_eq!(
        livetwo::utils::webrtc::ice_udp_addrs(),
        vec![WEBRTC_ICE_UDP_ADDRS.parse::<SocketAddr>().unwrap()]
    );
}

#[cfg(feature = "metrics")]
struct TempFileGuard(std::path::PathBuf);

#[cfg(feature = "metrics")]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Shared publisher for the mux tests: an SDP-file input fed hand-crafted H264
/// RTP packets (no encoder needed; the assertions are on session state and byte
/// counters, which do not depend on the payloads being decodable).
#[cfg(feature = "metrics")]
fn spawn_sdp_h264_publisher(
    ct: CancellationToken,
    addr: SocketAddr,
) -> (tokio::task::JoinHandle<anyhow::Result<()>>, TempFileGuard) {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let rtp_port = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    // SDP-file input: livetwo binds the RTP listen port from the SDP.
    let sdp_path = std::env::temp_dir().join(format!("live777-mux-test-{rtp_port}.sdp"));
    std::fs::write(
        &sdp_path,
        format!(
            "v=0\n\
             o=- 0 0 IN IP4 127.0.0.1\n\
             s=H264 mux test\n\
             c=IN IP4 127.0.0.1\n\
             t=0 0\n\
             m=video {rtp_port} RTP/AVP 96\n\
             a=rtpmap:96 H264/90000\n"
        ),
    )
    .unwrap();
    let guard = TempFileGuard(sdp_path.clone());

    let handle_whip = tokio::spawn(livetwo::whip::into(
        ct.clone(),
        sdp_path.to_string_lossy().to_string(),
        format!("http://{addr}{}", api::path::whip("-")),
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
    ));

    // Feed plausible-looking H264 RTP (SPS then IDRs) into the SDP port.
    tokio::spawn(async move {
        let socket = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let target = SocketAddr::new(ip, rtp_port);
        let mut seq = 0u16;
        let mut timestamp = 0u32;
        // SPS/PPS bytes then an IDR, good enough for the SFU's packet path.
        let payloads: [&[u8]; 3] = [
            &[0x67, 0x42, 0x00, 0x1e],
            &[0x68, 0xce, 0x06, 0xe2],
            &[0x65, 0x88, 0x84, 0x21, 0xa0],
        ];
        let mut i = 0usize;
        loop {
            let mut packet = vec![
                0x80,
                96 | 0x80, // V=2, marker
                (seq >> 8) as u8,
                seq as u8,
                (timestamp >> 24) as u8,
                (timestamp >> 16) as u8,
                (timestamp >> 8) as u8,
                timestamp as u8,
                0x77,
                0x66,
                0x55,
                0x44, // SSRC
            ];
            packet.extend_from_slice(payloads[i % payloads.len()]);
            if socket.send_to(&packet, target).await.is_err() {
                return;
            }
            seq = seq.wrapping_add(1);
            i += 1;
            timestamp = timestamp.wrapping_add(3000);
            tokio::select! {
                _ = ct.cancelled() => return,
                _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
            }
        }
    });

    (handle_whip, guard)
}

#[cfg(feature = "metrics")]
struct GatherCompleteHandler(Arc<Notify>);

#[cfg(feature = "metrics")]
#[async_trait::async_trait]
impl PeerConnectionEventHandler for GatherCompleteHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.0.notify_one();
        }
    }
}

#[cfg(feature = "metrics")]
async fn whep_handshake_with_network(
    addr: SocketAddr,
    network_type: NetworkType,
) -> (Arc<dyn PeerConnection>, String) {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let gather_complete = Arc::new(Notify::new());
    let builder = PeerConnectionBuilder::<SocketAddr>::new()
        .with_media_engine(media_engine)
        .with_handler(Arc::new(GatherCompleteHandler(gather_complete.clone())))
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_network_types(vec![network_type])
                .build(),
        )
        .with_configuration(RTCConfigurationBuilder::new().build());
    let builder = match network_type {
        NetworkType::Tcp4 | NetworkType::Tcp6 => {
            builder.with_tcp_addrs(vec!["127.0.0.1:0".parse().unwrap()])
        }
        _ => builder.with_udp_addrs(vec!["127.0.0.1:0".parse().unwrap()]),
    };
    let peer: Arc<dyn PeerConnection> = Arc::new(builder.build().await.unwrap());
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
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gather_complete.notified(),
    )
    .await
    .expect("client ICE gathering timed out");
    let offer_sdp = peer.local_description().await.unwrap().sdp;

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::whep("-")))
        .header(http::header::CONTENT_TYPE, "application/sdp")
        .body(offer_sdp)
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::CREATED, res.status());
    let answer = res.text().await.unwrap();
    (peer, answer)
}

#[cfg(feature = "metrics")]
fn assert_answer_candidates(
    answer: &str,
    expected_udp_port: Option<u16>,
    expected_tcp_port: Option<u16>,
) {
    let candidates: Vec<Vec<&str>> = answer
        .lines()
        .filter_map(|line| line.strip_prefix("a=candidate:"))
        .map(|cand| cand.split_whitespace().collect())
        .collect();

    if let Some(udp_port) = expected_udp_port {
        let udp_candidates: Vec<_> = candidates
            .iter()
            .filter(|parts| parts.get(2).is_some_and(|p| p.eq_ignore_ascii_case("udp")))
            .collect();
        assert!(
            !udp_candidates.is_empty(),
            "answer must advertise at least one UDP host candidate:\n{answer}"
        );
        let expected_port_str = udp_port.to_string();
        assert!(
            udp_candidates.iter().all(|parts| {
                parts.get(5) == Some(&expected_port_str.as_str()) && parts.get(7) == Some(&"host")
            }),
            "every UDP candidate in answer must use the shared mux port {udp_port}:\n{answer}"
        );
        assert!(
            answer.contains(&format!(" 127.0.0.1 {udp_port} typ host")),
            "answer must advertise 127.0.0.1:{udp_port} as a UDP host candidate:\n{answer}"
        );
    }

    if let Some(tcp_port) = expected_tcp_port {
        let passive_tcp_candidates: Vec<_> = candidates
            .iter()
            .filter(|parts| {
                parts.get(2).is_some_and(|p| p.eq_ignore_ascii_case("tcp"))
                    && parts.windows(2).any(|w| w == ["tcptype", "passive"])
            })
            .collect();
        let expected_port_str = tcp_port.to_string();
        assert!(
            !passive_tcp_candidates.is_empty()
                && passive_tcp_candidates
                    .iter()
                    .all(|parts| parts.get(5) == Some(&expected_port_str.as_str())),
            "every passive TCP candidate in answer must use the shared mux port {tcp_port}:\n{answer}"
        );
        assert!(
            answer.contains(&format!(" 127.0.0.1 {tcp_port} typ host tcptype passive")),
            "answer must advertise the shared TCP listener as a passive host candidate:\n{answer}"
        );
    }
}

/// Raw WHEP client that speaks UDP only, verifying the server's SDP answer
/// points every UDP host candidate at `udp_port` (and optionally advertises
/// `tcp_port` as a passive TCP candidate).
#[cfg(feature = "metrics")]
async fn whep_subscribe_over_udp(
    addr: SocketAddr,
    udp_port: u16,
    tcp_port: Option<u16>,
) -> Arc<dyn PeerConnection> {
    let (peer, answer) = whep_handshake_with_network(addr, NetworkType::Udp4).await;
    assert_answer_candidates(&answer, Some(udp_port), tcp_port);
    peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();
    peer
}

/// Raw WHEP client that only speaks ICE-TCP (no UDP on the client side):
/// offer/answer over HTTP, then the server dials nothing — the client dials
/// the shared listener's passive candidate. Asserts the answer advertises
/// exactly that shared port. The caller keeps the returned peer alive.
#[cfg(feature = "metrics")]
async fn whep_subscribe_over_ice_tcp(addr: SocketAddr, tcp_port: u16) -> Arc<dyn PeerConnection> {
    let (peer, answer) = whep_handshake_with_network(addr, NetworkType::Tcp4).await;
    assert_answer_candidates(&answer, None, Some(tcp_port));
    peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();
    peer
}

#[cfg(feature = "metrics")]
async fn wait_for_mux_sessions_connected(
    addr: SocketAddr,
    expected_subscribers: usize,
    handle_whip: &tokio::task::JoinHandle<anyhow::Result<()>>,
    label: &str,
) {
    let mut ok = false;
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        let body = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
            .await
            .unwrap()
            .json::<Vec<api::response::Stream>>()
            .await
            .unwrap_or_default();

        if let Some(stream) = body.into_iter().find(|i| i.id == "-") {
            let publish_connected = stream
                .publish
                .sessions
                .first()
                .is_some_and(|s| s.state == api::response::RTCPeerConnectionState::Connected);
            let subscribers_connected = stream.subscribe.sessions.len() == expected_subscribers
                && stream
                    .subscribe
                    .sessions
                    .iter()
                    .all(|s| s.state == api::response::RTCPeerConnectionState::Connected);
            let stats_ready = stream.stats.publish.bytes > 0 && stream.stats.subscribe.bytes > 0;
            if publish_connected && subscribers_connected && stats_ready {
                ok = true;
                break;
            }
        }

        if handle_whip.is_finished() {
            panic!("WHIP task exited before {label} sessions connected");
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    assert!(
        ok,
        "{label} sessions did not all connect within {}ms",
        CONNECTION_WAIT_ATTEMPTS * 100
    );
}

/// Single-port mux mode (`[webrtc] ice_udp_mux`): one fixed UDP port carries the
/// publisher AND two subscribers — three server-side sessions on one socket. With
/// per-connection binds a fixed port fails the second session with EADDRINUSE.
///
/// No encoder needed: the publisher is an SDP-file input fed hand-crafted H264
/// RTP packets; the assertions are on SDP host candidates, session state, and
/// byte counters, which do not depend on the payloads being decodable.
#[cfg(feature = "metrics")]
#[tokio::test]
async fn test_liveion_ice_udp_mux_single_port() {
    init_liveion_test_environment();
    METRICS_REGISTER.call_once(liveion::metrics_register);

    // Reserve a fixed UDP port, then hand it over: the test's point is that
    // one *pinned* UDP port serves every session, so port 0 (ephemeral) is off.
    let mux_port = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_udp_mux = Some(SocketAddr::new(ip, mux_port));

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let ct = CancellationToken::new();
    let (handle_whip, _sdp_guard) = spawn_sdp_h264_publisher(ct.clone(), addr);

    let mut clients = Vec::new();
    for _ in 0..2 {
        clients.push(whep_subscribe_over_udp(addr, mux_port, None).await);
    }

    wait_for_mux_sessions_connected(addr, 2, &handle_whip, "UDP mux").await;

    ct.cancel();
    drop(clients);
}

/// Single-port ICE-TCP mux mode (`[webrtc] ice_tcp_mux`): two WHEP subscribers
/// share one fixed TCP listener while the publisher stays on per-connection
/// UDP binds — UDP and ICE-TCP sessions mix on one server.
#[cfg(feature = "metrics")]
#[tokio::test]
async fn test_liveion_ice_tcp_mux_single_port() {
    init_liveion_test_environment();
    METRICS_REGISTER.call_once(liveion::metrics_register);

    // Reserve a fixed TCP port, then hand it over (same rationale as the UDP
    // mux test: a pinned port, not an ephemeral one).
    let tcp_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_tcp_mux = Some(SocketAddr::new(ip, tcp_port));

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let ct = CancellationToken::new();
    let (handle_whip, _sdp_guard) = spawn_sdp_h264_publisher(ct.clone(), addr);

    let mut clients = Vec::new();
    for _ in 0..2 {
        clients.push(whep_subscribe_over_ice_tcp(addr, tcp_port).await);
    }

    wait_for_mux_sessions_connected(addr, 2, &handle_whip, "ICE-TCP mux").await;

    ct.cancel();
    drop(clients);
}

/// Combined single-port mode (`[webrtc] ice_udp_mux` + `ice_tcp_mux` on the same
/// port number): one UDP publisher, one UDP subscriber, and one ICE-TCP-only
/// subscriber all connect and move bytes over the same pinned port number.
#[cfg(feature = "metrics")]
#[tokio::test]
async fn test_liveion_ice_udp_and_tcp_mux_same_port() {
    init_liveion_test_environment();
    METRICS_REGISTER.call_once(liveion::metrics_register);

    let shared_port = (0..16)
        .find_map(|_| {
            let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
            let port = tcp.local_addr().ok()?.port();
            let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).ok()?;
            drop((tcp, udp));
            Some(port)
        })
        .expect("failed to reserve a port free on both TCP and UDP");

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let shared_addr = SocketAddr::new(ip, shared_port);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_udp_mux = Some(shared_addr);
    cfg.webrtc.ice_tcp_mux = Some(shared_addr);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let ct = CancellationToken::new();
    let (handle_whip, _sdp_guard) = spawn_sdp_h264_publisher(ct.clone(), addr);

    let udp_client = whep_subscribe_over_udp(addr, shared_port, Some(shared_port)).await;
    let tcp_client = whep_subscribe_over_ice_tcp(addr, shared_port).await;

    wait_for_mux_sessions_connected(addr, 2, &handle_whip, "combined UDP+TCP mux").await;

    ct.cancel();
    drop((udp_client, tcp_client));
}

#[tokio::test]
async fn test_liveion_simple() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
        .await
        .unwrap();

    assert_eq!(http::StatusCode::OK, res.status());

    let body = res.json::<Vec<api::response::Stream>>().await.unwrap();

    assert!(body.is_empty());
}

#[tokio::test]
async fn test_liveion_info() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::get(format!("http://{addr}{}", api::path::INFO))
        .await
        .unwrap();

    assert_eq!(http::StatusCode::OK, res.status());

    let body = res.json::<api::response::ServerInfo>().await.unwrap();

    assert!(!body.version.is_empty());
    // Non-tag builds are git-describe style and embed the hash
    // ("v0.10.1-3-gb789a64"); at a tag checkout the version is exactly the
    // tag and the hash only appears in the separate git_hash field.
    assert!(
        body.version.contains(&body.git_hash)
            || body.version == format!("v{}", env!("CARGO_PKG_VERSION"))
    );
    assert!(!body.git_hash.is_empty());
    assert!(!body.build_time.is_empty());
    assert!(body.features.iter().all(|f| !f.is_empty()));

    #[cfg(feature = "recorder")]
    assert!(body.features.contains(&"recorder".to_string()));
    #[cfg(not(feature = "recorder"))]
    assert!(!body.features.contains(&"recorder".to_string()));

    #[cfg(feature = "cascade")]
    assert!(body.features.contains(&"cascade".to_string()));
    #[cfg(not(feature = "cascade"))]
    assert!(!body.features.contains(&"cascade".to_string()));
}

/// Issue #523: `POST /api/record/{stream}` must accept a missing body —
/// `StartRecordRequest` is all-optional, so a plain empty POST is the
/// natural "record with defaults" call. Extraction contract: no
/// Content-Type falls back to the default body, a JSON Content-Type still
/// demands valid JSON, and any other Content-Type stays a 415. The stream
/// does not exist here, so a request that passed extraction deterministically
/// fails inside the handler with 500 — a 4xx means the extractor rejected it.
#[cfg(feature = "recorder")]
#[tokio::test]
async fn test_record_start_accepts_missing_body() {
    let cfg = liveion::config::Config::default();
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let client = reqwest::Client::new();
    let url = format!("http://{addr}{}", api::path::record("no-such-stream"));

    // No body, no Content-Type: must not die at the extractor with 415.
    let res = client.post(&url).send().await.unwrap();
    assert_eq!(http::StatusCode::INTERNAL_SERVER_ERROR, res.status());

    // An explicit empty JSON object takes the same path.
    let res = client
        .post(&url)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::INTERNAL_SERVER_ERROR, res.status());

    // A JSON Content-Type still requires a valid JSON body.
    let res = client
        .post(&url)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());

    // A non-JSON Content-Type is still rejected.
    let res = client
        .post(&url)
        .header(http::header::CONTENT_TYPE, "text/plain")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::UNSUPPORTED_MEDIA_TYPE, res.status());
}

#[tokio::test]
async fn test_liveman_nodes_carry_node_build_info() {
    // A liveion node behind a poll-mode liveman: the nodes API must carry
    // the node's own `GET /api/info` (version/git hash/build time) once
    // liveman's node-info pass has fetched it.
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let node_addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let mut cfg = liveman::config::Config::default();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    cfg.http.listen = liveman_addr;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![liveman::config::Node {
        alias: "node0".to_string(),
        url: format!("http://{node_addr}"),
        ..Default::default()
    }];
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));

    // The node-info pass runs at startup and is woken whenever a node comes
    // online without a fresh fetch; the nodes-API request itself drives the
    // first streams poll that marks the node online, so the info shows up
    // within a poll round.
    let nodes_url = format!("http://{liveman_addr}/api/nodes/");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let info = loop {
        let nodes = reqwest::get(&nodes_url)
            .await
            .unwrap()
            .json::<Vec<serde_json::Value>>()
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["alias"], "node0");
        if let Some(info) = nodes[0].get("info") {
            break info.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node build info did not show up in /api/nodes/"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };

    let info: api::response::ServerInfo = serde_json::from_value(info).unwrap();
    assert!(!info.version.is_empty());
    assert!(!info.git_hash.is_empty());
    assert!(!info.build_time.is_empty());
}

#[tokio::test]
async fn test_liveman_nodes_sse_delay() {
    // SSE-mode nodes have no streams poll to measure an RTT from; the SSE
    // connect handshake (and the periodic build-info fetch) must feed the
    // Delay column instead of leaving it at "-" forever.
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let node_addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let mut cfg = liveman::config::Config::default();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    cfg.http.listen = liveman_addr;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![liveman::config::Node {
        alias: "node0".to_string(),
        url: format!("http://{node_addr}"),
        mode: liveman::config::UpdateMode::Sse,
        ..Default::default()
    }];
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));

    // The SSE connect runs at liveman startup, so the RTT sample lands
    // within the first contact.
    let nodes_url = format!("http://{liveman_addr}/api/nodes/");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let nodes = reqwest::get(&nodes_url)
            .await
            .unwrap()
            .json::<Vec<serde_json::Value>>()
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        let duration = nodes[0]["duration"].as_str().unwrap_or_default();
        if duration
            .strip_suffix("ms")
            .and_then(|ms| ms.parse::<u64>().ok())
            .is_some()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "SSE node delay stayed at \"{duration}\" instead of an RTT sample"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn test_liveman_streams_sse() {
    // liveman's dashboard SSE endpoint (`GET /api/sse/streams`, the
    // counterpart of liveion's): it must push the merged cluster view as
    // SSE data events — an initial snapshot immediately, then an updated
    // snapshot when the node's stream set changes. The node is poll-mode,
    // so the update arrives through the SSE loop's idle cadence, which
    // drives liveman's throttled lazy poll.
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let node_addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let mut cfg = liveman::config::Config::default();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    cfg.http.listen = liveman_addr;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![liveman::config::Node {
        alias: "node0".to_string(),
        url: format!("http://{node_addr}"),
        ..Default::default()
    }];
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));

    let mut resp = reqwest::Client::new()
        .get(format!("http://{liveman_addr}{}", api::path::streams_sse()))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::OK, resp.status());

    // Accumulate body chunks and pop complete `data:` events ("\n\n"
    // terminated); keep-alive comment lines are ignored.
    async fn next_sse_data(resp: &mut reqwest::Response, buffer: &mut String) -> String {
        loop {
            if let Some((event, rest)) = buffer.split_once("\n\n") {
                let event = event.to_string();
                *buffer = rest.to_string();
                let data: String = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(|line| line.trim_start())
                    .collect();
                if !data.is_empty() {
                    return data;
                }
                continue;
            }
            let chunk = resp.chunk().await.unwrap().expect("SSE stream ended");
            buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    let mut buffer = String::new();

    // The initial snapshot is sent immediately: no streams yet.
    let initial: Vec<serde_json::Value> = serde_json::from_str(
        &tokio::time::timeout(
            std::time::Duration::from_secs(15),
            next_sse_data(&mut resp, &mut buffer),
        )
        .await
        .expect("liveman SSE did not send the initial snapshot"),
    )
    .expect("initial SSE snapshot");
    assert!(initial.is_empty());

    // A stream appears on the node: a later snapshot must carry it (the
    // idle-cadence poll makes this a couple of seconds at worst; allow
    // generous slack for CI).
    reqwest::Client::new()
        .post(format!("http://{node_addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    let found = tokio::time::timeout(std::time::Duration::from_secs(30), async move {
        loop {
            let streams: Vec<serde_json::Value> =
                serde_json::from_str(&next_sse_data(&mut resp, &mut buffer).await)
                    .expect("SSE snapshot");
            if streams.iter().any(|s| s["id"] == "-") {
                return streams;
            }
        }
    })
    .await
    .expect("liveman SSE did not push the new stream in time");

    let stream = found.iter().find(|s| s["id"] == "-").unwrap();
    assert_eq!(stream["statsScope"], "node");
}

#[tokio::test]
async fn test_liveion_ipv6() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V6(Ipv6Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
        .await
        .unwrap();

    assert_eq!(http::StatusCode::OK, res.status());

    let body = res.json::<Vec<api::response::Stream>>().await.unwrap();

    assert!(body.is_empty());
}

#[tokio::test]
async fn test_liveion_stream_create() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
        .await
        .unwrap();

    let body = res.json::<Vec<api::response::Stream>>().await.unwrap();

    assert_eq!(1, body.len());
}

#[cfg(feature = "source")]
#[tokio::test]
async fn test_liveion_source_bitrate_api() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let client = reqwest::Client::new();
    let bitrate_url = format!("http://{addr}/api/sources/webcam/bitrate");
    let tier_url = format!("http://{addr}/api/sources/webcam/tier");

    // The bitrate endpoint is read-only telemetry: writes are rejected
    // with 405 regardless of the stream.
    let res = client
        .post(&bitrate_url)
        .json(&serde_json::json!({ "bitrate": 1_000_000 }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::METHOD_NOT_ALLOWED, res.status());
    let res = client.delete(&bitrate_url).send().await.unwrap();
    assert_eq!(http::StatusCode::METHOD_NOT_ALLOWED, res.status());

    // No source registered for the stream: bitrate state query, tier
    // state query, and tier apply all report 404.
    let res = client.get(&bitrate_url).send().await.unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());

    let res = client.get(&tier_url).send().await.unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());

    let res = client
        .post(&tier_url)
        .json(&serde_json::json!({ "tier": "low" }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());
}

#[cfg(feature = "rsmpeg")]
#[tokio::test]
async fn test_livetwo_whipinto_synth_input() {
    init_liveion_test_environment();

    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    // Publish an in-process synthetic stream through the unified `whip::into`
    // entry point, the same path `whipinto --input synth://...` uses.
    // The empty ICE server list disables ICE servers so the test stays on
    // loopback.
    let ct = CancellationToken::new();
    let handle_whip = tokio::spawn(livetwo::whip::into(
        ct.clone(),
        "synth://vp8?width=320&height=240&fps=15&duration=30".to_string(),
        format!("http://{addr}{}", api::path::whip("-")),
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
    ));

    let mut result = None;
    let mut last_publish_state = None;
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
            .await
            .unwrap();

        assert_eq!(http::StatusCode::OK, res.status());

        let body = res.json::<Vec<api::response::Stream>>().await.unwrap();

        if let Some(r) = body.into_iter().find(|i| i.id == "-")
            && !r.publish.sessions.is_empty()
        {
            let s = r.publish.sessions[0].clone();
            last_publish_state = Some(s.state);
            if s.state == api::response::RTCPeerConnectionState::Connected {
                result = Some(s);
                break;
            }
        };

        if handle_whip.is_finished() {
            let result_whip = handle_whip.await.unwrap();
            panic!(
                "synth WHIP task exited before publish connected: result={result_whip:?}, last_state={last_publish_state:?}"
            );
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    assert!(
        result.is_some(),
        "Synth publish session did not reach Connected within {}ms: last_state={last_publish_state:?}",
        CONNECTION_WAIT_ATTEMPTS * 100,
    );

    ct.cancel();

    let result_whip = handle_whip.await.unwrap();
    assert!(result_whip.is_ok());
}

/// Parse one counter out of a Prometheus text exposition. `name` is the
/// full series key, including any label set (e.g.
/// `live777_rtp_bytes_total{direction="in"}`).
#[cfg(feature = "metrics")]
fn metric_value(body: &str, name: &str) -> Option<u64> {
    body.lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| match line.split_once(' ') {
            Some((key, value)) if key == name => value.parse().ok(),
            _ => None,
        })
}

/// Issue #252: stream statistics. A synthetic publisher plus a WHEP
/// subscriber must produce non-zero in/out counters, bitrates and
/// server-wide Prometheus totals after the stats tick samples the traffic.
#[cfg(all(feature = "rsmpeg", feature = "metrics"))]
#[tokio::test]
async fn test_liveion_stream_stats() {
    init_liveion_test_environment();
    METRICS_REGISTER.call_once(liveion::metrics_register);

    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    let ct = CancellationToken::new();
    let handle_whip = tokio::spawn(livetwo::whip::into(
        ct.clone(),
        "synth://vp8?width=320&height=240&fps=15&duration=30".to_string(),
        format!("http://{addr}{}", api::path::whip("-")),
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
    ));

    // WHEP subscriber; the RTP output goes nowhere in particular, only the
    // server-side session matters here. The empty ICE server list keeps the
    // test on loopback.
    let handle_whep = tokio::spawn(livetwo::whep::from(
        ct.clone(),
        format!("rtp://{ip}"),
        format!("http://{addr}{}", api::path::whep("-")),
        None,
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
    ));

    // Wait until publisher and subscriber are both connected and the stats
    // tick (2 s interval) has sampled real traffic in both directions.
    let mut snapshot = None;
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        let body = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
            .await
            .unwrap()
            .json::<Vec<api::response::Stream>>()
            .await
            .unwrap_or_default();

        if let Some(stream) = body.into_iter().find(|i| i.id == "-") {
            let publish_connected = stream
                .publish
                .sessions
                .first()
                .is_some_and(|s| s.state == api::response::RTCPeerConnectionState::Connected);
            let subscribe_connected = stream
                .subscribe
                .sessions
                .first()
                .is_some_and(|s| s.state == api::response::RTCPeerConnectionState::Connected);
            let stats_ready = stream.stats.publish.bytes > 0
                && stream.stats.publish.bitrate > 0
                && stream.stats.subscribe.bytes > 0
                && stream.stats.subscribe.bitrate > 0;
            if publish_connected && subscribe_connected && stats_ready {
                snapshot = Some(stream);
                break;
            }
        }

        if handle_whip.is_finished() || handle_whep.is_finished() {
            panic!(
                "WHIP/WHEP task exited before stats became ready: whip_ok={:?}, whep_ok={:?}",
                handle_whip.is_finished(),
                handle_whep.is_finished()
            );
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    ct.cancel();

    let stream = snapshot.unwrap_or_else(|| {
        panic!(
            "stream stats did not become ready within {}ms",
            CONNECTION_WAIT_ATTEMPTS * 100
        )
    });
    assert_eq!(stream.stats_scope, api::response::StatsScope::Node);

    // Per-session counters mirror the stream direction: inbound for the
    // publisher, outbound for the subscriber.
    let publish_session_stats = stream.publish.sessions[0].stats.clone();
    assert!(publish_session_stats.bytes > 0);
    assert!(publish_session_stats.packets > 0);
    assert!(publish_session_stats.bitrate > 0);

    let subscribe_session_stats = stream.subscribe.sessions[0].stats.clone();
    assert!(subscribe_session_stats.bytes > 0);
    assert!(subscribe_session_stats.packets > 0);
    assert!(subscribe_session_stats.bitrate > 0);

    // Server-wide totals via the Prometheus endpoint.
    let metrics = reqwest::get(format!("http://{addr}{}", api::path::METRICS))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        metric_value(&metrics, r#"live777_rtp_bytes_total{direction="in"}"#).unwrap_or(0) > 0,
        r#"live777_rtp_bytes_total{{direction="in"}} missing or zero in /metrics:
{metrics}"#
    );
    assert!(
        metric_value(&metrics, r#"live777_rtp_bytes_total{direction="out"}"#).unwrap_or(0) > 0,
        r#"live777_rtp_bytes_total{{direction="out"}} missing or zero in /metrics:
{metrics}"#
    );

    let result_whip = handle_whip.await.unwrap();
    assert!(result_whip.is_ok());
    let result_whep = handle_whep.await.unwrap();
    assert!(result_whep.is_ok());
}

/// Fetch the `"-"` stream snapshot from a test liveion server.
#[cfg(feature = "metrics")]
async fn fetch_stream(addr: &SocketAddr) -> Option<api::response::Stream> {
    reqwest::get(format!("http://{addr}{}", api::path::streams("")))
        .await
        .ok()?
        .json::<Vec<api::response::Stream>>()
        .await
        .ok()?
        .into_iter()
        .find(|i| i.id == "-")
}

/// Fetch the `/metrics` Prometheus exposition from a test liveion server.
#[cfg(feature = "metrics")]
async fn fetch_metrics(addr: &SocketAddr) -> String {
    reqwest::get(format!("http://{addr}{}", api::path::METRICS))
        .await
        .expect("GET /metrics")
        .text()
        .await
        .expect("metrics body")
}

/// Poll the stream snapshot until `pred` holds, returning that snapshot.
#[cfg(feature = "metrics")]
async fn poll_stream_until(
    addr: &SocketAddr,
    what: &str,
    mut pred: impl FnMut(&api::response::Stream) -> bool,
) -> api::response::Stream {
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        if let Some(stream) = fetch_stream(addr).await
            && pred(&stream)
        {
            return stream;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    panic!(
        "timed out waiting for {what} within {}ms",
        CONNECTION_WAIT_ATTEMPTS * 100
    );
}

/// Poll the stream snapshot until the `"-"` stream is gone.
#[cfg(feature = "metrics")]
async fn poll_stream_gone(addr: &SocketAddr, what: &str) {
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        if fetch_stream(addr).await.is_none() {
            return;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    panic!(
        "timed out waiting for {what} within {}ms",
        CONNECTION_WAIT_ATTEMPTS * 100
    );
}

/// A minimal in-process WHIP publisher whose teardown the test controls
/// precisely: [`RawPublisher::pause_pump`] stops the RTP flow while keeping
/// the peer (and thus the server-side session) alive, and
/// [`RawPublisher::stop`] closes the peer *without* DELETE-ing the WHIP
/// session (deleting the *publish* session takes the whole stream down by
/// design — see `RemovePeerOutcome::PublisherRemoved`).
/// `livetwo::whip::into` cannot be used here: its graceful shutdown always
/// DELETEs first, and aborting it only leaves the server-side peer to the
/// disconnected watchdog, whose teardown does not complete (the local
/// `close()` never surfaces a `Closed` state with this webrtc stack).
#[cfg(any(feature = "metrics", feature = "usage"))]
struct RawPublisher {
    peer: Arc<dyn PeerConnection>,
    pump: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(any(feature = "metrics", feature = "usage"))]
impl RawPublisher {
    /// Publish a single VP8 video track of synthetic RTP packets (the
    /// payload is never decoded, only forwarded and counted) to the `"-"`
    /// stream, returning once the peer is connected and media is flowing.
    async fn start(addr: &SocketAddr) -> Self {
        Self::start_authorized(addr, "").await
    }
    async fn start_authorized(addr: &SocketAddr, token: &str) -> Self {
        let gather_complete = Arc::new(Notify::new());
        let publish = livetwo::whip::core::create_publish_peer(
            gather_complete.clone(),
            livetwo::whip::core::PublishPeerOptions {
                ice_servers: Vec::new(),
                extra_video_codecs: Vec::new(),
                cable: None,
            },
        )
        .await
        .expect("create publish peer");
        let peer = publish.peer.clone();

        let ssrc = 0x5a5a_5a5a_u32;
        let track_id = "stats-churn-video".to_owned();
        let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            "stats-churn".to_owned(),
            track_id.clone(),
            track_id,
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                codec: RTCRtpCodec {
                    mime_type: "video/VP8".to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: Vec::new(),
                },
                ..Default::default()
            }],
        )));
        peer.add_track(track.clone()).await.expect("add track");

        let offer = peer.create_offer(None).await.expect("create offer");
        peer.set_local_description(offer)
            .await
            .expect("set local description");
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            gather_complete.notified(),
        )
        .await
        .expect("ICE gathering timed out");
        let local = peer
            .local_description()
            .await
            .expect("local description after gathering");

        let res = reqwest::Client::new()
            .post(format!("http://{addr}{}", api::path::whip("-")))
            .bearer_auth(token)
            .header("content-type", "application/sdp")
            .body(local.sdp)
            .send()
            .await
            .expect("WHIP POST");
        assert_eq!(http::StatusCode::CREATED, res.status());
        let answer = res.text().await.expect("WHIP answer body");
        peer.set_remote_description(
            RTCSessionDescription::answer(answer).expect("parse WHIP answer"),
        )
        .await
        .expect("set remote description");

        livetwo::whip::core::wait_for_peer_connected(
            peer.clone(),
            publish.state_rx.clone(),
            publish.diagnostics.clone(),
        )
        .await
        .expect("publish peer did not connect");

        // The answer may have remapped the dynamic payload type; write
        // packets with the negotiated one.
        let mut payload_type = None;
        for sender in peer.get_senders().await {
            if let Ok(params) = sender.get_parameters().await
                && let Some(codec) = params.rtp_parameters.codecs.first()
            {
                payload_type = Some(codec.payload_type);
            }
        }
        let payload_type = payload_type.expect("negotiated payload type");

        let pump = tokio::spawn(async move {
            let mut seq: u16 = 0;
            let mut timestamp: u32 = 0;
            let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(20));
            loop {
                interval.tick().await;
                let packet = rtc::rtp::packet::Packet {
                    header: rtc::rtp::header::Header {
                        version: 2,
                        marker: true,
                        payload_type,
                        sequence_number: seq,
                        timestamp,
                        ssrc,
                        ..Default::default()
                    },
                    payload: vec![0u8; 1000].into(),
                };
                if track.write_rtp(packet).await.is_err() {
                    // The peer is closing; the test drives teardown.
                    break;
                }
                seq = seq.wrapping_add(1);
                timestamp = timestamp.wrapping_add(3000);
            }
        });

        RawPublisher {
            peer,
            pump: Some(pump),
        }
    }

    /// Stop the media pump; the peer (and the server-side session) stays
    /// connected, so the stream simply goes silent.
    async fn pause_pump(&mut self) {
        if let Some(pump) = self.pump.take() {
            pump.abort();
            let _ = pump.await;
        }
    }

    /// Stop the media pump and close the peer (no session DELETE).
    async fn stop(mut self) {
        self.pause_pump().await;
        self.peer.close().await.expect("close publish peer");
    }
}

/// Issue #252 follow-up: stream totals stay monotonic across subscriber
/// churn and republishes — each departing flow's un-sampled tail is folded
/// into the totals instead of resetting them — and a direction whose media
/// stopped decays to a zero bitrate on the next stats tick.
#[cfg(feature = "metrics")]
#[tokio::test]
async fn test_liveion_stream_stats_churn() {
    init_liveion_test_environment();
    METRICS_REGISTER.call_once(liveion::metrics_register);

    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    // The WHEP subscribers run as livetwo tasks, each with its own
    // cancellation token; cancelling one gracefully DELETEs its server-side
    // session (see `graceful_shutdown` in livetwo), which removes only the
    // subscriber — unlike a publish-session DELETE it leaves the stream
    // alive.
    let spawn_whep = |ct: CancellationToken| {
        tokio::spawn(livetwo::whep::from(
            ct,
            format!("rtp://{ip}"),
            format!("http://{addr}{}", api::path::whep("-")),
            None,
            None,
            None,
            None,
            "control".to_string(),
            Vec::new(),
        ))
    };

    // ── Phase 1: publisher plus first subscriber flowing ──
    let mut publisher1 = RawPublisher::start(&addr).await;
    let ct_whep1 = CancellationToken::new();
    let handle_whep1 = spawn_whep(ct_whep1.clone());

    let stream = poll_stream_until(&addr, "publish + subscribe stats flowing", |s| {
        s.publish
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.subscribe
                .sessions
                .iter()
                .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.stats.publish.bytes > 0
            && s.stats.subscribe.bytes > 0
    })
    .await;
    let publish_bytes_1 = stream.stats.publish.bytes;
    let subscribe_bytes_1 = stream.stats.subscribe.bytes;

    // ── Phase 2: the subscriber leaves ──
    // The closed session keeps its cumulative counters (with the rate
    // zeroed), the stream total keeps the folded tail (no reset), and the
    // subscribe rate decays to zero on the next tick.
    ct_whep1.cancel();
    assert!(handle_whep1.await.unwrap().is_ok());

    let stream = poll_stream_until(&addr, "first subscriber closed", |s| {
        // Require the closed session to be listed: between its removal from
        // the active group and the push to the closed list the snapshot has
        // neither, and an `all(Closed)` on an empty list would pass early.
        s.subscribe
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Closed)
            && s.stats.subscribe.bitrate == 0
    })
    .await;
    assert!(
        stream.stats.subscribe.bytes >= subscribe_bytes_1,
        "subscribe total reset across churn: was {subscribe_bytes_1}, now {}",
        stream.stats.subscribe.bytes
    );
    let closed = stream
        .subscribe
        .sessions
        .iter()
        .find(|x| x.state == api::response::RTCPeerConnectionState::Closed)
        .expect("departed subscriber must linger as a closed session");
    assert!(closed.stats.bytes > 0);
    assert_eq!(0, closed.stats.bitrate);
    let subscribe_bytes_folded = stream.stats.subscribe.bytes;

    // ── Phase 3: a second subscriber arrives — the total keeps growing ──
    let ct_whep2 = CancellationToken::new();
    let handle_whep2 = spawn_whep(ct_whep2.clone());

    let stream = poll_stream_until(&addr, "second subscriber flowing", |s| {
        s.subscribe
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.stats.subscribe.bitrate > 0
    })
    .await;
    assert!(
        stream.stats.subscribe.bytes > subscribe_bytes_folded,
        "subscribe total did not grow after resubscribe: was {subscribe_bytes_folded}, now {}",
        stream.stats.subscribe.bytes
    );

    // ── Phase 4: the publisher goes silent — the rate decays to zero while
    // the session and the totals stay ──
    publisher1.pause_pump().await;

    let stream = poll_stream_until(&addr, "publish rate decayed to zero", |s| {
        s.publish
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.stats.publish.bitrate == 0
    })
    .await;
    assert!(
        stream.stats.publish.bytes >= publish_bytes_1,
        "publish total decreased while silent: was {publish_bytes_1}, now {}",
        stream.stats.publish.bytes
    );

    // ── Phase 5: deleting the publish session folds its tail and retires
    // the stream (by design) — the server-wide counter must not lose a
    // byte. (The per-stream republish-monotonicity path — a publish peer
    // vanishing and `remove_publish` folding its tracks — is not covered:
    // with the current webrtc stack a local `close()` never surfaces a
    // `Closed` state to the event handler, so the disconnected watchdog's
    // teardown never runs and the session zombifies instead.)
    let session_id = stream
        .publish
        .sessions
        .iter()
        .find(|x| x.state == api::response::RTCPeerConnectionState::Connected)
        .expect("silent publisher must still be connected")
        .id
        .clone();
    let metric_in_before = metric_value(
        &fetch_metrics(&addr).await,
        r#"live777_rtp_bytes_total{direction="in"}"#,
    )
    .unwrap_or(0);

    let res = reqwest::Client::new()
        .delete(format!(
            "http://{addr}{}",
            api::path::session("-", &session_id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    poll_stream_gone(&addr, "stream retired").await;
    publisher1.stop().await;

    let metric_in_folded = metric_value(
        &fetch_metrics(&addr).await,
        r#"live777_rtp_bytes_total{direction="in"}"#,
    )
    .unwrap_or(0);
    assert!(
        metric_in_folded >= metric_in_before,
        "server in-counter lost bytes across the publish-session delete: was {metric_in_before}, now {metric_in_folded}"
    );

    // ── Phase 6: republish on a fresh stream — the server-wide counter
    // keeps growing; the new stream's own totals start from zero ──
    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    let publisher2 = RawPublisher::start(&addr).await;

    let stream = poll_stream_until(&addr, "republish flowing", |s| {
        s.publish
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.stats.publish.bitrate > 0
    })
    .await;
    assert!(stream.stats.publish.bytes > 0);

    let metric_in_republished = metric_value(
        &fetch_metrics(&addr).await,
        r#"live777_rtp_bytes_total{direction="in"}"#,
    )
    .unwrap_or(0);
    assert!(
        metric_in_republished > metric_in_folded,
        "server in-counter did not grow after republish: was {metric_in_folded}, now {metric_in_republished}"
    );
    // The fresh stream restarts its own totals from zero, so its publish
    // total is strictly below the server-wide counter (which still carries
    // the retired stream's folded bytes).
    assert!(
        stream.stats.publish.bytes < metric_in_republished,
        "fresh stream publish total {} should be below the server in-counter {metric_in_republished}",
        stream.stats.publish.bytes
    );

    // The "out" counter absorbed the folded tails of both departed
    // subscribers (whep1 via its DELETE, whep2 via the stream teardown).
    assert!(
        metric_value(
            &fetch_metrics(&addr).await,
            r#"live777_rtp_bytes_total{direction="out"}"#
        )
        .unwrap_or(0)
            >= subscribe_bytes_folded,
        "server out-counter lost bytes across subscriber churn"
    );

    ct_whep2.cancel();
    publisher2.stop().await;
    // The stream died under whep2 (phase 5), so its task may exit with an
    // error instead of a clean shutdown — either is fine here.
    let _ = handle_whep2.await;
}

/// Runtime output targets (live777#473): `POST`/`GET`/`DELETE
/// `/api/targets/{stream}` manage a stream's targets at runtime. Runtime
/// targets do not persist across restarts; config-owned ones are listed but
/// not removable.
#[cfg(feature = "target-rtp")]
#[tokio::test]
async fn test_liveion_runtime_targets_api() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let client = reqwest::Client::new();
    let res = client
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    let targets_url = format!("http://{addr}{}", api::path::targets("-"));

    // Unknown stream: 404.
    let res = client
        .post(format!("http://{addr}{}", api::path::targets("ghost")))
        .json(&serde_json::json!({"url": "rtp://127.0.0.1:5004"}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());

    // Invalid target (port 0): 400.
    let res = client
        .post(&targets_url)
        .json(&serde_json::json!({"url": "rtp://127.0.0.1:0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());

    // A cables-only (DC) target passes TargetConfig::validate but is owned
    // by the stream's cable hub, not the target registry: the runtime API
    // rejects it with a clear 400.
    let res = client
        .post(&targets_url)
        .json(&serde_json::json!({
            "url": "",
            "cables": [{"label": "control", "url": "udp://127.0.0.1:15004"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());
    let body = res.text().await.unwrap();
    assert!(
        body.contains("config-only"),
        "the cables-only rejection must name the reason: {body}"
    );

    // Create: 200, echoing the redacted URL and the runtime origin.
    let res = client
        .post(&targets_url)
        .json(&serde_json::json!({"url": "rtp://127.0.0.1:5004", "payload_type": 96}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::OK, res.status());
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["stream"], "-");
    assert_eq!(body["url"], "rtp://127.0.0.1:5004");
    assert_eq!(body["origin"], "runtime");
    assert_eq!(body["payload_type"], 96);

    // Duplicate: 409.
    let res = client
        .post(&targets_url)
        .json(&serde_json::json!({"url": "rtp://127.0.0.1:5004"}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::CONFLICT, res.status());

    // Listed, per stream and globally.
    let res = reqwest::get(&targets_url).await.unwrap();
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["targets"].as_array().unwrap().len(), 1);
    let res = reqwest::get(format!("http://{addr}/api/targets"))
        .await
        .unwrap();
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["targets"].as_array().unwrap().len(), 1);

    // Delete: 200; deleting again: 404.
    let res = client
        .delete(format!("{targets_url}?url=rtp://127.0.0.1:5004"))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::OK, res.status());
    let res = client
        .delete(format!("{targets_url}?url=rtp://127.0.0.1:5004"))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());

    let res = reqwest::get(&targets_url).await.unwrap();
    let body: serde_json::Value = res.json().await.unwrap();
    assert!(body["targets"].as_array().unwrap().is_empty());
}

#[cfg(feature = "usage")]
#[tokio::test]
async fn session_usage_survives_close_and_is_operator_only() {
    init_liveion_test_environment();
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = liveion::config::Config::default();
    cfg.usage.database = Some(tmp.path().join("usage.db").display().to_string());
    cfg.usage.node_id = "usage-node".into();
    cfg.auth.tokens = vec!["usage-test-token".into()];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/api/usage");
    assert_eq!(
        client.get(&url).send().await.unwrap().status(),
        http::StatusCode::UNAUTHORIZED
    );
    let mut publisher = RawPublisher::start_authorized(&addr, "usage-test-token").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let first = loop {
        let page: serde_json::Value = client
            .get(&url)
            .bearer_auth("usage-test-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let records = page["records"].as_array().unwrap();
        if let Some(record) = records.first().filter(|r| {
            r["measurements"]["sfu.transport.ingress.bytes"]
                .as_u64()
                .unwrap_or(0)
                > 5000
        }) {
            break record.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no server transport accounting: {page}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    // No client-supplied attribution header exists anymore: applications
    // correlate records externally by session id instead.
    assert!(
        first["context"]["resourceId"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    assert!(!first["paths"].as_array().unwrap().is_empty());
    publisher.pause_pump().await;
    let res = client
        .delete(format!("http://{addr}/api/streams/-"))
        .bearer_auth("usage-test-token")
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    let page: serde_json::Value = client
        .get(&url)
        .bearer_auth("usage-test-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let final_record = &page["records"][0];
    assert!(final_record["endedAtMs"].is_number());
    assert_ne!(final_record["status"], "active");
    assert!(
        final_record["measurements"]["sfu.transport.ingress.bytes"]
            .as_u64()
            .unwrap()
            >= first["measurements"]["sfu.transport.ingress.bytes"]
                .as_u64()
                .unwrap()
    );
    assert!(
        !serde_json::to_string(final_record)
            .unwrap()
            .contains("127.0.0.1")
    );
    publisher.stop().await;
}

#[cfg(feature = "usage")]
#[tokio::test]
async fn liveman_collects_attributed_node_usage() {
    init_liveion_test_environment();
    let tmp = tempfile::tempdir().unwrap();
    let token = "usage-cluster-test-token";
    let mut node = liveion::config::Config::default();
    node.usage.database = Some(tmp.path().join("node.wal").display().to_string());
    node.usage.node_id = "usage-edge".into();
    node.auth.tokens = vec![token.into()];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(node, listener, shutdown_signal()));
    let mut cfg = liveman::config::Config::default();
    cfg.database.url = "sqlite::memory:".into();
    cfg.auth.tokens = vec![token.into()];
    cfg.nodes = vec![liveman::config::Node {
        alias: "edge".into(),
        url: format!("http://{node_addr}"),
        token: token.into(),
        ..Default::default()
    }];
    cfg.validate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));
    let publisher = RawPublisher::start_authorized(&addr, token).await;
    let client = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let report: serde_json::Value = client
            .get(format!("http://{addr}/api/usage"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(r) = report["records"].as_array().and_then(|rs| {
            rs.iter().find(|r| {
                r["measurements"]["sfu.transport.ingress.bytes"]
                    .as_u64()
                    .unwrap_or(0)
                    > 5000
            })
        }) {
            assert_eq!(r["nodeId"], "usage-edge");
            assert!(
                r["context"]["participantId"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "manager did not collect node usage: {report}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // Records and rollup commit in one transaction, so once the record is
    // visible the accumulated total must cover it without any extra wait.
    let totals: serde_json::Value = client
        .get(format!("http://{addr}/api/usage/totals"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let edge_ingress: u64 = totals["totals"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["nodeId"] == "usage-edge" && t["measureKey"] == "sfu.transport.ingress.bytes")
        .filter_map(|t| t["total"].as_u64())
        .sum();
    assert!(
        edge_ingress > 5000,
        "usage totals did not accumulate: {totals}"
    );
    publisher.stop().await;
}
#[cfg(feature = "usage")]
#[tokio::test]
async fn liveman_coturn_credentials_are_scoped_and_allocation_usage_is_imported() {
    let token = "turn-meter-test-token";
    let mut cfg = liveman::config::Config::default();
    cfg.database.url = "sqlite::memory:".into();
    cfg.auth.tokens = vec![token.into()];
    cfg.usage.turns = vec![liveman::usage::TurnProvider::Coturn {
        id: "relay".into(),
        urls: vec!["turn:relay.example.test:3478?transport=udp".into()],
        secret: "shared-turn-secret".into(),
    }];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    cfg.http.listen = addr;
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));
    let client = reqwest::Client::new();
    let credentials_url = format!("http://{addr}/api/usage/turn/credentials");
    let request = serde_json::json!({
        "context":{"resourceId":"meeting-turn","participantId":"speaker-1","purpose":"camera"},
        "providerId":"relay"
    });
    assert_eq!(
        client
            .post(&credentials_url)
            .json(&request)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::UNAUTHORIZED
    );
    let issued = client
        .post(&credentials_url)
        .bearer_auth(token)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(issued.status(), http::StatusCode::OK);
    let credentials: serde_json::Value = issued.json().await.unwrap();
    let scope = credentials["scopeId"].as_str().unwrap();
    assert_eq!(
        credentials["iceServers"][0]["urls"][0],
        "turn:relay.example.test:3478?transport=udp"
    );
    assert!(
        credentials["iceServers"][0]["username"]
            .as_str()
            .unwrap()
            .contains(scope)
    );

    let usage_url = format!("http://{addr}/api/usage");
    let initial: serde_json::Value = client
        .get(&usage_url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial["records"][0]["status"], "awaiting_usage");
    let started_at_ms = initial["records"][0]["startedAtMs"].as_i64().unwrap();
    let snapshot = serde_json::json!({
        "providerId":"relay", "scopeId":scope, "instanceId":"coturn-pod-1",
        "allocationId":"allocation-1", "revision":1, "startedAtMs":started_at_ms,
        "observedAtMs":started_at_ms + 10, "finished":true, "complete":true,
        "clientIngressBytes":100, "clientEgressBytes":200,
        "peerIngressBytes":300, "peerEgressBytes":400
    });
    let ingest_url = format!("http://{addr}/api/usage/turn/coturn");
    assert_eq!(
        client
            .post(&ingest_url)
            .bearer_auth(token)
            .json(&snapshot)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::NO_CONTENT
    );
    let records: serde_json::Value = client
        .get(&usage_url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let allocations = records["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["category"] == "turn" && r["provider"] == "relay" && r["sessionId"] == "allocation-1"
        })
        .unwrap();
    assert_eq!(allocations["status"], "completed");
    assert_eq!(allocations["context"]["resourceId"], "meeting-turn");
    assert_eq!(allocations["measurements"]["turn.peer.egress.bytes"], 400);
    assert_eq!(allocations["completeness"], "complete");
    let marker = records["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["id"]
                .as_str()
                .unwrap_or_default()
                .starts_with("turn-scope:")
        })
        .unwrap();
    assert_eq!(marker["status"], "observed");

    // Batch ingest: an array of cumulative snapshots is accepted too; the
    // replayed allocation-1 is ignored idempotently while allocation-2 lands.
    let mut second = snapshot.clone();
    second["allocationId"] = "allocation-2".into();
    second["peerEgressBytes"] = 500.into();
    assert_eq!(
        client
            .post(&ingest_url)
            .bearer_auth(token)
            .json(&serde_json::json!([snapshot.clone(), second]))
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::NO_CONTENT
    );
    let records: serde_json::Value = client
        .get(&usage_url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        records["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["sessionId"] == "allocation-2")
    );

    let mut invalid = snapshot.clone();
    invalid["allocationId"] = "bad/id".into();
    assert_eq!(
        client
            .post(&ingest_url)
            .bearer_auth(token)
            .json(&invalid)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::BAD_REQUEST
    );
    invalid = snapshot;
    invalid["scopeId"] = "unknown-scope".into();
    assert_eq!(
        client
            .post(&ingest_url)
            .bearer_auth(token)
            .json(&invalid)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::BAD_REQUEST
    );
}
