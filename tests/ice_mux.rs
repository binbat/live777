//! Integration tests for unified `[webrtc] ice_addrs` (`udp://` and `tcp://`
//! auto-mux on fixed ports, per-connection ephemeral binds on `:0`, and
//! TCP-only mode with `livetwo`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Once};
use std::time::Duration;

use rtc::ice::network_type::NetworkType;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use webrtc::media_stream::MediaStreamTrack;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceGatheringState, RTCSessionDescription, SettingEngineBuilder,
};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};

mod common;
use common::shutdown_signal;

const CONNECTION_WAIT_ATTEMPTS: usize = 300;
static TRACING_INIT: Once = Once::new();

fn init_tracing() {
    TRACING_INIT.call_once(|| {
        let filter = std::env::var("RUST_LOG")
            .unwrap_or_else(|_| "live777=info,liveion=info,livetwo=info".to_string());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_test_writer()
            .try_init();
    });
}

struct GatherCompleteHandler(Arc<Notify>);

#[async_trait::async_trait]
impl PeerConnectionEventHandler for GatherCompleteHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.0.notify_one();
        }
    }
}

fn candidate_lines(sdp: &str) -> Vec<Vec<&str>> {
    sdp.lines()
        .filter_map(|line| line.strip_prefix("a=candidate:"))
        .map(|cand| cand.split_whitespace().collect())
        .collect()
}

fn extract_passive_tcp_ports(answer: &str) -> Vec<u16> {
    candidate_lines(answer)
        .into_iter()
        .filter(|parts| {
            parts.get(2).is_some_and(|p| p.eq_ignore_ascii_case("tcp"))
                && parts.get(4) == Some(&"127.0.0.1")
                && parts.get(7) == Some(&"host")
                && parts.windows(2).any(|w| w == ["tcptype", "passive"])
        })
        .filter_map(|parts| parts.get(5)?.parse::<u16>().ok())
        .collect()
}

fn assert_answer_candidates(
    answer: &str,
    expected_udp_port: Option<u16>,
    expected_tcp_port: Option<u16>,
) {
    let candidates = candidate_lines(answer);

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
            udp_candidates
                .iter()
                .all(|parts| parts.get(5) == Some(&expected_port_str.as_str())
                    && parts.get(7) == Some(&"host")),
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

async fn whip_publish_over_udp(
    ct: CancellationToken,
    addr: SocketAddr,
    expected_udp_port: Option<u16>,
    expected_tcp_port: Option<u16>,
) -> Arc<dyn PeerConnection> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let gather_complete = Arc::new(Notify::new());
    let peer: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .with_handler(Arc::new(GatherCompleteHandler(gather_complete.clone())))
            .with_setting_engine(
                SettingEngineBuilder::new()
                    .with_network_types(vec![NetworkType::Udp4])
                    .build(),
            )
            .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
            .with_configuration(RTCConfigurationBuilder::new().build())
            .build()
            .await
            .unwrap(),
    );

    let ssrc = 0x5a5a_5a5a_u32;
    let track: Arc<dyn TrackLocal> = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "ice-mux-test".to_owned(),
        "video".to_owned(),
        "video".to_owned(),
        RtpCodecKind::Video,
        vec![
            RTCRtpEncodingParameters::default()
                .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(ssrc))
                .with_codec(
                    RTCRtpCodec::default()
                        .with_mime_type("video/H264".to_owned())
                        .with_clock_rate(90_000)
                        .with_channels(0)
                        .with_sdp_fmtp_line(String::new())
                        .with_rtcp_feedback(Vec::new()),
                ),
        ],
    )));
    peer.add_track(track.clone()).await.unwrap();

    let offer = peer.create_offer(None).await.unwrap();
    peer.set_local_description(offer).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), gather_complete.notified())
        .await
        .expect("publisher ICE gathering timed out");
    let offer_sdp = peer.local_description().await.unwrap().sdp;

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::whip("-")))
        .header(http::header::CONTENT_TYPE, "application/sdp")
        .body(offer_sdp)
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::CREATED, res.status());
    let answer = res.text().await.unwrap();
    assert_answer_candidates(&answer, expected_udp_port, expected_tcp_port);
    peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();

    let mut payload_type = None;
    for sender in peer.get_senders().await {
        if let Ok(params) = sender.get_parameters().await
            && let Some(codec) = params.rtp_parameters.codecs.first()
        {
            payload_type = Some(codec.payload_type);
        }
    }
    let payload_type = payload_type.expect("negotiated payload type");

    tokio::spawn(async move {
        let mut seq = 0u16;
        let mut timestamp = 0u32;
        loop {
            let packet = rtc::rtp::packet::Packet::new(
                rtc::rtp::header::Header::default()
                    .with_version(2)
                    .with_marker(true)
                    .with_payload_type(payload_type)
                    .with_sequence_number(seq)
                    .with_timestamp(timestamp)
                    .with_ssrc(ssrc),
                vec![0x65, 0x88, 0x84, 0x21, 0xa0].into(),
            );
            if track.write_rtp(packet).await.is_err() {
                return;
            }
            seq = seq.wrapping_add(1);
            timestamp = timestamp.wrapping_add(3000);
            tokio::select! {
                _ = ct.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    });

    peer
}

async fn whep_handshake_with_network(
    addr: SocketAddr,
    network_type: NetworkType,
) -> (Arc<dyn PeerConnection>, String) {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let gather_complete = Arc::new(Notify::new());
    let builder = PeerConnectionBuilder::new()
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
            builder.with_tcp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
        }
        _ => builder.with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()]),
    };
    let peer: Arc<dyn PeerConnection> = Arc::new(builder.build().await.unwrap());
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
    tokio::time::timeout(Duration::from_secs(5), gather_complete.notified())
        .await
        .expect("subscriber ICE gathering timed out");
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

