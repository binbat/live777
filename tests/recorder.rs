//! Recorder API integration tests (`recorder` feature).

#![cfg(feature = "recorder")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use tokio::sync::Notify;
use webrtc::media_stream::MediaStreamTrack;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::peer_connection::{PeerConnection, RTCSessionDescription};

mod common;

/// Publish video and optional Opus audio with synthetic RTP, returning once
/// the peer is connected and media is flowing.
async fn publish_media(
    addr: &SocketAddr,
    codec_mime: &str,
    with_audio: bool,
) -> Arc<dyn PeerConnection> {
    publish_media_with_audio_gate(addr, codec_mime, with_audio, None).await
}

async fn publish_media_with_audio_gate(
    addr: &SocketAddr,
    codec_mime: &str,
    with_audio: bool,
    audio_enabled: Option<Arc<AtomicBool>>,
) -> Arc<dyn PeerConnection> {
    let audio_codec = with_audio.then_some(("audio/opus", 48_000, 2));
    publish_media_with_options(addr, codec_mime, audio_codec, audio_enabled).await
}

async fn publish_media_with_options(
    addr: &SocketAddr,
    codec_mime: &str,
    audio_codec: Option<(&str, u32, u16)>,
    audio_enabled: Option<Arc<AtomicBool>>,
) -> Arc<dyn PeerConnection> {
    let gather_complete = Arc::new(Notify::new());
    let publish = livetwo::whip::core::create_publish_peer(
        gather_complete.clone(),
        livetwo::whip::core::PublishPeerOptions {
            ice_servers: Vec::new(),
            ice_addrs: common::loopback_ice_addrs(),
            extra_video_codecs: Vec::new(),
            cable: None,
        },
    )
    .await
    .expect("create publish peer");
    let peer = publish.peer.clone();

    let video_ssrc = 0x5a5a_5a5a_u32;
    let video_track: Arc<dyn TrackLocal> =
        Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            "recorder-test".to_owned(),
            "recorder-test-video".to_owned(),
            "recorder-test-video".to_owned(),
            RtpCodecKind::Video,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(
                        RTCRtpCodingParameters::default().with_ssrc(video_ssrc),
                    )
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type(codec_mime.to_owned())
                            .with_clock_rate(90_000)
                            .with_channels(0)
                            .with_sdp_fmtp_line(String::new())
                            .with_rtcp_feedback(Vec::new()),
                    ),
            ],
        )));
    peer.add_track(video_track.clone())
        .await
        .expect("add video track");
    let audio_ssrc = 0x5b5b_5b5b_u32;
    let audio_step = audio_codec.map(|(_, clock_rate, _)| (clock_rate / 50).max(1));
    let audio_track = audio_codec.map(|(audio_mime, clock_rate, channels)| {
        Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            "recorder-test".to_owned(),
            "recorder-test-audio".to_owned(),
            "recorder-test-audio".to_owned(),
            RtpCodecKind::Audio,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(
                        RTCRtpCodingParameters::default().with_ssrc(audio_ssrc),
                    )
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type(audio_mime.to_owned())
                            .with_clock_rate(clock_rate)
                            .with_channels(channels)
                            .with_sdp_fmtp_line(String::new())
                            .with_rtcp_feedback(Vec::new()),
                    ),
            ],
        )))
    });
    if let Some(track) = &audio_track {
        peer.add_track(track.clone())
            .await
            .expect("add audio track");
    }

    let offer = peer.create_offer(None).await.expect("create offer");
    peer.set_local_description(offer)
        .await
        .expect("set local description");
    tokio::time::timeout(Duration::from_secs(5), gather_complete.notified())
        .await
        .expect("ICE gathering timed out");
    let local = peer
        .local_description()
        .await
        .expect("local description after gathering");

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::whip("-")))
        .header("content-type", "application/sdp")
        .body(local.sdp)
        .send()
        .await
        .expect("WHIP POST");
    assert_eq!(http::StatusCode::CREATED, res.status());
    let answer = res.text().await.expect("WHIP answer body");
    peer.set_remote_description(RTCSessionDescription::answer(answer).expect("parse WHIP answer"))
        .await
        .expect("set remote description");

    livetwo::whip::core::wait_for_peer_connected(
        peer.clone(),
        publish.state_rx.clone(),
        publish.diagnostics.clone(),
    )
    .await
    .expect("publish peer did not connect");

    // The answer may have remapped the dynamic payload types.
    let mut video_payload_type = None;
    let mut audio_payload_type = None;
    for sender in peer.get_senders().await {
        let kind = sender.track().await.kind().await;
        if let Ok(params) = sender.get_parameters().await
            && let Some(codec) = params.rtp_parameters.codecs.first()
        {
            match kind {
                RtpCodecKind::Video => video_payload_type = Some(codec.payload_type),
                RtpCodecKind::Audio => audio_payload_type = Some(codec.payload_type),
                _ => {}
            }
        }
    }
    let video_payload_type = video_payload_type.expect("negotiated video payload type");
    let audio_payload_type = audio_codec
        .is_some()
        .then(|| audio_payload_type.expect("negotiated audio payload type when audio is enabled"));

    let is_h264 = codec_mime.eq_ignore_ascii_case("video/H264");

    // Pump synthetic RTP so the server-side tracks fire on_track.
    tokio::spawn(async move {
        let mut video_seq: u16 = 0;
        let mut video_timestamp: u32 = 0;
        let mut audio_seq: u16 = 0;
        let mut audio_timestamp: u32 = 0;
        let mut interval = tokio::time::interval(Duration::from_millis(20));
        loop {
            interval.tick().await;
            if is_h264 {
                let nalus: &[(&[u8], bool)] = &[
                    (&[0x67, 0x42, 0xE0, 0x1E, 0x8D, 0x68, 0x50], false),
                    (&[0x68, 0xCE, 0x06, 0xE2], false),
                    (&[0x65, 0x88, 0x84, 0x00], true),
                ];
                let mut write_failed = false;
                for &(nalu, marker) in nalus {
                    let packet = rtc::rtp::packet::Packet::new(
                        rtc::rtp::header::Header::default()
                            .with_version(2)
                            .with_marker(marker)
                            .with_payload_type(video_payload_type)
                            .with_sequence_number(video_seq)
                            .with_timestamp(video_timestamp)
                            .with_ssrc(video_ssrc),
                        nalu.to_vec().into(),
                    );
                    if video_track.write_rtp(packet).await.is_err() {
                        write_failed = true;
                        break;
                    }
                    video_seq = video_seq.wrapping_add(1);
                }
                if write_failed {
                    break;
                }
            } else {
                let packet = rtc::rtp::packet::Packet::new(
                    rtc::rtp::header::Header::default()
                        .with_version(2)
                        .with_marker(true)
                        .with_payload_type(video_payload_type)
                        .with_sequence_number(video_seq)
                        .with_timestamp(video_timestamp)
                        .with_ssrc(video_ssrc),
                    vec![0u8; 1000].into(),
                );
                if video_track.write_rtp(packet).await.is_err() {
                    break;
                }
                video_seq = video_seq.wrapping_add(1);
            }
            video_timestamp = video_timestamp.wrapping_add(3000);
            if let (Some(track), Some(payload_type)) = (&audio_track, audio_payload_type)
                && audio_enabled
                    .as_ref()
                    .is_none_or(|flag| flag.load(Ordering::Acquire))
            {
                let packet = rtc::rtp::packet::Packet::new(
                    rtc::rtp::header::Header::default()
                        .with_version(2)
                        .with_marker(true)
                        .with_payload_type(payload_type)
                        .with_sequence_number(audio_seq)
                        .with_timestamp(audio_timestamp)
                        .with_ssrc(audio_ssrc),
                    vec![0xf8, 0xff, 0xfe].into(),
                );
                if track.write_rtp(packet).await.is_err() {
                    break;
                }
                audio_seq = audio_seq.wrapping_add(1);
                audio_timestamp = audio_timestamp.wrapping_add(audio_step.unwrap_or(960));
            }
        }
    });

    peer
}

