#[cfg(all(test, feature = "recorder"))]
use crate::recorder::segmenter::{RecordingMediaOutcome, Segmenter};
use crate::recorder::should_record;
use bytes::Bytes;
use opendal::Operator;
use opendal::services::Fs;
use tempfile::TempDir;

async fn test_segmenter(prefix: &str) -> (TempDir, Operator, Segmenter) {
    let tmp = TempDir::new().expect("create temp dir");
    let builder = Fs::default().root(tmp.path().to_str().unwrap());
    let op = Operator::new(builder).unwrap().finish();
    let seg = Segmenter::new(
        op.clone(),
        "test_stream".to_string(),
        prefix.to_string(),
        None,
        None,
    )
    .await
    .expect("create segmenter");
    (tmp, op, seg)
}

fn h264_idr_with_config() -> Bytes {
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xE0, 0x1E, 0x8D, 0x68, 0x50]);
    buf.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x06, 0xE2]);
    buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00]);
    Bytes::from(buf)
}

#[tokio::test]
async fn h264_flush_waits_for_init_segment_and_manifest() {
    let (_tmp, op, mut seg) = test_segmenter("h264").await;

    seg.expect_video_track("video/h264", Some(96), Some(1234), None);
    seg.push_h264(h264_idr_with_config(), 3000).await.unwrap();
    seg.flush().await.unwrap();

    assert!(op.exists("h264/v_init.m4s").await.unwrap());
    assert!(op.exists("h264/v_seg_0001.m4s").await.unwrap());
    assert!(op.exists("h264/manifest.mpd").await.unwrap());
    assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);
}

#[tokio::test]
async fn audio_only_recording_is_complete_without_video() {
    let (_tmp, op, mut seg) = test_segmenter("audio").await;

    seg.push_opus(Bytes::from_static(&[0x11, 0x22, 0x33]), 960)
        .await
        .unwrap();
    seg.flush().await.unwrap();

    assert!(op.exists("audio/a_init.m4s").await.unwrap());
    assert!(op.exists("audio/a_seg_0001.m4s").await.unwrap());
    assert!(op.exists("audio/manifest.mpd").await.unwrap());
    assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);
}

#[tokio::test]
async fn expected_video_without_video_segments_is_degraded() {
    let (_tmp, _op, mut seg) = test_segmenter("video-missing").await;

    seg.expect_video_track("video/h264", Some(96), Some(1234), None);
    seg.push_opus(Bytes::from_static(&[0x11, 0x22, 0x33]), 960)
        .await
        .unwrap();
    seg.flush().await.unwrap();

    assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Degraded);
}

#[tokio::test]
async fn vp9_keyframe_initializes_video_without_codec_config_blob() {
    let (_tmp, op, mut seg) = test_segmenter("vp9").await;

    seg.expect_video_track("video/vp9", Some(98), Some(1234), None);
    seg.configure_video_from_track_metadata("video/vp9", None, Some((640, 360)));
    seg.push_vp9(Bytes::from_static(&[0x82, 0x49, 0x83, 0x42]), 3000)
        .await
        .unwrap();
    seg.flush().await.unwrap();

    assert!(op.exists("vp9/v_init.m4s").await.unwrap());
    assert!(op.exists("vp9/v_seg_0001.m4s").await.unwrap());
    assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);
}

#[tokio::test]
async fn av1_can_initialize_from_track_metadata_before_late_keyframe() {
    let (_tmp, op, mut seg) = test_segmenter("av1").await;

    seg.expect_video_track("video/av1", Some(99), Some(1234), None);
    seg.configure_video_from_track_metadata(
        "video/av1",
        Some(vec![vec![0x81, 0x08, 0, 0]]),
        Some((640, 360)),
    );
    seg.push_av1(Bytes::from_static(&[0x12, 0x00]), 3000)
        .await
        .unwrap();
    seg.flush().await.unwrap();

    assert!(op.exists("av1/v_init.m4s").await.unwrap());
    assert!(op.exists("av1/v_seg_0001.m4s").await.unwrap());
    assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);
}