async fn whep_subscribe_over_udp(
    addr: SocketAddr,
    expected_udp_port: u16,
    expected_tcp_port: Option<u16>,
) -> Arc<dyn PeerConnection> {
    let (peer, answer) = whep_handshake_with_network(addr, NetworkType::Udp4).await;
    assert_answer_candidates(&answer, Some(expected_udp_port), expected_tcp_port);
    peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();
    peer
}

async fn whep_subscribe_over_ice_tcp(
    addr: SocketAddr,
    expected_tcp_port: Option<u16>,
) -> (Arc<dyn PeerConnection>, Vec<u16>) {
    let (peer, answer) = whep_handshake_with_network(addr, NetworkType::Tcp4).await;
    assert_answer_candidates(&answer, None, expected_tcp_port);
    let passive_ports = extract_passive_tcp_ports(&answer);
    assert!(
        !passive_ports.is_empty(),
        "answer must advertise at least one passive TCP host candidate:\n{answer}"
    );
    peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();
    (peer, passive_ports)
}

async fn wait_for_mux_sessions_connected(
    addr: SocketAddr,
    expected_subscribers: usize,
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

        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(
        ok,
        "{label} sessions did not all connect within {}ms",
        CONNECTION_WAIT_ATTEMPTS * 100
    );
}

/// Fixed port in `[webrtc] ice_addrs` (`udp://`) auto-enables `UdpMuxDefault`:
/// one pinned UDP port serves the publisher and two subscribers.
#[tokio::test]
async fn test_liveion_ice_udp_mux_single_port() {
    init_tracing();

    let mux_port = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec![format!("udp://127.0.0.1:{mux_port}")];

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let ct = CancellationToken::new();
    let pub_peer = whip_publish_over_udp(ct.clone(), addr, Some(mux_port), None).await;

    let mut sub_peers = Vec::new();
    for _ in 0..2 {
        sub_peers.push(whep_subscribe_over_udp(addr, mux_port, None).await);
    }

    wait_for_mux_sessions_connected(addr, 2, "UDP mux").await;

    ct.cancel();
    drop((pub_peer, sub_peers));
}