async fn publish_video(addr: &SocketAddr, codec_mime: &str) -> Arc<dyn PeerConnection> {
    publish_media(addr, codec_mime, false).await
}

/// Start liveion with the recorder writing into a temporary directory.
async fn start_recorder_liveion() -> (SocketAddr, tempfile::TempDir) {
    start_recorder_liveion_with(|_| {}).await
}

/// Start liveion with the recorder writing into a temporary directory and custom config.
async fn start_recorder_liveion_with<F>(configure: F) -> (SocketAddr, tempfile::TempDir)
where
    F: FnOnce(&mut liveion::config::Config),
{
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_str().expect("utf8 tempdir").to_string();
    let index = dir
        .path()
        .join("index.json")
        .to_str()
        .expect("utf8 tempdir")
        .to_string();
    let addr = common::start_liveion_with(None, |cfg| {
        cfg.recorder.storage = storage::StorageConfig::Fs { root };
        cfg.recorder.index_path = Some(index);
        configure(cfg);
    })
    .await;
    (addr, dir)
}

async fn wait_for_path(path: &std::path::Path, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !path.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn test_record_start_requires_an_enabled_track() {
    let (addr, _dir) = start_recorder_liveion().await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}{}", api::path::record("-"));
    let response = client
        .post(&url)
        .json(&serde_json::json!({ "audio": false, "video": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::BAD_REQUEST, response.status());
    assert!(response.text().await.unwrap().contains("audio or video"));
}

#[tokio::test]
async fn test_record_start_rejects_missing_requested_track() {
    let (addr, _dir) = start_recorder_liveion().await;
    let peer = publish_video(&addr, "video/H264").await;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let url = format!("http://{addr}{}", api::path::record("-"));
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .expect("record POST should fail fast");
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());
    let body = res.text().await.unwrap();
    assert!(
        body.contains("audio track"),
        "error should explain missing audio track: {body}"
    );

    // Must not leave the stream marked as recording or block status queries.
    let status: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .expect("record status GET")
        .json()
        .await
        .unwrap();
    assert_eq!(status["recording"], false);

    peer.close().await.expect("close publish peer");
}

#[tokio::test]
async fn test_record_start_conflict_on_mismatched_tracks() {
    let (addr, _dir) = start_recorder_liveion().await;
    let peer = publish_media(&addr, "video/H264", true).await;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let url = format!("http://{addr}{}", api::path::record("-"));

    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .expect("record POST audio-only");
    assert_eq!(http::StatusCode::OK, res.status());
    let first: api::recorder::StartRecordResponse = res.json().await.unwrap();
    assert!(first.audio);
    assert!(!first.video);

    // Same track selection is idempotent.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .expect("record POST same tracks");
    assert_eq!(http::StatusCode::OK, res.status());
    let second: api::recorder::StartRecordResponse = res.json().await.unwrap();
    assert_eq!(first.record_id, second.record_id);

    // Default (audio+video) conflicts with active audio-only recording.
    let res = client
        .post(&url)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("record POST default tracks");
    assert_eq!(http::StatusCode::CONFLICT, res.status());

    // Video-only also conflicts with active audio-only recording.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": false, "video": true }))
        .send()
        .await
        .expect("record POST video-only");
    assert_eq!(http::StatusCode::CONFLICT, res.status());

    let res = client.delete(&url).send().await.expect("record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());

    peer.close().await.expect("close publish peer");
}

#[tokio::test]
async fn test_record_captures_late_arriving_audio_track() {
    let (addr, dir) = start_recorder_liveion().await;
    let audio_enabled = Arc::new(AtomicBool::new(false));
    let peer =
        publish_media_with_audio_gate(&addr, "video/H264", true, Some(audio_enabled.clone())).await;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let url = format!("http://{addr}{}", api::path::record("-"));

    // Start with empty body (default audio+video). Only video RTP is flowing so far.
    let res = client.post(&url).send().await.expect("record POST");
    assert_eq!(http::StatusCode::OK, res.status());
    let recording: api::recorder::StartRecordResponse = res.json().await.unwrap();
    assert!(recording.audio);
    assert!(recording.video);

    // Now let Opus audio packets flow so audio on_track fires after recording started.
    audio_enabled.store(true, Ordering::Release);

    let record_dir = dir.path().join(&recording.record_dir);
    let audio_init = record_dir.join("a_init.m4s");
    wait_for_path(&audio_init, Duration::from_secs(5)).await;

    let res = client.delete(&url).send().await.expect("record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());

    let manifest = std::fs::read_to_string(record_dir.join("manifest.mpd")).unwrap();
    assert!(audio_init.exists());
    assert!(manifest.contains("contentType=\"audio\""));

    peer.close().await.expect("close publish peer");
}

/// Issue #524: a stream whose video codec the recorder cannot write must fail
/// fast with 400 instead of being accepted and silently recorded audio-only.
#[tokio::test]
async fn test_record_start_rejects_unsupported_video_codec() {
    let (addr, _dir) = start_recorder_liveion().await;
    let peer = publish_video(&addr, "video/VP8").await;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let res = client
        .post(format!("http://{addr}{}", api::path::record("-")))
        .json(&serde_json::json!({ "audio": true, "video": true }))
        .send()
        .await
        .expect("record POST");
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());
    let body = res.text().await.unwrap();
    assert!(body.contains("VP8"), "error should name the codec: {body}");

    peer.close().await.expect("close publish peer");
}

#[tokio::test]
async fn test_record_start_rejects_unsupported_audio_codec() {
    let (addr, dir) = start_recorder_liveion().await;
    let peer =
        publish_media_with_options(&addr, "video/H264", Some(("audio/G722", 8_000, 0)), None).await;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let url = format!("http://{addr}{}", api::path::record("-"));

    // Audio-only fails fast and guarantees the G722 on_track has fired before checking audio+video.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .expect("record POST audio-only G722");
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());
    let body = res.text().await.unwrap();
    assert!(body.contains("G722"), "error should name the codec: {body}");

    // Audio+video also rejects the unsupported audio codec.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": true, "video": true }))
        .send()
        .await
        .expect("record POST audio+video G722");
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());
    let body = res.text().await.unwrap();
    assert!(body.contains("G722"), "error should name the codec: {body}");

    // Disabling audio skips G722 and records video only.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": false, "video": true }))
        .send()
        .await
        .expect("record POST video-only skipping G722");
    assert_eq!(http::StatusCode::OK, res.status());
    let recording: api::recorder::StartRecordResponse = res.json().await.unwrap();
    assert!(!recording.audio);
    assert!(recording.video);

    let record_dir = dir.path().join(&recording.record_dir);
    wait_for_path(&record_dir.join("v_init.m4s"), Duration::from_secs(5)).await;
    let res = client.delete(&url).send().await.expect("record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());

    let manifest = std::fs::read_to_string(record_dir.join("manifest.mpd")).unwrap();
    assert!(manifest.contains("contentType=\"video\""));
    assert!(!manifest.contains("contentType=\"audio\""));
    assert!(!record_dir.join("a_init.m4s").exists());

    peer.close().await.expect("close publish peer");
}

/// The same start must keep accepting a supported codec.
#[tokio::test]
async fn test_record_start_accepts_supported_video_codec() {
    let (addr, _dir) = start_recorder_liveion().await;
    let peer = publish_video(&addr, "video/H264").await;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    let url = format!("http://{addr}{}", api::path::record("-"));
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": false, "video": true }))
        .send()
        .await
        .expect("record POST");
    assert_eq!(http::StatusCode::OK, res.status());
    let recording: api::recorder::StartRecordResponse = res.json().await.unwrap();
    assert!(!recording.audio);
    assert!(recording.video);

    let res = client.delete(&url).send().await.expect("record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());

    peer.close().await.expect("close publish peer");
}

#[tokio::test]
async fn test_record_audio_only_skips_video_and_writes_audio_dash() {
    let (addr, dir) = start_recorder_liveion().await;
    let peer = publish_media(&addr, "video/VP8", true).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();

    let url = format!("http://{addr}{}", api::path::record("-"));
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .expect("record POST");
    assert_eq!(http::StatusCode::OK, res.status());
    let recording: api::recorder::StartRecordResponse = res.json().await.unwrap();
    assert!(recording.audio);
    assert!(!recording.video);

    let status: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .expect("record status GET while recording")
        .json()
        .await
        .unwrap();
    assert_eq!(status["recording"], true);
    assert_eq!(status["audio"], true);
    assert_eq!(status["video"], false);

    let record_dir = dir.path().join(&recording.record_dir);
    wait_for_path(&record_dir.join("a_init.m4s"), Duration::from_secs(5)).await;
    let res = client.delete(&url).send().await.expect("record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());

    let status: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .expect("record status GET after stop")
        .json()
        .await
        .unwrap();
    assert_eq!(status["recording"], false);
    assert!(status.get("audio").is_none());
    assert!(status.get("video").is_none());

    let manifest = std::fs::read_to_string(record_dir.join("manifest.mpd")).unwrap();
    assert!(manifest.contains("contentType=\"audio\""));
    assert!(!manifest.contains("contentType=\"video\""));
    assert!(record_dir.join("a_init.m4s").exists());
    assert!(record_dir.join("a_seg_0001.m4s").exists());
    assert!(!record_dir.join("v_init.m4s").exists());

    for name in ["a_init.m4s", "a_seg_0001.m4s"] {
        let obj_url = format!(
            "http://{addr}/api/record/object/{}/{name}",
            recording.record_dir
        );
        let res = client
            .get(&obj_url)
            .send()
            .await
            .expect("GET audio segment object");
        assert_eq!(http::StatusCode::OK, res.status());
        assert_eq!(
            res.headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("audio/mp4"),
            "unexpected content-type for {name}"
        );
    }

    peer.close().await.expect("close publish peer");
}

#[tokio::test]
async fn test_record_video_only_skips_audio_and_writes_video_dash() {
    let (addr, dir) = start_recorder_liveion().await;
    let peer = publish_media(&addr, "video/H264", true).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();

    let url = format!("http://{addr}{}", api::path::record("-"));
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": false, "video": true }))
        .send()
        .await
        .expect("record POST video-only");
    assert_eq!(http::StatusCode::OK, res.status());
    let recording: api::recorder::StartRecordResponse = res.json().await.unwrap();
    assert!(!recording.audio);
    assert!(recording.video);

    let status: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .expect("record status GET while recording")
        .json()
        .await
        .unwrap();
    assert_eq!(status["recording"], true);
    assert_eq!(status["audio"], false);
    assert_eq!(status["video"], true);

    let record_dir = dir.path().join(&recording.record_dir);
    wait_for_path(&record_dir.join("v_init.m4s"), Duration::from_secs(5)).await;
    let res = client.delete(&url).send().await.expect("record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());

    let manifest = std::fs::read_to_string(record_dir.join("manifest.mpd")).unwrap();
    assert!(manifest.contains("contentType=\"video\""));
    assert!(!manifest.contains("contentType=\"audio\""));
    assert!(record_dir.join("v_init.m4s").exists());
    assert!(record_dir.join("v_seg_0001.m4s").exists());
    assert!(!record_dir.join("a_init.m4s").exists());
    assert!(!record_dir.join("a_seg_0001.m4s").exists());

    peer.close().await.expect("close publish peer");
}

#[tokio::test]
async fn test_record_rotation_preserves_track_selection() {
    let (addr, dir) = start_recorder_liveion_with(|cfg| {
        cfg.recorder.max_recording_seconds = 1;
    })
    .await;
    let peer = publish_media(&addr, "video/VP8", true).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();

    let url = format!("http://{addr}{}", api::path::record("-"));
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .expect("record POST audio-only");
    assert_eq!(http::StatusCode::OK, res.status());

    let stream_dir = dir.path().join("-");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    let audio_session_dirs = |root: &std::path::Path| -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.is_dir() && p.join("a_init.m4s").exists())
            .collect()
    };
    while audio_session_dirs(&stream_dir).len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for rotated audio-only recording under {}",
            stream_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let status: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .expect("record status GET after rotation")
        .json()
        .await
        .unwrap();
    assert_eq!(status["recording"], true);
    assert_eq!(status["audio"], true);
    assert_eq!(status["video"], false);

    let res = client.delete(&url).send().await.expect("record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());

    let dirs = audio_session_dirs(&stream_dir);
    assert!(dirs.len() >= 2);
    for session_dir in dirs {
        let manifest = std::fs::read_to_string(session_dir.join("manifest.mpd")).unwrap();
        assert!(manifest.contains("contentType=\"audio\""));
        assert!(!manifest.contains("contentType=\"video\""));
        assert!(session_dir.join("a_init.m4s").exists());
        assert!(session_dir.join("a_seg_0001.m4s").exists());
        assert!(!session_dir.join("v_init.m4s").exists());
    }

    peer.close().await.expect("close publish peer");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_record_liveman_forwards_track_selection_status_and_errors() {
    let (node_addr, _dir) = start_recorder_liveion().await;
    let mut cfg = liveman::config::Config::default();
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    cfg.http.listen = liveman_addr;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![liveman::config::Node {
        alias: "node0".to_string(),
        url: format!("http://{node_addr}"),
        ..Default::default()
    }];
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, common::shutdown_signal()));

    let peer = publish_media(&node_addr, "video/VP8", true).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();

    // Wait for liveman to observe stream "-" from node0.
    let streams_url = format!("http://{liveman_addr}/api/streams/");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let streams = client
            .get(&streams_url)
            .send()
            .await
            .ok()
            .filter(|r| r.status().is_success());
        if let Some(resp) = streams
            && let Ok(list) = resp.json::<Vec<serde_json::Value>>().await
            && list.iter().any(|s| s["id"] == "-")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for stream '-' to appear in liveman"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let url = format!("http://{liveman_addr}{}", api::path::record("-"));

    // Invalid empty selection is rejected locally with 400.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": false, "video": false }))
        .send()
        .await
        .expect("liveman record POST disabled");
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());

    // Empty POST (no body, no Content-Type) defaults to audio+video and forwards VP8 400.
    let res = client
        .post(&url)
        .send()
        .await
        .expect("liveman record POST empty body");
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());
    let body = res.text().await.unwrap();
    assert!(body.contains("VP8"), "error should name the codec: {body}");

    // Audio-only selection bypasses VP8 video and succeeds.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .expect("liveman record POST audio-only");
    assert_eq!(http::StatusCode::OK, res.status());
    let started: serde_json::Value = res.json().await.unwrap();
    assert_eq!(started["started"], true);
    assert_eq!(started["audio"], true);
    assert_eq!(started["video"], false);
    assert!(!started["mpd_path"].as_str().unwrap_or("").is_empty());

    // Status exposes active track selection.
    let status: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .expect("liveman record GET active")
        .json()
        .await
        .unwrap();
    assert_eq!(status["recording"], true);
    assert_eq!(status["audio"], true);
    assert_eq!(status["video"], false);

    // Mismatched track selection forwards 409 from liveion.
    let res = client
        .post(&url)
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("liveman record POST conflict");
    assert_eq!(http::StatusCode::CONFLICT, res.status());

    // Stop and confirm status omits audio/video.
    let res = client
        .delete(&url)
        .send()
        .await
        .expect("liveman record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());
    let stopped: serde_json::Value = res.json().await.unwrap();
    assert_eq!(stopped["stopped"], true);

    let status: serde_json::Value = client
        .get(&url)
        .send()
        .await
        .expect("liveman record GET stopped")
        .json()
        .await
        .unwrap();
    assert_eq!(status["recording"], false);
    assert!(status.get("audio").is_none());
    assert!(status.get("video").is_none());

    peer.close().await.expect("close publish peer");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_record_liveman_rotation_preserves_track_selection() {
    let (node_addr, dir) = start_recorder_liveion_with(|cfg| {
        cfg.recorder.max_recording_seconds = 0;
    })
    .await;
    let peer = publish_media(&node_addr, "video/VP8", true).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();

    // Start audio-only recording directly on liveion so VP8 video is bypassed.
    let node_record_url = format!("http://{node_addr}{}", api::path::record("-"));
    let res = client
        .post(&node_record_url)
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .expect("node record POST audio-only");
    assert_eq!(http::StatusCode::OK, res.status());
    let first: api::recorder::StartRecordResponse = res.json().await.unwrap();
    wait_for_path(
        &dir.path().join(&first.record_dir).join("a_init.m4s"),
        Duration::from_secs(5),
    )
    .await;

    let mut cfg = liveman::config::Config::default();
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    cfg.http.listen = liveman_addr;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.auto_record.enabled = true;
    cfg.auto_record.auto_streams = vec!["-".to_string()];
    cfg.auto_record.tick_ms = 60_000;
    cfg.auto_record.max_recording_seconds = 2;
    cfg.nodes = vec![liveman::config::Node {
        alias: "node0".to_string(),
        url: format!("http://{node_addr}"),
        ..Default::default()
    }];
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, common::shutdown_signal()));

    let stream_dir = dir.path().join("-");
    let audio_session_dirs = |root: &std::path::Path| -> Vec<std::path::PathBuf> {
        let Ok(entries) = std::fs::read_dir(root) else {
            return Vec::new();
        };
        entries
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.is_dir() && p.join("a_init.m4s").exists())
            .collect()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while audio_session_dirs(&stream_dir).len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for liveman rotated audio-only recording under {}",
            stream_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let liveman_record_url = format!("http://{liveman_addr}{}", api::path::record("-"));
    let status: serde_json::Value = client
        .get(&liveman_record_url)
        .send()
        .await
        .expect("liveman record GET after rotation")
        .json()
        .await
        .unwrap();
    assert_eq!(status["recording"], true);
    assert_eq!(status["audio"], true);
    assert_eq!(status["video"], false);

    let res = client
        .delete(&liveman_record_url)
        .send()
        .await
        .expect("liveman record DELETE");
    assert_eq!(http::StatusCode::OK, res.status());

    let dirs = audio_session_dirs(&stream_dir);
    assert!(dirs.len() >= 2);
    for session_dir in dirs {
        let manifest = std::fs::read_to_string(session_dir.join("manifest.mpd")).unwrap();
        assert!(manifest.contains("contentType=\"audio\""));
        assert!(!manifest.contains("contentType=\"video\""));
        assert!(session_dir.join("a_init.m4s").exists());
        assert!(session_dir.join("a_seg_0001.m4s").exists());
        assert!(!session_dir.join("v_init.m4s").exists());
    }

    peer.close().await.expect("close publish peer");
}

