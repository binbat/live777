//! Shared matrix runner: one copy of the liveion lifecycle, port allocation,
//! publish/subscribe wait loops and playback validation used by every
//! source × player matrix case.

use std::collections::HashSet;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::{LazyLock, Mutex, Once};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::player::{PlayResult, Player};
use crate::profile::MediaProfile;
use crate::source::{Source, SourceHandle};

use crate::common::shutdown_signal;

/// Cancels the wrapped token on drop, so a panicking test cannot leak the
/// server it spawned.
#[cfg(any(
    feature = "source-whep",
    feature = "target-whip",
    feature = "target-rtp"
))]
struct CancelOnDrop(CancellationToken);

#[cfg(any(
    feature = "source-whep",
    feature = "target-whip",
    feature = "target-rtp"
))]
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Whether this is a GitHub-hosted Windows runner: media-heavy matrix cases
/// skip there (they run everywhere else, including local Windows hosts).
pub fn windows_ci() -> bool {
    cfg!(windows) && std::env::var_os("GITHUB_ACTIONS").is_some()
}

/// Check that the GStreamer runtime and the given elements are available on
/// this host. Gst-based matrix cases skip themselves when this returns false,
/// so developers without GStreamer still run the rest of the suite.
pub fn require_gst(elements: &[&str]) -> bool {
    let gst_ok = std::process::Command::new("gst-launch-1.0")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !gst_ok {
        return false;
    }
    elements.iter().all(|el| {
        std::process::Command::new("gst-inspect-1.0")
            .arg(el)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

#[cfg(any(feature = "rtsp", feature = "target-rtp"))]
use crate::probe;

/// RTSP transport variant used by the round-trip matrix cases: both the
/// FFmpeg push and the ffprobe pull use it.
#[cfg(feature = "rtsp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspTransport {
    Udp,
    Tcp,
}

#[cfg(feature = "rtsp")]
impl RtspTransport {
    /// Arguments for the ffprobe pull.
    pub fn ffprobe_args(&self) -> &[&str] {
        match self {
            RtspTransport::Udp => &[],
            RtspTransport::Tcp => &["-rtsp_transport", "tcp"],
        }
    }

    /// Arguments for the FFmpeg RTSP push.
    pub fn ffmpeg_args(&self) -> &[&str] {
        self.ffprobe_args()
    }

    /// `?transport=` query suffix for livetwo's RTSP client URLs.
    pub fn query_param(&self) -> &'static str {
        match self {
            RtspTransport::Udp => "",
            RtspTransport::Tcp => "?transport=tcp",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            RtspTransport::Udp => "udp",
            RtspTransport::Tcp => "tcp",
        }
    }
}

/// Liveion RTSP server round-trip: push a source via RTSP ANNOUNCE/RECORD and
/// validate it by pulling from liveion's own RTSP pull side with ffprobe —
/// no WHIP/WHEP involved. Covers the former tests/rtsp.rs topology.
#[cfg(feature = "rtsp")]
pub async fn run_rtsp_roundtrip<S: Source>(source: S, transport: RtspTransport, bind_ip: IpAddr) {
    init_liveion_test_environment();

    let profile = source.profile();
    let rtsp_port = reserve_and_release_tcp_port(bind_ip);

    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg.rtsp.listen = SocketAddr::new(bind_ip, rtsp_port).to_string();

    let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let api_addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    // liveion's RTSP server binds inside a spawned task — wait until the
    // port is accepting connections before starting ffmpeg.
    let rtsp_addr = SocketAddr::new(bind_ip, rtsp_port);
    for i in 0..50 {
        match tokio::net::TcpStream::connect(rtsp_addr).await {
            Ok(_) => break,
            Err(_) if i == 49 => {
                panic!("RTSP server did not start on {rtsp_addr} after 5 s");
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }

    let rtsp_host = match bind_ip {
        IpAddr::V6(_) => format!("[{bind_ip}]"),
        _ => bind_ip.to_string(),
    };
    let rtsp_url = format!("rtsp://{rtsp_host}:{rtsp_port}/-");

    let source_handle = source
        .start_rtsp_with_transport(&rtsp_url, transport)
        .expect("Failed to start RTSP source");

    let start = tokio::time::Instant::now();

    wait_stream_publish_ready(&rtsp_addr, &api_addr, "-", None).await;

    // Wait a moment for media to flow through to the pull side.
    tokio::time::sleep(Duration::from_secs(1)).await;

    // ffprobe pulls from liveion's RTSP server pull side.
    let mut probe_args: Vec<&str> = transport.ffprobe_args().to_vec();
    probe_args.extend(["-i", rtsp_url.as_str()]);
    let probe_result = probe::run(&probe_args)
        .await
        .expect("ffprobe pull from liveion RTSP server failed");

    let duration_ms = start.elapsed().as_millis() as u64;
    let playback = probe::into_play_result(probe_result, &profile, true, duration_ms);

    tracing::info!(
        source = source.name(),
        transport = transport.as_str(),
        ?playback,
        "RTSP round-trip result"
    );

    assert_playback_ok("rtsp-roundtrip", &profile, &playback);

    source_handle.stop().await;
}

/// Liveion RTSP server round-trip validated by a GStreamer `rtspsrc` pull
/// instead of ffprobe. Same topology as [`run_rtsp_roundtrip`], gst as the
/// RTSP consumer.
#[cfg(feature = "rtsp")]
pub async fn run_rtsp_roundtrip_gst<S: Source>(
    source: S,
    transport: RtspTransport,
    bind_ip: IpAddr,
) {
    init_liveion_test_environment();

    let profile = source.profile();
    let rtsp_port = reserve_and_release_tcp_port(bind_ip);

    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg.rtsp.listen = SocketAddr::new(bind_ip, rtsp_port).to_string();

    let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let api_addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let rtsp_addr = SocketAddr::new(bind_ip, rtsp_port);
    for i in 0..50 {
        match tokio::net::TcpStream::connect(rtsp_addr).await {
            Ok(_) => break,
            Err(_) if i == 49 => {
                panic!("RTSP server did not start on {rtsp_addr} after 5 s");
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }

    let rtsp_host = match bind_ip {
        IpAddr::V6(_) => format!("[{bind_ip}]"),
        _ => bind_ip.to_string(),
    };
    let rtsp_url = format!("rtsp://{rtsp_host}:{rtsp_port}/-");

    let source_handle = source
        .start_rtsp_with_transport(&rtsp_url, transport)
        .expect("Failed to start RTSP source");

    let start = tokio::time::Instant::now();
    wait_stream_publish_ready(&rtsp_addr, &api_addr, "-", None).await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    // gst rtspsrc pulls from liveion's RTSP server pull side.
    let protocols = match transport {
        RtspTransport::Udp => "udp",
        RtspTransport::Tcp => "tcp",
    };
    let mut pipeline =
        format!("rtspsrc location={rtsp_url} protocols={protocols} latency=100 name=src");
    if let Some(video) = profile.video {
        pipeline.push_str(&format!(
            " src. ! rtpjitterbuffer ! {} ! {} ! videoconvert ! video/x-raw,width={},height={} ! fakesink num-buffers=60",
            video.codec.gst_depay(),
            video.codec.gst_dec(),
            video.width,
            video.height,
        ));
    }
    if let Some(audio) = profile.audio {
        pipeline.push_str(&format!(
            " src. ! rtpjitterbuffer ! {} ! {} ! audioconvert ! audio/x-raw,channels={} ! fakesink num-buffers=100",
            audio.gst_depay(),
            audio.gst_dec(),
            audio.channels(),
        ));
    }

    let mut child = tokio::process::Command::new("gst-launch-1.0")
        .arg("-q")
        .args(pipeline.split_whitespace())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn gst-launch-1.0");

    let gst_result = tokio::time::timeout(Duration::from_secs(30), child.wait()).await;

    let duration_ms = start.elapsed().as_millis() as u64;
    let playback = match gst_result {
        Ok(Ok(status)) if status.success() => PlayResult {
            success: true,
            connected: true,
            error: None,
            video_width: profile.video.map(|v| v.width).unwrap_or(0),
            video_height: profile.video.map(|v| v.height).unwrap_or(0),
            video_tracks: u32::from(profile.video.is_some()),
            audio_tracks: u32::from(profile.audio.is_some()),
            duration_ms,
            video_codec: profile.video.map(|v| v.codec.ffprobe_name().to_string()),
            audio_codec: profile.audio.map(|a| a.ffprobe_name().to_string()),
            audio_channels: profile.audio.map(|a| a.channels() as u32).unwrap_or(0),
        },
        other => PlayResult {
            success: false,
            connected: true,
            duration_ms,
            error: Some(format!("gst rtspsrc pull failed: {other:?}")),
            ..Default::default()
        },
    };

    tracing::info!(
        source = source.name(),
        transport = transport.as_str(),
        ?playback,
        "RTSP round-trip (gst) result"
    );

    assert_playback_ok("rtsp-roundtrip-gst", &profile, &playback);

    source_handle.stop().await;
}

///
/// ```text
/// ffmpeg --RTSP--> liveion(cycle-a)
///   --rtsp pull--> whipinto --WHIP--> liveion(cycle-b)
///     --WHEP--> whepfrom --RTSP--> liveion(cycle-c) <-- ffprobe
/// ```
///
/// The transport variant applies to both livetwo client hops and the final
/// ffprobe pull.
#[cfg(feature = "rtsp")]
pub async fn run_rtsp_cycle<S: Source>(source: S, transport: RtspTransport, bind_ip: IpAddr) {
    init_liveion_test_environment();

    let profile = source.profile();
    let rtsp_port = reserve_and_release_tcp_port(bind_ip);

    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg.rtsp.listen = SocketAddr::new(bind_ip, rtsp_port).to_string();

    let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let api_addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    // liveion's RTSP server binds inside a spawned task — wait until the
    // port is accepting connections before starting ffmpeg.
    let rtsp_addr = SocketAddr::new(bind_ip, rtsp_port);
    for i in 0..50 {
        match tokio::net::TcpStream::connect(rtsp_addr).await {
            Ok(_) => break,
            Err(_) if i == 49 => {
                panic!("RTSP server did not start on {rtsp_addr} after 5 s");
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }

    let rtsp_host = match bind_ip {
        IpAddr::V6(_) => format!("[{bind_ip}]"),
        _ => bind_ip.to_string(),
    };
    let rtsp_url_a = format!("rtsp://{rtsp_host}:{rtsp_port}/cycle-a");

    let start = tokio::time::Instant::now();

    // Stream A: ffmpeg → liveion RTSP push.
    let source_handle = source
        .start_rtsp_with_transport(&rtsp_url_a, transport)
        .expect("Failed to start RTSP source");
    wait_stream_publish_ready(&rtsp_addr, &api_addr, "cycle-a", None).await;

    let ct = CancellationToken::new();
    let transport_param = transport.query_param();

    // Stream A → B: livetwo RTSP client pull + WHIP publish.
    let mut handle_whip = tokio::spawn(livetwo::whip::into(
        ct.clone(),
        format!("{rtsp_url_a}{transport_param}"),
        format!("http://{api_addr}{}", api::path::whip("cycle-b")),
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
    ));
    wait_stream_publish_ready(&rtsp_addr, &api_addr, "cycle-b", Some(&mut handle_whip)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Stream B → C: livetwo WHEP subscribe + RTSP client push.
    let rtsp_url_c = format!("rtsp://{rtsp_host}:{rtsp_port}/cycle-c");
    let mut handle_whep = tokio::spawn(livetwo::whep::from(
        ct.clone(),
        format!("{rtsp_url_c}{transport_param}"),
        format!("http://{api_addr}{}", api::path::whep("cycle-b")),
        None,
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
    ));
    wait_stream_publish_ready(&rtsp_addr, &api_addr, "cycle-c", Some(&mut handle_whep)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Verify: ffprobe pulls stream C from liveion's RTSP pull side.
    let mut probe_args: Vec<&str> = transport.ffprobe_args().to_vec();
    probe_args.extend(["-i", rtsp_url_c.as_str()]);
    let probe_result = probe::run(&probe_args)
        .await
        .expect("ffprobe pull from cycle-c failed");

    let duration_ms = start.elapsed().as_millis() as u64;
    let playback = probe::into_play_result(probe_result, &profile, true, duration_ms);

    tracing::info!(
        source = source.name(),
        transport = transport.as_str(),
        ?playback,
        "RTSP cycle result"
    );

    assert_playback_ok("rtsp-cycle", &profile, &playback);

    ct.cancel();
    let result_whip = handle_whip.await.unwrap();
    let result_whep = handle_whep.await.unwrap();
    assert!(result_whip.is_ok(), "whip task failed: {result_whip:?}");
    assert!(result_whep.is_ok(), "whep task failed: {result_whep:?}");

    source_handle.stop().await;
}

/// whepfrom RTSP push interop against mediamtx (live777#212): a source is
/// published into liveion via WHIP, bridged back out with livetwo's
/// WHEP→RTSP client pushing into mediamtx, and validated by pulling from
/// mediamtx with ffprobe. Complements [`run_rtsp_cycle`], which pushes into
/// liveion's own RTSP server instead.
#[cfg(feature = "rtsp")]
pub async fn run_rtsp_push_mediamtx(
    profile: MediaProfile,
    transport: RtspTransport,
    bind_ip: IpAddr,
) {
    init_liveion_test_environment();

    let source = crate::source::ffmpeg::FfmpegSource::new(profile);
    let start = tokio::time::Instant::now();
    let (api_addr, _port, source_handle, whip_ct, whip_handle) =
        start_published_stream(&source, bind_ip).await;
    source.wait_for_ready().await;

    let server =
        crate::source::mediamtx::MediamtxServer::spawn().expect("Failed to spawn mediamtx");

    let ct = CancellationToken::new();
    let mut handle_whep = tokio::spawn(livetwo::whep::from(
        ct.clone(),
        server.rtsp_url("/mt", transport),
        format!("http://{api_addr}{}", api::path::whep("-")),
        None,
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
    ));

    server
        .wait_path_ready("mt", &ct, Some(&mut handle_whep))
        .await;

    // Give the publisher a moment so the pull sees media, not just SDP.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let pull_url = format!("rtsp://{}/mt", server.rtsp_addr);
    let mut probe_args: Vec<&str> = transport.ffprobe_args().to_vec();
    probe_args.extend(["-i", pull_url.as_str()]);
    let probe_result = probe::run(&probe_args)
        .await
        .expect("ffprobe pull from mediamtx failed");

    let duration_ms = start.elapsed().as_millis() as u64;
    let playback = probe::into_play_result(probe_result, &profile, true, duration_ms);

    tracing::info!(
        transport = transport.as_str(),
        ?playback,
        "RTSP push mediamtx result"
    );

    assert_playback_ok("rtsp-push-mediamtx", &profile, &playback);

    ct.cancel();
    let result_whep = handle_whep.await.unwrap();
    assert!(result_whep.is_ok(), "whep task failed: {result_whep:?}");

    source_handle.stop().await;
    whip_ct.cancel();
    let result_whip = whip_handle.await.unwrap();
    assert!(result_whip.is_ok());

    server.stop().await;
}

/// RTSP target interop against mediamtx: liveion A is provisioned with a
/// static `rtsp://` target that pushes its stream into mediamtx
/// (ANNOUNCE/RECORD straight from the config, no livetwo bridge — the
/// target-side counterpart of [`run_rtsp_push_mediamtx`]). ffprobe validates
/// by pulling from mediamtx; stopping the publisher must retract the
/// mediamtx path (TEARDOWN for UDP, connection close for TCP).
#[cfg(all(feature = "target-rtsp", feature = "rtsp"))]
pub async fn run_rtsp_target_mediamtx(
    profile: MediaProfile,
    transport: RtspTransport,
    bind_ip: IpAddr,
) {
    init_liveion_test_environment();

    // mediamtx (downstream RTSP server).
    let server =
        crate::source::mediamtx::MediamtxServer::spawn().expect("Failed to spawn mediamtx");

    // liveion A (upstream): provisioned stream with a static rtsp:// target
    // pointing at mediamtx.
    let stream_id = "relay";
    let mut cfg_a = liveion::config::Config::default();
    cfg_a.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg_a.http.cors = vec!["*".to_string()].into();
    cfg_a.stream.streams.insert(
        stream_id.to_string(),
        liveion::config::StreamEntry {
            targets: vec![liveion::config::TargetConfig {
                url: server.rtsp_url("/mt", transport),
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    // The TOML-facing config validator must accept every scheme the matrix
    // provisions, or the same config would be rejected at `live777` startup.
    cfg_a.validate().expect("RTSP target config must validate");

    let listener_a = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let api_addr_a = SocketAddr::new(bind_ip, listener_a.local_addr().unwrap().port());
    // A's target supervisor keeps re-establishing the push after this test
    // tears the publisher down; shut A down on exit, panic included.
    let cancel_a = CancellationToken::new();
    let _cancel_a_on_drop = CancelOnDrop(cancel_a.clone());
    tokio::spawn(liveion::serve(
        cfg_a,
        listener_a,
        cancel_a.cancelled_owned(),
    ));

    let poll_ct = CancellationToken::new();

    // The push is media-driven: A must not announce before media exists —
    // the session negotiates its codecs from the publisher, so an early
    // push would lock the wrong codec in. Give A's supervisor a moment to
    // (not) act, so a broken eager-push implementation loses the race
    // deterministically.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !server.path_ready("mt").await,
        "RTSP target pushed before media existed"
    );

    // Publish the source into A; the target's push forwards the media to
    // mediamtx.
    let source = crate::source::ffmpeg::FfmpegSource::new(profile);
    let start = tokio::time::Instant::now();
    let (source_handle, whip_ct, whip_handle) =
        start_sdp_whip_publish(&source, api_addr_a, stream_id).await;
    source.wait_for_ready().await;

    server.wait_path_ready("mt", &poll_ct, None).await;

    // Give the publisher a moment so the pull sees media, not just SDP.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let pull_url = format!("rtsp://{}/mt", server.rtsp_addr);
    let mut probe_args: Vec<&str> = transport.ffprobe_args().to_vec();
    probe_args.extend(["-i", pull_url.as_str()]);
    let probe_result = probe::run(&probe_args)
        .await
        .expect("ffprobe pull from mediamtx failed");

    let duration_ms = start.elapsed().as_millis() as u64;
    let playback = probe::into_play_result(probe_result, &profile, true, duration_ms);

    tracing::info!(
        transport = transport.as_str(),
        ?playback,
        "RTSP target mediamtx result"
    );

    assert_playback_ok("rtsp-target-mediamtx", &profile, &playback);

    // Media-driven teardown: once the publisher leaves A, the target must
    // tear the RTSP session down and mediamtx's path must un-ready with it.
    whip_ct.cancel();
    let result_whip = whip_handle.await.unwrap();
    assert!(result_whip.is_ok());
    server.wait_path_not_ready("mt", &poll_ct).await;

    source_handle.stop().await;
    server.stop().await;
}

/// RTSP target into live777's own RTSP server: liveion A is provisioned
/// with a static `rtsp://` target pushing to liveion B's `[rtsp]` listener,
/// and ffprobe validates by pulling from B. Exercises the target against
/// the same server the RTSP round-trip matrix covers, with no third-party
/// binary involved.
#[cfg(all(feature = "target-rtsp", feature = "rtsp"))]
pub async fn run_rtsp_target_live777(
    profile: MediaProfile,
    transport: RtspTransport,
    bind_ip: IpAddr,
) {
    init_liveion_test_environment();
    let stream_id = "relay";

    // liveion B (downstream): RTSP server enabled; the push creates the
    // stream, so nothing is provisioned.
    let mut cfg_b = liveion::config::Config::default();
    cfg_b.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg_b.http.cors = vec!["*".to_string()].into();
    let rtsp_port_b = reserve_and_release_tcp_port(bind_ip);
    cfg_b.rtsp.listen = SocketAddr::new(bind_ip, rtsp_port_b).to_string();
    let listener_b = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let api_addr_b = SocketAddr::new(bind_ip, listener_b.local_addr().unwrap().port());
    let cancel_b = CancellationToken::new();
    let _cancel_b_on_drop = CancelOnDrop(cancel_b.clone());
    tokio::spawn(liveion::serve(
        cfg_b,
        listener_b,
        cancel_b.cancelled_owned(),
    ));

    // B's RTSP server binds inside a spawned task — wait until the port is
    // accepting connections before pointing A's target at it (the target
    // retries with backoff, but a deterministic start keeps the logs clean).
    let rtsp_addr_b = SocketAddr::new(bind_ip, rtsp_port_b);
    for i in 0..50 {
        match tokio::net::TcpStream::connect(rtsp_addr_b).await {
            Ok(_) => break,
            Err(_) if i == 49 => panic!("RTSP server did not start on {rtsp_addr_b} after 5 s"),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }

    // liveion A (upstream): provisioned stream with a static rtsp:// target
    // pointing at B.
    let mut cfg_a = liveion::config::Config::default();
    cfg_a.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg_a.http.cors = vec!["*".to_string()].into();
    cfg_a.stream.streams.insert(
        stream_id.to_string(),
        liveion::config::StreamEntry {
            targets: vec![liveion::config::TargetConfig {
                url: format!(
                    "rtsp://{rtsp_addr_b}/{stream_id}{}",
                    transport.query_param()
                ),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    cfg_a.validate().expect("RTSP target config must validate");

    let listener_a = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let api_addr_a = SocketAddr::new(bind_ip, listener_a.local_addr().unwrap().port());
    let cancel_a = CancellationToken::new();
    let _cancel_a_on_drop = CancelOnDrop(cancel_a.clone());
    tokio::spawn(liveion::serve(
        cfg_a,
        listener_a,
        cancel_a.cancelled_owned(),
    ));

    // The push is media-driven: B must not gain the stream before media
    // exists on A (the ANNOUNCE creates it downstream).
    tokio::time::sleep(Duration::from_secs(1)).await;
    let body = reqwest::get(format!("http://{api_addr_b}{}", api::path::streams("")))
        .await
        .unwrap()
        .json::<Vec<api::response::Stream>>()
        .await
        .unwrap();
    assert!(
        body.iter().all(|i| i.id != stream_id),
        "RTSP target pushed before media existed: {:?}",
        body.iter().map(|i| &i.id).collect::<Vec<_>>()
    );

    // Publish the source into A; the target's push forwards the media to B.
    let source = crate::source::ffmpeg::FfmpegSource::new(profile);
    let start = tokio::time::Instant::now();
    let (source_handle, whip_ct, whip_handle) =
        start_sdp_whip_publish(&source, api_addr_a, stream_id).await;
    source.wait_for_ready().await;

    // The push appears on B as an RTSP publisher: wait for B to report the
    // stream live with codecs so the pull does not race the setup.
    wait_stream_publish_ready(&rtsp_addr_b, &api_addr_b, stream_id, None).await;

    // Give the publisher a moment so the pull sees media, not just SDP.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let pull_url = format!("rtsp://{rtsp_addr_b}/{stream_id}");
    let mut probe_args: Vec<&str> = transport.ffprobe_args().to_vec();
    probe_args.extend(["-i", pull_url.as_str()]);
    let probe_result = probe::run(&probe_args)
        .await
        .expect("ffprobe pull from live777 RTSP server failed");

    let duration_ms = start.elapsed().as_millis() as u64;
    let playback = probe::into_play_result(probe_result, &profile, true, duration_ms);

    tracing::info!(
        transport = transport.as_str(),
        ?playback,
        "RTSP target live777 result"
    );

    assert_playback_ok("rtsp-target-live777", &profile, &playback);

    // Media-driven teardown: once the publisher leaves A, the target must
    // tear the RTSP session down and B's publisher must disappear with it
    // (the RTSP server tears the stream down on disconnect).
    whip_ct.cancel();
    let result_whip = whip_handle.await.unwrap();
    assert!(result_whip.is_ok());
    wait_for_no_live_publish(&api_addr_b, stream_id).await;

    source_handle.stop().await;
}

/// RTP target end to end (live777#472): liveion is provisioned with a
/// static unicast `rtp://` target that writes a receiver SDP (`sdp_file`);
/// ffprobe then joins mid-GOP by reading that SDP — receiving the target's
/// RTP on the advertised ports — and the decoded media must match the
/// source profile. Exercises the target's repayloader (SPS/PPS inlined
/// ahead of every IDR, without which a mid-GOP join has no parameter sets)
/// and the audio-on-port-+2 split, with no third-party binary involved.
#[cfg(feature = "target-rtp")]
pub async fn run_rtp_target(profile: MediaProfile, bind_ip: IpAddr) {
    init_liveion_test_environment();
    let stream_id = "relay";

    // Video rides the URL port, audio port + 2, each track's RTCP the port
    // above its RTP: reserve the whole four-port block.
    let dest = SocketAddr::new(bind_ip, alloc_udp_ports(bind_ip, 4));

    let sdp_path = std::env::temp_dir().join(format!(
        "live777-matrix-rtp-target-{}-{}.sdp",
        std::process::id(),
        dest.port()
    ));
    let sdp_path_str = sdp_path.to_string_lossy().into_owned();

    // Provisioned stream with the static rtp:// target; the stream exists
    // (and the target supervisor runs) from startup.
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg.http.cors = vec!["*".to_string()].into();
    cfg.stream.streams.insert(
        stream_id.to_string(),
        liveion::config::StreamEntry {
            targets: vec![liveion::config::TargetConfig {
                url: format!("rtp://{dest}"),
                sdp_file: Some(sdp_path_str.clone()),
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    cfg.validate().expect("RTP target config must validate");

    let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let api_addr = SocketAddr::new(bind_ip, listener.local_addr().unwrap().port());
    let cancel = CancellationToken::new();
    let _cancel_on_drop = CancelOnDrop(cancel.clone());
    tokio::spawn(liveion::serve(cfg, listener, cancel.cancelled_owned()));

    // The send is media-driven: before a publisher exists nothing is sent,
    // so the receiver SDP must not be written yet.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !sdp_path.exists(),
        "rtp target wrote the receiver SDP before media existed"
    );

    // Publish the source; the target starts sending with it.
    let source = crate::source::ffmpeg::FfmpegSource::new(profile);
    let start = tokio::time::Instant::now();
    let (source_handle, whip_ct, whip_handle) =
        start_sdp_whip_publish(&source, api_addr, stream_id).await;
    source.wait_for_ready().await;

    // ffprobe binds the SDP's ports mid-stream: it must identify the media
    // from the next keyframe on, which is what the target's inline SPS/PPS
    // injection guarantees.
    let expected_tracks = profile.video.is_some() as usize + profile.audio.is_some() as usize;
    let probe_result = crate::player::livetwo::probe_output_sdp(&sdp_path_str, expected_tracks)
        .await
        .expect("ffprobe on the rtp target's receiver SDP failed");

    let duration_ms = start.elapsed().as_millis() as u64;
    let playback = probe::into_play_result(probe_result, &profile, true, duration_ms);

    tracing::info!(?playback, "RTP target result");

    assert_playback_ok("rtp-target", &profile, &playback);

    // Media-driven teardown: once the publisher leaves, the target's send
    // epoch is torn down and the destination ports go silent.
    whip_ct.cancel();
    let result_whip = whip_handle.await.unwrap();
    assert!(result_whip.is_ok());
    source_handle.stop().await;

    tokio::time::sleep(Duration::from_secs(1)).await;
    let rtp_listener = tokio::net::UdpSocket::bind(dest).await.unwrap();
    let mut buf = [0u8; 1500];
    let stray =
        tokio::time::timeout(Duration::from_secs(2), rtp_listener.recv_from(&mut buf)).await;
    assert!(
        stray.is_err(),
        "rtp target kept sending after the publisher left"
    );

    let _ = std::fs::remove_file(&sdp_path);
}

/// Wait until a stream's publish session is Connected and liveion has
/// learned its codecs.
#[cfg(feature = "rtsp")]
async fn wait_stream_publish_ready(
    rtsp_addr: &SocketAddr,
    api_addr: &SocketAddr,
    stream_id: &str,
    mut handle: Option<&mut tokio::task::JoinHandle<anyhow::Result<()>>>,
) {
    let mut last_state = None;
    let mut last_codecs = Vec::new();
    for attempt in 0..300 {
        if let Some(h) = handle.as_mut()
            && h.is_finished()
        {
            let result = h.await.unwrap();
            panic!(
                "task exited before publish connected on {stream_id}: result={result:?}, rtsp={rtsp_addr}, last_state={last_state:?}, last_codecs={last_codecs:?}"
            );
        }

        let res = reqwest::get(format!("http://{api_addr}{}", api::path::streams("")))
            .await
            .unwrap();
        assert_eq!(http::StatusCode::OK, res.status());

        let body = res.json::<Vec<api::response::Stream>>().await.unwrap();
        if let Some(r) = body.into_iter().find(|i| i.id == stream_id)
            && !r.publish.sessions.is_empty()
        {
            // A reconnecting publisher leaves stale sessions behind; any
            // Connected session is good enough.
            last_state = Some(r.publish.sessions[0].state);
            last_codecs = r.codecs.clone();
            if r.publish
                .sessions
                .iter()
                .any(|s| s.state == api::response::RTCPeerConnectionState::Connected)
                && !r.codecs.is_empty()
            {
                return;
            }
        }

        if attempt == 299 {
            panic!(
                "Stream '{stream_id}' did not reach Connected with codecs; last_state={last_state:?}, last_codecs={last_codecs:?}"
            );
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

static TRACING_INIT: Once = Once::new();

pub fn init_liveion_test_environment() {
    TRACING_INIT.call_once(|| {
        // These tests run both WebRTC peers locally. Pin ICE candidates to
        // loopback so CI runners cannot choose an unroutable host interface.
        unsafe {
            std::env::set_var("LIVE777_WEBRTC_ICE_UDP_ADDRS", "127.0.0.1:0");
        }

        let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| {
            "matrix=info,live777=info,liveion=info,livetwo=info,libwish=info".to_string()
        });
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_test_writer()
            .try_init();
    });
}

static ALLOCATED_UDP_PORTS: LazyLock<Mutex<HashSet<u16>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Allocate `count` consecutive UDP ports and reserve them in this test
/// process so concurrent cases cannot reuse them. Each RTP flow also uses the
/// next consecutive port for RTCP, so tracks are allocated in pairs.
pub fn alloc_udp_ports(ip: IpAddr, count: u16) -> u16 {
    let mut allocated = ALLOCATED_UDP_PORTS.lock().unwrap();

    for _ in 0..1000 {
        let socket = UdpSocket::bind(SocketAddr::new(ip, 0)).unwrap();
        let base_port = socket.local_addr().unwrap().port();
        drop(socket);
        if base_port > u16::MAX - count {
            continue;
        }

        let ports = base_port..base_port + count;
        if ports.clone().any(|port| allocated.contains(&port)) {
            continue;
        }
        if ports
            .clone()
            .all(|port| UdpSocket::bind(SocketAddr::new(ip, port)).is_ok())
        {
            allocated.extend(ports);
            return base_port;
        }
    }

    panic!("failed to allocate {count} available UDP ports for {ip}");
}

/// Reserve a TCP port on `ip` for the RTSP server, read the port number,
/// and immediately release it. The port must be released **before** starting
/// liveion so the RTSP server can bind to it. Unlike the WHIP UDP path,
/// RTSP needs no pre-allocated address in a data file.
#[cfg(feature = "rtsp")]
pub fn reserve_and_release_tcp_port(ip: IpAddr) -> u16 {
    let listener =
        std::net::TcpListener::bind(SocketAddr::new(ip, 0)).expect("Failed to reserve TCP port");
    listener.local_addr().unwrap().port()
}

/// Two-node WHEP source relay: the source publishes into liveion A via WHIP;
/// liveion B is provisioned with a `whep://` source that pulls A's stream as
/// a static input (static cascade-pull). The player validates playback of
/// the relayed stream from B.
#[cfg(feature = "source-whep")]
pub async fn run_whep_source_test<S, P>(source: S, player: P, bind_ip: IpAddr, whep_host: &str)
where
    S: Source,
    P: Player,
{
    let profile = source.profile();
    let (api_addr_a, _port_a, source_handle, whip_ct, whip_handle) =
        start_published_stream(&source, bind_ip).await;
    source.wait_for_ready().await;

    // liveion B: provisioned stream whose input is the WHEP pull from A.
    let stream_id = "relay";
    // Loopback relay: host candidates suffice; keep the test hermetic (no
    // STUN traffic from B's WHEP-source peer, whose ICE servers come from
    // this list now).
    let mut cfg = liveion::config::Config {
        ice_servers: vec![],
        ..Default::default()
    };
    cfg.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg.stream.streams.insert(
        stream_id.to_string(),
        liveion::config::StreamEntry {
            sources: vec![liveion::config::SourceConfig {
                url: Some(format!("whep://{api_addr_a}{}", api::path::whep("-"))),
                cables: vec![],
                multicast_interface: None,
                #[cfg(feature = "native-source")]
                capture: None,
                #[cfg(feature = "native-source")]
                encoder: None,
                #[cfg(feature = "native-source")]
                audio_capture: None,
                #[cfg(feature = "native-source")]
                audio_encoder: None,
                #[cfg(feature = "native-source")]
                output: Default::default(),
                #[cfg(feature = "native-source")]
                tiers: vec![],
            }],
            ..Default::default()
        },
    );

    // The TOML-facing config validator must accept every scheme the matrix
    // provisions, or the same config would be rejected at `live777` startup.
    cfg.validate().expect("WHEP source config must validate");

    let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let port_b = listener.local_addr().unwrap().port();
    let api_addr_b = SocketAddr::new(bind_ip, port_b);
    // B's WHEP source keeps reconnecting (WHEP setup + a fresh peer per
    // attempt) after the upstream publisher goes away at the end of this
    // test; leaving B running would keep that churn on the shared runtime
    // and starve later tests. Shut B down on exit, panic included.
    let cancel_b = CancellationToken::new();
    let _cancel_b_on_drop = CancelOnDrop(cancel_b.clone());
    tokio::spawn(liveion::serve(cfg, listener, cancel_b.cancelled_owned()));

    // Wait until the WHEP source connected and liveion B learned the codecs.
    wait_stream_codecs_ready(&api_addr_b, stream_id).await;

    let whep_url = format!("http://{whep_host}:{port_b}{}", api::path::whep(stream_id));
    let playback = player
        .play(&whep_url, &profile)
        .await
        .expect("WHEP player failed");

    tracing::info!(
        source = source.name(),
        player = player.name(),
        ?playback,
        "WHEP source relay playback result"
    );

    assert_playback_ok(player.name(), &profile, &playback);

    source_handle.stop().await;
    whip_ct.cancel();
    let result_whip = whip_handle.await.unwrap();
    assert!(result_whip.is_ok());
}

/// Wait until a (provisioned) stream's source bridge is up and liveion has
/// learned its codecs. Provisioned streams are always listed, so a missing
/// entry is not retried silently: only the codec condition polls.
#[cfg(feature = "source-whep")]
async fn wait_stream_codecs_ready(api_addr: &SocketAddr, stream_id: &str) {
    let mut last_codecs = Vec::new();
    for attempt in 0..300 {
        let res = reqwest::get(format!("http://{api_addr}{}", api::path::streams("")))
            .await
            .unwrap();
        assert_eq!(http::StatusCode::OK, res.status());

        let body = res.json::<Vec<api::response::Stream>>().await.unwrap();
        if let Some(r) = body.into_iter().find(|i| i.id == stream_id) {
            last_codecs = r.codecs.clone();
            if !r.codecs.is_empty() {
                return;
            }
        }

        if attempt == 299 {
            panic!("Stream '{stream_id}' did not become codec-ready; last_codecs={last_codecs:?}");
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Two-node WHIP target relay: liveion A is provisioned with a `whip://`
/// target that pushes its stream to liveion B (static cascade-push); the
/// source publishes into A via WHIP, and the player validates playback of
/// the relayed stream from B.
#[cfg(feature = "target-whip")]
pub async fn run_whip_target_test<S, P>(source: S, player: P, bind_ip: IpAddr, whep_host: &str)
where
    S: Source,
    P: Player,
{
    init_liveion_test_environment();
    let profile = source.profile();
    let stream_id = "relay";

    // liveion B (downstream): default config; the pushed stream is created
    // explicitly so it does not depend on auto-create strategy defaults.
    let mut cfg_b = liveion::config::Config::default();
    cfg_b.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg_b.http.cors = vec!["*".to_string()].into();
    let listener_b = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let port_b = listener_b.local_addr().unwrap().port();
    let api_addr_b = SocketAddr::new(bind_ip, port_b);
    tokio::spawn(liveion::serve(cfg_b, listener_b, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!(
            "http://{api_addr_b}{}",
            api::path::streams(stream_id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    // liveion A (upstream): provisioned stream with a static WHIP push
    // target pointing at B. Loopback relay: host candidates suffice; keep
    // the test hermetic (no STUN traffic from A's push peer, whose ICE
    // servers come from this list).
    let mut cfg_a = liveion::config::Config {
        ice_servers: vec![],
        ..Default::default()
    };
    cfg_a.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg_a.http.cors = vec!["*".to_string()].into();
    cfg_a.stream.streams.insert(
        stream_id.to_string(),
        liveion::config::StreamEntry {
            targets: vec![liveion::config::TargetConfig {
                url: format!("whip://{api_addr_b}{}", api::path::whip(stream_id)),
                ..Default::default()
            }],
            ..Default::default()
        },
    );

    // The TOML-facing config validator must accept every scheme the matrix
    // provisions, or the same config would be rejected at `live777` startup.
    cfg_a.validate().expect("WHIP target config must validate");

    let listener_a = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let api_addr_a = SocketAddr::new(bind_ip, listener_a.local_addr().unwrap().port());
    // A's target supervisor keeps re-establishing the push after this test
    // tears the publisher down; shut A down on exit, panic included.
    let cancel_a = CancellationToken::new();
    let _cancel_a_on_drop = CancelOnDrop(cancel_a.clone());
    tokio::spawn(liveion::serve(
        cfg_a,
        listener_a,
        cancel_a.cancelled_owned(),
    ));

    // The push is media-driven: A must not push before media exists — the
    // relay session negotiates its codecs from the publisher, so an early
    // push would lock the wrong codec in. Give A's supervisor a moment to
    // (not) act, so a broken eager-push implementation loses the race
    // deterministically.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let body = reqwest::get(format!("http://{api_addr_b}{}", api::path::streams("")))
        .await
        .unwrap()
        .json::<Vec<api::response::Stream>>()
        .await
        .unwrap();
    let relay = body
        .iter()
        .find(|i| i.id == stream_id)
        .expect("relay stream must exist on B");
    assert!(
        relay.publish.sessions.iter().all(|s| s.leave_at != 0),
        "WHIP target pushed before media existed: {:?}",
        relay.publish.sessions
    );

    // Publish the source into A; the target's push session forwards the
    // media to B.
    let (source_handle, whip_ct, whip_handle) =
        start_sdp_whip_publish(&source, api_addr_a, stream_id).await;
    source.wait_for_ready().await;

    // The push appears as a (cascade) subscriber on A and as the publisher
    // on B; wait for the B-side publisher to connect so the WHEP subscribe
    // does not race the relay setup.
    wait_for_publish_connected(&api_addr_b, stream_id, None).await;

    let whep_url = format!("http://{whep_host}:{port_b}{}", api::path::whep(stream_id));
    let playback = player
        .play(&whep_url, &profile)
        .await
        .expect("WHEP player failed");

    tracing::info!(
        source = source.name(),
        player = player.name(),
        ?playback,
        "WHIP target relay playback result"
    );

    assert_playback_ok(player.name(), &profile, &playback);

    // Media-driven teardown: once the publisher leaves A, the target must
    // tear the push down and B's publisher must disappear with it.
    whip_ct.cancel();
    let result_whip = whip_handle.await.unwrap();
    assert!(result_whip.is_ok());
    wait_for_no_live_publish(&api_addr_b, stream_id).await;

    source_handle.stop().await;
}

/// Wait until a stream has no live publish session left: the WHIP target's
/// push is torn down when the upstream media goes away, so the downstream
/// publisher must disappear within the poll budget.
#[cfg(any(
    feature = "target-whip",
    all(feature = "target-rtsp", feature = "rtsp")
))]
async fn wait_for_no_live_publish(api_addr: &SocketAddr, stream_id: &str) {
    for attempt in 0..300 {
        let res = reqwest::get(format!("http://{api_addr}{}", api::path::streams("")))
            .await
            .unwrap();
        assert_eq!(http::StatusCode::OK, res.status());

        let body = res.json::<Vec<api::response::Stream>>().await.unwrap();
        let gone = body
            .iter()
            .find(|i| i.id == stream_id)
            .is_none_or(|r| r.publish.sessions.iter().all(|s| s.leave_at != 0));
        if gone {
            return;
        }
        if attempt == 299 {
            panic!("Stream '{stream_id}' still has a live publish session after the media stopped");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Run one matrix case: publish `source` through liveion, then play it back
/// with `player` and validate the result against the source's media profile.
pub async fn run_whep_test_with_host<S, P>(source: S, player: P, bind_ip: IpAddr, whep_host: &str)
where
    S: Source,
    P: Player,
{
    let profile = source.profile();
    let (_api_addr, port, source_handle, whip_ct, whip_handle) =
        start_published_stream(&source, bind_ip).await;

    // Give the source a moment to produce keyframes before subscribing.
    source.wait_for_ready().await;

    // Run the WHEP player and verify playback.
    let whep_url = format!("http://{whep_host}:{port}{}", api::path::whep("-"));
    let playback = player
        .play(&whep_url, &profile)
        .await
        .expect("WHEP player failed");

    tracing::info!(
        source = source.name(),
        player = player.name(),
        ?playback,
        "WHEP playback result"
    );

    assert_playback_ok(player.name(), &profile, &playback);

    source_handle.stop().await;
    whip_ct.cancel();
    let result_whip = whip_handle.await.unwrap();
    assert!(result_whip.is_ok());
}

fn assert_playback_ok(player_name: &str, profile: &MediaProfile, playback: &PlayResult) {
    /// Players report codec names in different conventions: ffprobe uses
    /// lowercase (`h264`, `hevc`, `adpcm_g722`), the rsmpeg probe uses RTP
    /// names (`H264`, `H265`, `G722`). Compare aliases case-insensitively.
    fn codec_matches(reported: &str, expected: &str) -> bool {
        let reported = reported.to_lowercase();
        let expected = expected.to_lowercase();
        reported == expected
            || matches!(
                (reported.as_str(), expected.as_str()),
                ("h265", "hevc")
                    | ("hevc", "h265")
                    | ("g722", "adpcm_g722")
                    | ("adpcm_g722", "g722")
            )
    }

    assert!(
        playback.success,
        "{player_name} playback did not succeed: {:?}",
        playback.error
    );
    assert!(playback.connected, "{player_name} did not connect");
    assert!(
        playback.duration_ms > 0,
        "{player_name} reported zero duration"
    );

    match profile.video {
        Some(spec) => {
            assert!(
                playback.video_tracks >= 1,
                "{player_name} reported no video track for {profile}"
            );
            // All players report real dimensions (ffprobe, decoder or
            // browser-rendered frames).
            assert_eq!(
                playback.video_width, spec.width,
                "{player_name} video width mismatch for {profile}"
            );
            assert_eq!(
                playback.video_height, spec.height,
                "{player_name} video height mismatch for {profile}"
            );
            if let Some(codec) = &playback.video_codec {
                assert!(
                    codec_matches(codec, spec.codec.ffprobe_name()),
                    "{player_name} expected video codec {} for {profile}, got {:?}",
                    spec.codec.ffprobe_name(),
                    playback.video_codec
                );
            }
        }
        None => assert_eq!(
            playback.video_tracks, 0,
            "{player_name} reported an unexpected video track for {profile}"
        ),
    }

    match profile.audio {
        Some(audio) => {
            assert!(
                playback.audio_tracks >= 1,
                "{player_name} reported no audio track for {profile}"
            );
            if playback.audio_channels > 0 {
                assert_eq!(
                    playback.audio_channels,
                    audio.channels() as u32,
                    "{player_name} audio channel mismatch for {profile}"
                );
            }
            if let Some(codec) = &playback.audio_codec {
                assert!(
                    codec_matches(codec, audio.ffprobe_name()),
                    "{player_name} expected audio codec {} for {profile}, got {:?}",
                    audio.ffprobe_name(),
                    playback.audio_codec
                );
            }
        }
        None => assert_eq!(
            playback.audio_tracks, 0,
            "{player_name} reported an unexpected audio track for {profile}"
        ),
    }
}

/// Start liveion, create a stream, publish a source via WHIP (or RTSP), and
/// wait for the publish session to reach Connected.
///
/// Returns `(api_addr, http_port, source_handle, whip_cancellation_token, whip_join_handle)`.
pub async fn start_published_stream<S>(
    source: &S,
    bind_ip: IpAddr,
) -> (
    SocketAddr,
    u16,
    Box<dyn SourceHandle>,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
)
where
    S: Source,
{
    init_liveion_test_environment();

    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_udp_addrs = vec!["127.0.0.1:0".to_string()];
    cfg.http.cors = vec!["*".to_string()].into();

    // RTSP sources need the RTSP listen port configured before liveion starts.
    // Reserve-and-release: the port is freed before liveion binds so the
    // RTSP server can claim it. This is a TOCTOU race but acceptable here.
    #[cfg(feature = "rtsp")]
    let rtsp_port: Option<u16> = if source.is_rtsp() {
        let port = reserve_and_release_tcp_port(bind_ip);
        cfg.rtsp.listen = SocketAddr::new(bind_ip, port).to_string();
        Some(port)
    } else {
        None
    };

    let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let api_addr = SocketAddr::new(bind_ip, port);

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{api_addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    // --- RTSP path: ffmpeg pushes directly to liveion's RTSP server ---
    #[cfg(feature = "rtsp")]
    if let Some(rtsp_port) = rtsp_port {
        let rtsp_host = match bind_ip {
            IpAddr::V6(_) => format!("[{bind_ip}]"),
            _ => bind_ip.to_string(),
        };
        let rtsp_url = format!("rtsp://{rtsp_host}:{rtsp_port}/-");

        // liveion's RTSP server binds inside a spawned task — wait until the
        // port is accepting connections before starting ffmpeg.
        let rtsp_addr = SocketAddr::new(bind_ip, rtsp_port);
        for i in 0..50 {
            match tokio::net::TcpStream::connect(rtsp_addr).await {
                Ok(_) => break,
                Err(_) if i == 49 => {
                    panic!("RTSP server did not start on {rtsp_addr} after 5 s");
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }

        let source_handle = source
            .start_rtsp(&rtsp_url)
            .expect("Failed to start RTSP FFmpeg source");

        wait_for_publish_connected(&api_addr, "-", None).await;

        // No WHIP handle — return a no-op join handle so callers can
        // keep the same shape.
        let ct = CancellationToken::new();
        let handle_whip = tokio::spawn(async move { Ok(()) });

        return (api_addr, port, source_handle, ct, handle_whip);
    }

    let whip_url = format!("http://{api_addr}{}", api::path::whip("-"));

    if source.publishes_directly() {
        return start_direct_published_stream(source, api_addr, port, whip_url).await;
    }

    let (source_handle, ct, handle_whip) = start_sdp_whip_publish(source, api_addr, "-").await;
    (api_addr, port, source_handle, ct, handle_whip)
}

/// Publish `source` into `stream` on the liveion at `api_addr` via the
/// SDP-file → whipinto → WHIP flow (the RTP-source path): write an SDP
/// describing the RTP listeners, bridge it with livetwo, and start the
/// source once the WHIP/RTP listener is bound.
async fn start_sdp_whip_publish<S>(
    source: &S,
    api_addr: SocketAddr,
    stream: &str,
) -> (
    Box<dyn SourceHandle>,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
)
where
    S: Source,
{
    let whip_url = format!("http://{api_addr}{}", api::path::whip(stream));

    let profile = source.profile();
    let whip_ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let video_addr = profile
        .video
        .map(|_| SocketAddr::new(whip_ip, alloc_udp_ports(whip_ip, 2)));
    let audio_addr = profile
        .audio
        .map(|_| SocketAddr::new(whip_ip, alloc_udp_ports(whip_ip, 2)));

    // Write the SDP file that liveion will use to receive the source stream.
    let sdp = source.sdp_with_audio(video_addr, audio_addr);
    let _whip_sdp = tempfile::NamedTempFile::new().unwrap();
    let sdp_path = _whip_sdp.path().to_str().unwrap().to_string();
    {
        let mut file = std::fs::File::create(&sdp_path).unwrap();
        file.write_all(sdp.as_bytes()).unwrap();
    }

    let ct = CancellationToken::new();
    let whip_ct = ct.clone();
    let mut handle_whip = tokio::spawn(async move {
        // Keep the temp SDP file alive for the lifetime of the WHIP task so the
        // runner cannot read a deleted path.
        let _whip_sdp = _whip_sdp;
        livetwo::whip::into(
            whip_ct,
            sdp_path,
            whip_url,
            None,
            None,
            None,
            "control".to_string(),
            Vec::new(),
        )
        .await
    });

    wait_for_publish_connected(&api_addr, stream, Some(&mut handle_whip)).await;

    // Start the media source only after the WHIP/RTP listener is bound so that
    // sources which open a connected UDP socket don't hit ICMP errors before
    // the receiver is ready.
    let source_handle = source
        .start_with_audio(video_addr, audio_addr)
        .expect("Failed to start media source");

    (source_handle, ct, handle_whip)
}

async fn start_direct_published_stream<S>(
    source: &S,
    api_addr: SocketAddr,
    port: u16,
    whip_url: String,
) -> (
    SocketAddr,
    u16,
    Box<dyn SourceHandle>,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
)
where
    S: Source,
{
    let mut source_handle = source
        .start_direct(&whip_url)
        .expect("Failed to start direct WHIP source");

    // Sources that bridge through an internal publish task (livetwo WHIP)
    // expose it so a task that dies early fails fast with the real error
    // instead of timing out this poll.
    wait_for_publish_connected(&api_addr, "-", source_handle.publish_task_mut()).await;

    // The publisher is already running inside the source handle; return a
    // no-op WHIP handle so callers can keep the same shape.
    let ct = CancellationToken::new();
    let handle_whip = tokio::spawn(async move { Ok(()) });

    (api_addr, port, source_handle, ct, handle_whip)
}

async fn wait_for_publish_connected(
    api_addr: &SocketAddr,
    stream: &str,
    mut handle_whip: Option<&mut tokio::task::JoinHandle<anyhow::Result<()>>>,
) {
    let mut publish_connected = false;
    for _ in 0..300 {
        let res = reqwest::get(format!("http://{api_addr}{}", api::path::streams("")))
            .await
            .unwrap();
        assert_eq!(http::StatusCode::OK, res.status());

        let body = res.json::<Vec<api::response::Stream>>().await.unwrap();
        if let Some(r) = body.into_iter().find(|i| i.id == stream)
            && !r.publish.sessions.is_empty()
        {
            // A reconnecting publisher leaves stale sessions behind; index 0
            // may be a stale Disconnected one.
            if r.publish
                .sessions
                .iter()
                .any(|s| s.state == api::response::RTCPeerConnectionState::Connected)
            {
                publish_connected = true;
                break;
            }
        }

        if let Some(handle) = handle_whip.as_mut()
            && handle.is_finished()
        {
            let result_whip = handle.await.unwrap();
            panic!("WHIP task exited before publish connected: {result_whip:?}");
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(publish_connected, "Publish session did not reach Connected");
}

#[cfg(test)]
mod tests {
    use super::assert_playback_ok;
    use crate::player::PlayResult;
    use crate::profile::{AudioCodec, MediaProfile, VideoCodec};

    #[test]
    #[should_panic(expected = "expected video codec h264")]
    fn swapped_track_codecs_fail_validation() {
        let profile = MediaProfile::av(VideoCodec::H264, AudioCodec::Opus);
        let playback = PlayResult {
            success: true,
            connected: true,
            video_width: MediaProfile::DEFAULT_WIDTH,
            video_height: MediaProfile::DEFAULT_HEIGHT,
            video_tracks: 1,
            audio_tracks: 1,
            duration_ms: 1,
            video_codec: Some(AudioCodec::Opus.ffprobe_name().to_string()),
            audio_codec: Some(VideoCodec::H264.ffprobe_name().to_string()),
            audio_channels: AudioCodec::Opus.channels() as u32,
            ..Default::default()
        };

        assert_playback_ok("test", &profile, &playback);
    }
}