/// Fixed port in `[webrtc] ice_addrs` (`tcp://`) auto-enables `TcpMuxDefault`:
/// two ICE-TCP-only subscribers share one fixed TCP listener while the
/// publisher uses per-connection UDP binds.
#[tokio::test]
async fn test_liveion_ice_tcp_mux_single_port() {
    init_tracing();

    let tcp_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec![
        "udp://127.0.0.1:0".to_string(),
        format!("tcp://127.0.0.1:{tcp_port}"),
    ];

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let ct = CancellationToken::new();
    let pub_peer = whip_publish_over_udp(ct.clone(), addr, None, Some(tcp_port)).await;

    let mut sub_peers = Vec::new();
    for _ in 0..2 {
        let (peer, _) = whep_subscribe_over_ice_tcp(addr, Some(tcp_port)).await;
        sub_peers.push(peer);
    }

    wait_for_mux_sessions_connected(addr, 2, "ICE-TCP mux").await;

    ct.cancel();
    drop((pub_peer, sub_peers));
}

/// Combined single-port mode: the same fixed port for `udp://` and `tcp://` in
/// `[webrtc] ice_addrs` serves a UDP publisher, a UDP subscriber, and an
/// ICE-TCP-only subscriber over one shared port number.
#[tokio::test]
async fn test_liveion_ice_udp_and_tcp_mux_same_port() {
    init_tracing();

    let mut shared_port = None;
    let mut last_error = None;
    for _ in 0..16 {
        let Ok(udp) = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) else {
            continue;
        };
        let port = udp.local_addr().unwrap().port();
        match std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(tcp) => {
                drop((udp, tcp));
                shared_port = Some(port);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    let shared_port = shared_port.unwrap_or_else(|| {
        panic!("failed to reserve a port free on both UDP and TCP: {last_error:?}")
    });

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec![
        format!("udp://127.0.0.1:{shared_port}"),
        format!("tcp://127.0.0.1:{shared_port}"),
    ];

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let ct = CancellationToken::new();
    let pub_peer =
        whip_publish_over_udp(ct.clone(), addr, Some(shared_port), Some(shared_port)).await;

    let udp_sub = whep_subscribe_over_udp(addr, shared_port, Some(shared_port)).await;
    let (tcp_sub, _) = whep_subscribe_over_ice_tcp(addr, Some(shared_port)).await;

    wait_for_mux_sessions_connected(addr, 2, "combined UDP+TCP mux").await;

    ct.cancel();
    drop((pub_peer, udp_sub, tcp_sub));
}

/// Ephemeral `:0` for `tcp://` in `[webrtc] ice_addrs` binds a distinct
/// per-connection TCP listener for each session instead of sharing a single mux port.
#[tokio::test]
async fn test_liveion_ice_tcp_ephemeral_per_connection() {
    init_tracing();

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec![
        "udp://127.0.0.1:0".to_string(),
        "tcp://127.0.0.1:0".to_string(),
    ];

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let ct = CancellationToken::new();
    let pub_peer = whip_publish_over_udp(ct.clone(), addr, None, None).await;

    let (sub1, ports1) = whep_subscribe_over_ice_tcp(addr, None).await;
    let (sub2, ports2) = whep_subscribe_over_ice_tcp(addr, None).await;
    assert_ne!(
        ports1[0], ports2[0],
        "ephemeral tcp://... must allocate distinct passive TCP ports per session"
    );
    assert_ne!(ports1[0], 0);
    assert_ne!(ports2[0], 0);

    wait_for_mux_sessions_connected(addr, 2, "ephemeral ICE-TCP").await;

    ct.cancel();
    drop((pub_peer, sub1, sub2));
}

/// TCP-only end-to-end flow: `liveion` configured with only `tcp://...` and
/// `livetwo` publish/subscribe peers configured with `IceClientAddrs::loopback_tcp()`
/// (`--ice-addr tcp://127.0.0.1:0` equivalent) deliver real RTP over ICE-TCP.
#[tokio::test]
async fn test_liveion_tcp_only_with_livetwo_tcp_client() {
    init_tracing();

    let tcp_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec![format!("tcp://127.0.0.1:{tcp_port}")];

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let gather_complete = Arc::new(Notify::new());
    let publish = livetwo::whip::core::create_publish_peer(
        gather_complete.clone(),
        livetwo::whip::core::PublishPeerOptions {
            ice_servers: Vec::new(),
            ice_addrs: api::webrtc::IceClientAddrs::loopback_tcp(),
            extra_video_codecs: Vec::new(),
            cable: None,
        },
    )
    .await
    .unwrap();
    let pub_peer = publish.peer;

    let ssrc = 0x5b5b_5b5b_u32;
    let track: Arc<dyn TrackLocal> = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "ice-tcp-only-test".to_owned(),
        "video".to_owned(),
        "video".to_owned(),
        RtpCodecKind::Video,
        vec![
            RTCRtpEncodingParameters::default()
                .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(ssrc))
                .with_codec(
                    RTCRtpCodec::default()
                        .with_mime_type("video/H264".to_owned())
                        .with_clock_rate(90_000)
                        .with_channels(0)
                        .with_sdp_fmtp_line(String::new())
                        .with_rtcp_feedback(Vec::new()),
                ),
        ],
    )));
    pub_peer.add_track(track.clone()).await.unwrap();

    let offer = pub_peer.create_offer(None).await.unwrap();
    pub_peer.set_local_description(offer).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), gather_complete.notified())
        .await
        .expect("publisher ICE gathering timed out");
    let offer_sdp = pub_peer.local_description().await.unwrap().sdp;
    assert!(
        candidate_lines(&offer_sdp)
            .iter()
            .all(|parts| !parts.get(2).is_some_and(|p| p.eq_ignore_ascii_case("udp"))),
        "TCP-only WHIP offer must not contain UDP candidates:\n{offer_sdp}"
    );

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::whip("-")))
        .header(http::header::CONTENT_TYPE, "application/sdp")
        .body(offer_sdp)
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::CREATED, res.status());
    let pub_answer = res.text().await.unwrap();
    assert!(
        candidate_lines(&pub_answer)
            .iter()
            .all(|parts| !parts.get(2).is_some_and(|p| p.eq_ignore_ascii_case("udp"))),
        "TCP-only WHIP answer must not contain UDP candidates:\n{pub_answer}"
    );
    assert_answer_candidates(&pub_answer, None, Some(tcp_port));
    pub_peer
        .set_remote_description(RTCSessionDescription::answer(pub_answer).unwrap())
        .await
        .unwrap();

    let mut payload_type = None;
    for sender in pub_peer.get_senders().await {
        if let Ok(params) = sender.get_parameters().await
            && let Some(codec) = params.rtp_parameters.codecs.first()
        {
            payload_type = Some(codec.payload_type);
        }
    }
    let payload_type = payload_type.expect("negotiated payload type");

    let ct = CancellationToken::new();
    let pump_ct = ct.clone();
    tokio::spawn(async move {
        let mut seq = 0u16;
        let mut timestamp = 0u32;
        loop {
            let packet = rtc::rtp::packet::Packet::new(
                rtc::rtp::header::Header::default()
                    .with_version(2)
                    .with_marker(true)
                    .with_payload_type(payload_type)
                    .with_sequence_number(seq)
                    .with_timestamp(timestamp)
                    .with_ssrc(ssrc),
                vec![0x65, 0x88, 0x84, 0x21, 0xa0].into(),
            );
            if track.write_rtp(packet).await.is_err() {
                return;
            }
            seq = seq.wrapping_add(1);
            timestamp = timestamp.wrapping_add(3000);
            tokio::select! {
                _ = pump_ct.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }
    });

    let recv_socket = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let recv_port = recv_socket.local_addr().unwrap().port();
    let handle_whep = tokio::spawn(livetwo::whep::from(
        ct.clone(),
        format!("rtp://127.0.0.1?video={recv_port}"),
        format!("http://{addr}{}", api::path::whep("-")),
        None,
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
        api::webrtc::IceClientAddrs::loopback_tcp(),
    ));

    wait_for_mux_sessions_connected(addr, 1, "TCP-only livetwo").await;

    let mut buf = vec![0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(10), recv_socket.recv_from(&mut buf))
        .await
        .expect("timed out waiting for forwarded RTP packet over TCP-only ICE")
        .unwrap();
    assert!(n > 0);

    ct.cancel();
    let whep_res = handle_whep.await.unwrap();
    assert!(whep_res.is_ok(), "livetwo whep failed: {whep_res:?}");
    let _ = pub_peer.close().await;
}