/// Issue #526: recording objects must be served streamed (not buffered whole
/// in memory) and honor single Range requests with 206/416.
#[tokio::test]
async fn test_record_object_streams_and_honors_range() {
    let (addr, dir) = start_recorder_liveion().await;

    let object = b"0123456789abcdef";
    let rel = "stream1/1/manifest.mpd";
    let abs = dir.path().join(rel);
    std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
    std::fs::write(&abs, object).unwrap();

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/api/record/object/{rel}");
    let header_str = |res: &reqwest::Response, name: http::header::HeaderName| {
        res.headers()
            .get(name)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    };

    // Full body, with range support advertised.
    let res = client.get(&url).send().await.unwrap();
    assert_eq!(http::StatusCode::OK, res.status());
    assert_eq!(header_str(&res, http::header::ACCEPT_RANGES), "bytes");
    assert_eq!(header_str(&res, http::header::CONTENT_LENGTH), "16");
    assert_eq!(
        header_str(&res, http::header::CONTENT_TYPE),
        "application/dash+xml"
    );
    assert_eq!(res.bytes().await.unwrap().as_ref(), object);

    // Explicit range -> 206.
    let res = client
        .get(&url)
        .header("range", "bytes=4-7")
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::PARTIAL_CONTENT, res.status());
    assert_eq!(
        header_str(&res, http::header::CONTENT_RANGE),
        "bytes 4-7/16"
    );
    assert_eq!(header_str(&res, http::header::CONTENT_LENGTH), "4");
    assert_eq!(res.bytes().await.unwrap().as_ref(), &object[4..8]);

    // Suffix range.
    let res = client
        .get(&url)
        .header("range", "bytes=-4")
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::PARTIAL_CONTENT, res.status());
    assert_eq!(res.bytes().await.unwrap().as_ref(), &object[12..16]);

    // End beyond the object is clamped.
    let res = client
        .get(&url)
        .header("range", "bytes=14-100")
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::PARTIAL_CONTENT, res.status());
    assert_eq!(
        header_str(&res, http::header::CONTENT_RANGE),
        "bytes 14-15/16"
    );
    assert_eq!(res.bytes().await.unwrap().as_ref(), &object[14..16]);

    // Unsatisfiable -> 416.
    let res = client
        .get(&url)
        .header("range", "bytes=100-200")
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::RANGE_NOT_SATISFIABLE, res.status());
    assert_eq!(header_str(&res, http::header::CONTENT_RANGE), "bytes */16");

    // Malformed and multi-range headers are ignored -> 200 full body.
    for range in ["items=1-2", "bytes=9-5", "bytes=0-1,3-4"] {
        let res = client
            .get(&url)
            .header("range", range)
            .send()
            .await
            .unwrap();
        assert_eq!(http::StatusCode::OK, res.status(), "range: {range}");
        assert_eq!(res.bytes().await.unwrap().as_ref(), object);
    }
}