#[tokio::test]
async fn h265_can_initialize_from_complete_track_metadata() {
    let (_tmp, op, mut seg) = test_segmenter("h265-complete").await;

    seg.expect_video_track("video/h265", Some(100), Some(1234), None);
    seg.configure_video_from_track_metadata(
        "video/h265",
        Some(vec![vec![0x01, 0x01, 0x60, 0x00]]),
        Some((640, 360)),
    );
    seg.push_h265(Bytes::from_static(&[0, 0, 0, 1, 0x02, 0x01, 0x55]), 3000)
        .await
        .unwrap();
    seg.flush().await.unwrap();

    assert!(op.exists("h265-complete/v_init.m4s").await.unwrap());
    assert!(op.exists("h265-complete/v_seg_0001.m4s").await.unwrap());
    assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);
}

#[tokio::test]
async fn h265_requires_vps_sps_and_pps_before_video_is_complete() {
    let (_tmp, _op, mut seg) = test_segmenter("h265").await;

    seg.expect_video_track("video/h265", Some(100), Some(1234), None);
    seg.push_opus(Bytes::from_static(&[0x11, 0x22]), 960)
        .await
        .unwrap();
    seg.flush().await.unwrap();

    assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Degraded);
}

#[test]
fn test_should_record_glob() {
    let patterns = vec!["live/*".to_string(), "demo".to_string()];
    assert!(should_record(&patterns, "live/abc"));
    assert!(!should_record(&patterns, "other/stream"));
    assert!(should_record(&patterns, "demo"));
}

#[cfg(all(test, feature = "recorder"))]
mod timeline_regression {
    use super::test_segmenter;
    use crate::recorder::segmenter::RecordingMediaOutcome;
    use crate::recorder::task::MediaPacketProcessor;
    use bytes::Bytes;
    use rtc::peer_connection::configuration::media_engine::MIME_TYPE_H264;
    use rtc_rtp::packet::Packet;
    use std::time::{Duration, Instant};