#[cfg(feature = "cascade")]
async fn start_muxed_cascade_pair() -> (
    SocketAddr,
    SocketAddr,
    CancellationToken,
    Arc<dyn PeerConnection>,
) {
    init_tracing();

    let socket_a = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port_a = socket_a.local_addr().unwrap().port();
    let socket_b = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port_b = socket_b.local_addr().unwrap().port();
    drop((socket_a, socket_b));

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg_a = liveion::config::Config::default();
    cfg_a.webrtc.ice_addrs = vec![format!("udp://127.0.0.1:{port_a}")];
    let listener_a = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg_a, listener_a, shutdown_signal()));

    let mut cfg_b = liveion::config::Config::default();
    cfg_b.webrtc.ice_addrs = vec![format!("udp://127.0.0.1:{port_b}")];
    let listener_b = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg_b, listener_b, shutdown_signal()));

    let ct = CancellationToken::new();
    let publisher = whip_publish_over_udp(ct.clone(), addr_a, Some(port_a), None).await;
    (addr_a, addr_b, ct, publisher)
}

#[cfg(feature = "cascade")]
async fn wait_for_cascade_media(addr: SocketAddr, expected: &[&str], label: &str) {
    let mut ok = false;
    let mut last = Vec::new();
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        let streams = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
            .await
            .unwrap()
            .json::<Vec<api::response::Stream>>()
            .await
            .unwrap_or_default();
        ok = expected.iter().all(|id| {
            streams.iter().any(|stream| {
                stream.id == *id
                    && stream.stats.publish.bytes > 0
                    && stream.publish.sessions.iter().any(|session| {
                        session.state == api::response::RTCPeerConnectionState::Connected
                    })
            })
        });
        last = streams;
        if ok {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(
        ok,
        "{label} did not deliver media on every cascade: {last:#?}"
    );
}

#[cfg(feature = "cascade")]
#[tokio::test]
async fn test_liveion_cascade_pulls_between_udp_mux_nodes() {
    let (addr_a, addr_b, ct, publisher) = start_muxed_cascade_pair().await;
    let client = reqwest::Client::new();
    for stream in ["cascade-pull-1", "cascade-pull-2"] {
        let response = client
            .post(format!("http://{addr_b}{}", api::path::cascade(stream)))
            .json(&serde_json::json!({
                "sourceUrl": format!("http://{addr_a}{}", api::path::whep("-")),
                "targetUrl": null,
                "token": null,
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(http::StatusCode::OK, status, "cascade pull setup: {body}");
    }

    wait_for_cascade_media(
        addr_b,
        &["cascade-pull-1", "cascade-pull-2"],
        "cascade pull",
    )
    .await;

    ct.cancel();
    let _ = publisher.close().await;
}

#[cfg(feature = "cascade")]
#[tokio::test]
async fn test_liveion_cascade_pushes_between_udp_mux_nodes() {
    let (addr_a, addr_b, ct, publisher) = start_muxed_cascade_pair().await;
    let client = reqwest::Client::new();
    for stream in ["cascade-push-1", "cascade-push-2"] {
        let response = client
            .post(format!("http://{addr_a}{}", api::path::cascade("-")))
            .json(&serde_json::json!({
                "sourceUrl": null,
                "targetUrl": format!("http://{addr_b}{}", api::path::whip(stream)),
                "token": null,
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(http::StatusCode::OK, status, "cascade push setup: {body}");
    }

    wait_for_cascade_media(
        addr_b,
        &["cascade-push-1", "cascade-push-2"],
        "cascade push",
    )
    .await;

    ct.cancel();
    let _ = publisher.close().await;
}

/// Fixed `udp://` and `tcp://` mux ports in `[webrtc] ice_addrs` combined with
/// `ice_external_ips` rewrite host candidates to the external IP while keeping
/// the shared mux ports on the real `liveion::serve` path.
#[tokio::test]
async fn test_liveion_nat_1to1_udp_and_tcp_mux() {
    init_tracing();

    let udp_mux_port = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let tcp_mux_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();

    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec![
        format!("udp://127.0.0.1:{udp_mux_port}"),
        format!("tcp://127.0.0.1:{tcp_mux_port}"),
    ];
    cfg.webrtc.ice_external_ips = vec!["203.0.113.10/127.0.0.1".to_string()];
    cfg.webrtc.ice_external_ip_type = api::webrtc::IceExternalIpType::Host;
    cfg.validate().unwrap();

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_cancel = CancellationToken::new();
    let shutdown = server_cancel.clone();
    let server = tokio::spawn(liveion::serve(cfg, listener, async move {
        shutdown.cancelled().await;
    }));

    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let gather_complete = Arc::new(Notify::new());
    let offer_peer: Arc<dyn PeerConnection> = Arc::new(
        PeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .with_handler(Arc::new(GatherCompleteHandler(gather_complete.clone())))
            .with_udp_addrs(vec!["127.0.0.1:0".parse::<SocketAddr>().unwrap()])
            .with_configuration(RTCConfigurationBuilder::new().build())
            .build()
            .await
            .unwrap(),
    );
    let track: Arc<dyn TrackLocal> = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "nat-1to1-mux".to_owned(),
        "video".to_owned(),
        "video".to_owned(),
        RtpCodecKind::Video,
        vec![
            RTCRtpEncodingParameters::default()
                .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(0x1234))
                .with_codec(
                    RTCRtpCodec::default()
                        .with_mime_type("video/H264".to_owned())
                        .with_clock_rate(90_000)
                        .with_channels(0)
                        .with_sdp_fmtp_line(String::new())
                        .with_rtcp_feedback(Vec::new()),
                ),
        ],
    )));
    offer_peer.add_track(track).await.unwrap();
    let offer = offer_peer.create_offer(None).await.unwrap();
    offer_peer.set_local_description(offer).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), gather_complete.notified())
        .await
        .expect("offer ICE gathering timed out");
    let offer_sdp = offer_peer.local_description().await.unwrap().sdp;

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::whip("-")))
        .header(http::header::CONTENT_TYPE, "application/sdp")
        .body(offer_sdp)
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::CREATED, res.status());
    let answer = res.text().await.unwrap();

    let candidates = candidate_lines(&answer);
    let expected_udp_port = udp_mux_port.to_string();
    let expected_tcp_port = tcp_mux_port.to_string();

    let udp_host: Vec<_> = candidates
        .iter()
        .filter(|parts| parts.get(2) == Some(&"udp") && parts.get(7) == Some(&"host"))
        .collect();
    assert!(
        !udp_host.is_empty()
            && udp_host
                .iter()
                .all(|parts| parts.get(4) == Some(&"203.0.113.10")
                    && parts.get(5) == Some(&expected_udp_port.as_str())),
        "every UDP host candidate must use external IP and shared mux port {udp_mux_port}:\n{answer}"
    );

    let tcp_host: Vec<_> = candidates
        .iter()
        .filter(|parts| {
            parts.get(2) == Some(&"tcp")
                && parts.get(7) == Some(&"host")
                && parts.windows(2).any(|w| w == ["tcptype", "passive"])
        })
        .collect();
    assert!(
        !tcp_host.is_empty()
            && tcp_host
                .iter()
                .all(|parts| parts.get(4) == Some(&"203.0.113.10")
                    && parts.get(5) == Some(&expected_tcp_port.as_str())),
        "every passive TCP host candidate must use external IP and shared mux port {tcp_mux_port}:\n{answer}"
    );

    assert!(
        candidates
            .iter()
            .all(|parts| parts.get(4) != Some(&"127.0.0.1")),
        "no unmapped 127.0.0.1 candidate should remain in answer:\n{answer}"
    );

    offer_peer.close().await.unwrap();
    server_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("liveion server shutdown timed out")
        .unwrap();
}