/// Issue #525: `DELETE /api/recordings` with `delete_files` removes the
/// recording files from storage along with the (acked-only) index rows.
#[tokio::test]
async fn test_delete_recordings_with_delete_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().to_string();
    let index = dir.path().join("index.json").to_str().unwrap().to_string();

    // Three sessions: two acked, one still active.
    let sessions = [
        ("1000000001", "Acked"),
        ("1000000002", "Acked"),
        ("1000000003", "Active"),
    ];
    let mut entries = Vec::new();
    for (record, status) in sessions {
        let record_dir = format!("s1/{record}");
        std::fs::create_dir_all(dir.path().join(&record_dir)).unwrap();
        std::fs::write(dir.path().join(&record_dir).join("manifest.mpd"), b"mpd").unwrap();
        std::fs::write(dir.path().join(&record_dir).join("v_init.m4s"), b"init").unwrap();
        entries.push(serde_json::json!({
            "record": record,
            "stream": "s1",
            "record_dir": record_dir,
            "mpd_path": format!("{record_dir}/manifest.mpd"),
            "start_ts": 1000000001000000i64,
            "status": status,
            "updated_at": 1000000001000000i64,
        }));
    }
    std::fs::write(
        dir.path().join("index.json"),
        serde_json::to_string(&entries).unwrap(),
    )
    .unwrap();

    let addr = common::start_liveion_with(None, |cfg| {
        cfg.recorder.storage = storage::StorageConfig::Fs { root };
        cfg.recorder.index_path = Some(index);
    })
    .await;

    let client = reqwest::Client::new();
    let url = format!("http://{addr}{}", api::path::recordings_delete());
    let delete = |record: &str, delete_files: bool| {
        let client = client.clone();
        let url = url.clone();
        let record = record.to_string();
        async move {
            client
                .delete(url)
                .json(&serde_json::json!({
                    "records": [{ "stream": "s1", "record": record }],
                    "delete_files": delete_files,
                }))
                .send()
                .await
                .unwrap()
        }
    };

    // Metadata-only delete: the row goes, the files stay.
    let res = delete("1000000001", false).await;
    assert_eq!(http::StatusCode::OK, res.status());
    let body: api::recorder::DeleteRecordingsResponse = res.json().await.unwrap();
    assert_eq!(body.deleted, 1);
    assert_eq!(body.removed_dirs, 0);
    assert!(dir.path().join("s1/1000000001").exists());

    // delete_files removes the whole record dir from storage.
    let res = delete("1000000002", true).await;
    let body: api::recorder::DeleteRecordingsResponse = res.json().await.unwrap();
    assert_eq!(body.deleted, 1);
    assert_eq!(body.removed_dirs, 1);
    assert!(!dir.path().join("s1/1000000002").exists());

    // An active (not acked) row can neither be acked nor deleted (files included).
    let ack_res = client
        .patch(format!("http://{addr}{}", api::path::recordings_ack()))
        .json(&serde_json::json!({
            "records": [{ "stream": "s1", "record": "1000000003" }],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::OK, ack_res.status());
    let ack_body: api::recorder::AckRecordingsResponse = ack_res.json().await.unwrap();
    assert_eq!(ack_body.acked, 0);

    let res = delete("1000000003", true).await;
    let body: api::recorder::DeleteRecordingsResponse = res.json().await.unwrap();
    assert_eq!(body.deleted, 0);
    assert_eq!(body.removed_dirs, 0);
    assert!(dir.path().join("s1/1000000003").exists());
}