    const SPS_NALU: &[u8] = &[0x67, 0x42, 0xE0, 0x1E, 0x8D, 0x68, 0x50];
    const PPS_NALU: &[u8] = &[0x68, 0xCE, 0x06, 0xE2];
    const IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00];
    const NON_IDR_NALU: &[u8] = &[0x41, 0x9A, 0x22, 0x11];
    const OPUS_FRAME: &[u8] = &[0x11, 0x22, 0x33];

    fn make_rtp(
        ssrc: u32,
        sequence_number: u16,
        timestamp: u32,
        marker: bool,
        payload: &'static [u8],
    ) -> Packet {
        let mut pkt = Packet::default();
        pkt.header.ssrc = ssrc;
        pkt.header.sequence_number = sequence_number;
        pkt.header.timestamp = timestamp;
        pkt.header.marker = marker;
        pkt.payload = Bytes::from_static(payload);
        pkt
    }

    async fn push_h264_keyframe(
        processor: &mut MediaPacketProcessor,
        seg: &mut crate::recorder::segmenter::Segmenter,
        ssrc: u32,
        seq: &mut u16,
        ts: u32,
        at: Instant,
    ) -> bool {
        let sps = make_rtp(ssrc, *seq, ts, false, SPS_NALU);
        *seq = seq.wrapping_add(1);
        assert!(
            !processor
                .push_video_packet(seg, MIME_TYPE_H264, &sps, at)
                .await
        );
        let pps = make_rtp(ssrc, *seq, ts, false, PPS_NALU);
        *seq = seq.wrapping_add(1);
        assert!(
            !processor
                .push_video_packet(seg, MIME_TYPE_H264, &pps, at)
                .await
        );
        let idr = make_rtp(ssrc, *seq, ts, true, IDR_NALU);
        *seq = seq.wrapping_add(1);
        processor
            .push_video_packet(seg, MIME_TYPE_H264, &idr, at)
            .await
    }

    fn parse_segment_durations(mpd: &str, content_type: &str) -> Vec<u64> {
        let marker = format!("contentType=\"{content_type}\"");
        let start = mpd
            .find(&marker)
            .unwrap_or_else(|| panic!("missing {marker} in manifest:\n{mpd}"));
        let rest = &mpd[start..];
        let end = rest
            .find("</AdaptationSet>")
            .expect("missing closing AdaptationSet");
        let section = &rest[..end];

        let mut durations = Vec::new();
        for line in section.lines() {
            if let Some(d_pos) = line.find("d=\"") {
                let after = &line[d_pos + 3..];
                if let Some(quote) = after.find('"')
                    && let Ok(dur) = after[..quote].parse::<u64>()
                {
                    durations.push(dur);
                }
            }
        }
        durations
    }

    #[tokio::test]
    async fn mpd_timeline_survives_rollover_reordering_and_timestamp_reset() {
        let (_tmp, op, mut seg) = test_segmenter("discontinuity").await;
        let mut processor = MediaPacketProcessor::new("test_stream".to_string(), 48_000);
        seg.expect_video_track(MIME_TYPE_H264, Some(96), Some(0x1001), None);

        let base = Instant::now();
        let mut v_seq: u16 = 100;
        // Start just below u32::MAX so normal playback rolls over cleanly.
        let mut v_ts: u32 = u32::MAX.wrapping_sub(90_000 * 5);
        let mut a_seq: u16 = 500;
        let mut a_ts: u32 = u32::MAX.wrapping_sub(48_000 * 5);

        // 24 seconds at 30 fps video (720 frames) and 50 fps audio (1200 frames).
        for frame_idx in 0..720u32 {
            let at = base + Duration::from_nanos(u64::from(frame_idx) * 33_333_333);

            // Simulate a publisher timestamp reset midway (frame 360 = 12s).
            if frame_idx == 360 {
                v_ts = 9_000;
            }

            let written = if frame_idx.is_multiple_of(60) {
                push_h264_keyframe(&mut processor, &mut seg, 0x1001, &mut v_seq, v_ts, at).await
            } else {
                let p = make_rtp(0x1001, v_seq, v_ts, true, NON_IDR_NALU);
                v_seq = v_seq.wrapping_add(1);
                processor
                    .push_video_packet(&mut seg, MIME_TYPE_H264, &p, at)
                    .await
            };
            assert!(written, "normal video frame {frame_idx} should be written");

            // Inject single and 2-packet late/reordered video frames around normal playback.
            if frame_idx == 180 {
                let late_a = make_rtp(
                    0x1001,
                    v_seq.wrapping_sub(3),
                    v_ts.wrapping_sub(6_000),
                    true,
                    NON_IDR_NALU,
                );
                let late_b = make_rtp(
                    0x1001,
                    v_seq.wrapping_sub(2),
                    v_ts.wrapping_sub(3_000),
                    true,
                    NON_IDR_NALU,
                );
                assert!(
                    !processor
                        .push_video_packet(&mut seg, MIME_TYPE_H264, &late_a, at)
                        .await
                );
                assert!(
                    !processor
                        .push_video_packet(&mut seg, MIME_TYPE_H264, &late_b, at)
                        .await
                );
            }

            v_ts = v_ts.wrapping_add(3_000);
        }

        for pkt_idx in 0..1200u32 {
            let at = base + Duration::from_millis(u64::from(pkt_idx) * 20);
            if pkt_idx == 600 {
                a_ts = 1_920;
            }
            let pkt = make_rtp(0x2002, a_seq, a_ts, false, OPUS_FRAME);
            a_seq = a_seq.wrapping_add(1);
            assert!(processor.push_audio_packet(&mut seg, &pkt, at).await);

            if pkt_idx == 300 {
                let reordered = make_rtp(
                    0x2002,
                    a_seq.wrapping_sub(2),
                    a_ts.wrapping_sub(960),
                    false,
                    OPUS_FRAME,
                );
                assert!(!processor.push_audio_packet(&mut seg, &reordered, at).await);
            }

            a_ts = a_ts.wrapping_add(960);
        }

        seg.flush().await.unwrap();
        assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);

        let mpd_bytes = op.read("discontinuity/manifest.mpd").await.unwrap();
        let mpd = String::from_utf8(mpd_bytes.to_vec()).unwrap();

        let video_durs = parse_segment_durations(&mpd, "video");
        let audio_durs = parse_segment_durations(&mpd, "audio");
        assert!(!video_durs.is_empty());
        assert!(!audio_durs.is_empty());

        for &dur in &video_durs {
            assert!(
                dur < 90_000 * 30,
                "anomalous video segment duration {dur} in manifest:\n{mpd}"
            );
        }

        let video_secs = video_durs.iter().sum::<u64>() as f64 / 90_000.0;
        let audio_secs = audio_durs.iter().sum::<u64>() as f64 / 48_000.0;

        assert!(
            (video_secs - 24.0).abs() < 0.2,
            "expected ~24s video timeline, got {video_secs:.3}s"
        );
        assert!(
            (audio_secs - 24.0).abs() < 0.2,
            "expected ~24s audio timeline, got {audio_secs:.3}s"
        );
        assert!(
            (video_secs - audio_secs).abs() < 0.2,
            "A/V drift too large: video={video_secs:.3}s audio={audio_secs:.3}s"
        );
    }

    #[tokio::test]
    async fn mpd_preserves_av_sync_across_ssrc_reconnect_pause() {
        let (_tmp, op, mut seg) = test_segmenter("reconnect").await;
        let mut processor = MediaPacketProcessor::new("test_stream".to_string(), 48_000);
        seg.expect_video_track(MIME_TYPE_H264, Some(96), Some(0x1001), None);

        let base = Instant::now();

        // Phase 1: 12 seconds of video on SSRC 0x1001.
        let mut v_seq: u16 = 20_000;
        let mut v_ts: u32 = 500_000;
        for frame_idx in 0..360u32 {
            let at = base + Duration::from_nanos(u64::from(frame_idx) * 33_333_333);
            let written = if frame_idx.is_multiple_of(60) {
                push_h264_keyframe(&mut processor, &mut seg, 0x1001, &mut v_seq, v_ts, at).await
            } else {
                let p = make_rtp(0x1001, v_seq, v_ts, true, NON_IDR_NALU);
                v_seq = v_seq.wrapping_add(1);
                processor
                    .push_video_packet(&mut seg, MIME_TYPE_H264, &p, at)
                    .await
            };
            assert!(written);
            v_ts = v_ts.wrapping_add(3_000);
        }

        // Phase 2: 5-second video pause, then reconnect on new SSRC 0x9999 with
        // reset sequence=1 and timestamp=0 for another 12 seconds (total = 29s).
        let mut v_seq2: u16 = 1;
        let mut v_ts2: u32 = 0;
        for frame_idx in 0..360u32 {
            let at = base
                + Duration::from_secs(17)
                + Duration::from_nanos(u64::from(frame_idx) * 33_333_333);
            let written = if frame_idx.is_multiple_of(60) {
                push_h264_keyframe(&mut processor, &mut seg, 0x9999, &mut v_seq2, v_ts2, at).await
            } else {
                let p = make_rtp(0x9999, v_seq2, v_ts2, true, NON_IDR_NALU);
                v_seq2 = v_seq2.wrapping_add(1);
                processor
                    .push_video_packet(&mut seg, MIME_TYPE_H264, &p, at)
                    .await
            };
            assert!(
                written,
                "reconnected SSRC frame {frame_idx} must not be dropped"
            );
            v_ts2 = v_ts2.wrapping_add(3_000);
        }

        // Continuous audio for the entire 29 seconds (1450 packets at 20ms).
        let mut a_seq: u16 = 1;
        let mut a_ts: u32 = 0;
        for pkt_idx in 0..1450u32 {
            let at = base + Duration::from_millis(u64::from(pkt_idx) * 20);
            let pkt = make_rtp(0x2002, a_seq, a_ts, false, OPUS_FRAME);
            a_seq = a_seq.wrapping_add(1);
            assert!(processor.push_audio_packet(&mut seg, &pkt, at).await);
            a_ts = a_ts.wrapping_add(960);
        }

        seg.flush().await.unwrap();
        assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);

        let mpd_bytes = op.read("reconnect/manifest.mpd").await.unwrap();
        let mpd = String::from_utf8(mpd_bytes.to_vec()).unwrap();

        let video_durs = parse_segment_durations(&mpd, "video");
        let audio_durs = parse_segment_durations(&mpd, "audio");

        let video_secs = video_durs.iter().sum::<u64>() as f64 / 90_000.0;
        let audio_secs = audio_durs.iter().sum::<u64>() as f64 / 48_000.0;

        assert!(
            (video_secs - 29.0).abs() < 0.25,
            "expected ~29s video timeline across 5s pause, got {video_secs:.3}s"
        );
        assert!(
            (audio_secs - 29.0).abs() < 0.25,
            "expected ~29s audio timeline, got {audio_secs:.3}s"
        );
        assert!(
            (video_secs - audio_secs).abs() < 0.25,
            "A/V sync lost across reconnect pause: video={video_secs:.3}s audio={audio_secs:.3}s"
        );
    }
}