#[cfg(feature = "source-whep")]
#[derive(Clone)]
struct WhepOfferCapture(tokio::sync::mpsc::Sender<String>);

#[cfg(feature = "source-whep")]
async fn capture_whep_source_offer(
    axum::extract::State(state): axum::extract::State<WhepOfferCapture>,
    body: String,
) -> http::StatusCode {
    let _ = state.0.try_send(body);
    http::StatusCode::INTERNAL_SERVER_ERROR
}

#[cfg(feature = "source-whep")]
#[tokio::test]
async fn test_liveion_nat_1to1_whep_source_offer() {
    let (offer_tx, mut offer_rx) = tokio::sync::mpsc::channel(1);
    let upstream_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream_cancel = CancellationToken::new();
    let upstream_shutdown = upstream_cancel.clone();
    let upstream = tokio::spawn(async move {
        axum::serve(
            upstream_listener,
            axum::Router::new()
                .route(
                    &api::path::whep("-"),
                    axum::routing::post(capture_whep_source_offer),
                )
                .with_state(WhepOfferCapture(offer_tx)),
        )
        .with_graceful_shutdown(async move {
            upstream_shutdown.cancelled().await;
        })
        .await
        .unwrap();
    });

    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
    cfg.webrtc.ice_external_ips = vec!["203.0.113.10/127.0.0.1".to_string()];
    cfg.stream.streams.insert(
        "relay".to_string(),
        liveion::config::StreamEntry {
            sources: vec![liveion::config::SourceConfig {
                url: Some(format!("whep://{upstream_addr}{}", api::path::whep("-"))),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    cfg.validate().unwrap();

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let server_cancel = CancellationToken::new();
    let server_shutdown = server_cancel.clone();
    let server = tokio::spawn(liveion::serve(cfg, listener, async move {
        server_shutdown.cancelled().await;
    }));

    let offer = tokio::time::timeout(Duration::from_secs(10), offer_rx.recv())
        .await
        .expect("WHEP source did not POST an offer")
        .expect("WHEP offer capture closed");

    server_cancel.cancel();
    upstream_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("liveion server shutdown timed out")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), upstream)
        .await
        .expect("upstream shutdown timed out")
        .unwrap();

    let candidates = candidate_lines(&offer);
    assert!(
        candidates.iter().any(|parts| {
            parts.get(2) == Some(&"udp")
                && parts.get(4) == Some(&"203.0.113.10")
                && parts.get(7) == Some(&"host")
        }),
        "source-whep offer must contain the mapped host candidate:\n{offer}"
    );
    assert!(
        candidates
            .iter()
            .all(|parts| parts.get(4) != Some(&"127.0.0.1")),
        "source-whep offer must replace the local host candidate:\n{offer}"
    );
}