#[cfg(all(test, feature = "recorder", feature = "source-sdp"))]
mod on_demand {
    use crate::config::{Config, RecorderConfig, StreamConfig, StreamEntry};
    use crate::recorder::{self, is_recording};
    use crate::stream::manager::Manager;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    async fn wait_for_recording(stream: &str, expected: bool, what: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if is_recording(stream).await == expected {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for: {what}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// An on-demand stream must not be recorded while in standby: recording
    /// starts when its sources (virtual publisher) start and stops when they
    /// stop, driven by PublishStarted/PublishStopped.
    #[tokio::test]
    async fn on_demand_recording_follows_source_lifecycle() {
        let tmp = TempDir::new().expect("create temp dir");
        let sdp_path = tmp.path().join("od.sdp");
        let sdp = "v=0\r\n\
                   o=- 0 0 IN IP4 127.0.0.1\r\n\
                   s=test\r\n\
                   c=IN IP4 127.0.0.1\r\n\
                   t=0 0\r\n\
                   m=video 0 RTP/AVP 96\r\n\
                   a=rtpmap:96 H264/90000\r\n";
        std::fs::write(&sdp_path, sdp).unwrap();

        let mut streams = HashMap::new();
        streams.insert(
            "od".to_string(),
            StreamEntry {
                sources: vec![crate::config::SourceConfig {
                    url: Some(format!("file://{}", sdp_path.to_string_lossy())),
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
                on_demand: true,
                ..Default::default()
            },
        );
        let cfg = Config {
            stream: StreamConfig { streams },
            recorder: RecorderConfig {
                auto_streams: vec!["od".to_string()],
                storage: storage::StorageConfig::Fs {
                    root: tmp.path().join("rec").to_string_lossy().to_string(),
                },
                max_recording_seconds: 0,
                ..Default::default()
            },
            ..Default::default()
        };

        let cancel = CancellationToken::new();
        let manager = Arc::new(Manager::new(cfg.clone(), cancel.clone()).await);
        recorder::init(manager.clone(), cfg.recorder.clone()).await;
        manager.provision_streams().await;

        // Standby on-demand stream: StreamCreated fired at provisioning, but
        // recording must NOT have started.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !is_recording("od").await,
            "standby on-demand stream is being recorded"
        );

        // First subscriber arrives -> source starts -> PublishStarted ->
        // recording starts.
        manager.ensure_on_demand_source("od").await.unwrap();
        wait_for_recording("od", true, "recording start").await;

        // Sources stop -> PublishStopped -> recording stops.
        manager
            .stop_stream_source("od", crate::event::SessionStopReason::PeerClosed)
            .await
            .unwrap();
        wait_for_recording("od", false, "recording stop").await;

        cancel.cancel();
    }
}
