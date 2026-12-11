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
    ) -> usize {
        let sps = make_rtp(ssrc, *seq, ts, false, SPS_NALU);
        *seq = seq.wrapping_add(1);
        assert_eq!(
            processor
                .push_video_packet(seg, MIME_TYPE_H264, &sps, at)
                .await,
            0
        );
        let pps = make_rtp(ssrc, *seq, ts, false, PPS_NALU);
        *seq = seq.wrapping_add(1);
        assert_eq!(
            processor
                .push_video_packet(seg, MIME_TYPE_H264, &pps, at)
                .await,
            0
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
            if line.trim_start().starts_with("<S ")
                && let Some(d_pos) = line.find("d=\"")
            {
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
            assert_eq!(
                written, 1,
                "normal video frame {frame_idx} should be written"
            );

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
                assert_eq!(
                    processor
                        .push_video_packet(&mut seg, MIME_TYPE_H264, &late_a, at)
                        .await,
                    0
                );
                assert_eq!(
                    processor
                        .push_video_packet(&mut seg, MIME_TYPE_H264, &late_b, at)
                        .await,
                    0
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
            assert_eq!(processor.push_audio_packet(&mut seg, &pkt, at).await, 1);

            if pkt_idx == 300 {
                let reordered = make_rtp(
                    0x2002,
                    a_seq.wrapping_sub(2),
                    a_ts.wrapping_sub(960),
                    false,
                    OPUS_FRAME,
                );
                assert_eq!(
                    processor.push_audio_packet(&mut seg, &reordered, at).await,
                    0
                );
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
            assert_eq!(written, 1);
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
            assert_eq!(
                written, 1,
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
            assert_eq!(processor.push_audio_packet(&mut seg, &pkt, at).await, 1);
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

    #[tokio::test]
    async fn reordered_packets_mid_keyframe_do_not_corrupt_or_drop_sps_pps_idr() {
        const POISON_NALU: &[u8] = &[0x41, 0xDE, 0xAD, 0xBE, 0xEF];

        let (_tmp, op, mut seg) = test_segmenter("mid-keyframe-reorder").await;
        let mut processor = MediaPacketProcessor::new("test_stream".to_string(), 48_000);
        seg.expect_video_track(MIME_TYPE_H264, Some(96), Some(0x1001), None);

        let t0 = Instant::now();
        // Pre-keyframe P-frame (segmenter cannot initialize v_init.m4s yet).
        let pre = make_rtp(0x1001, 100, 90_000, true, NON_IDR_NALU);
        assert_eq!(
            processor
                .push_video_packet(&mut seg, MIME_TYPE_H264, &pre, t0)
                .await,
            1
        );
        assert!(!op.exists("mid-keyframe-reorder/v_init.m4s").await.unwrap());

        // Start assembling multi-packet keyframe: SPS (seq=101, marker=false).
        let t1 = t0 + Duration::from_millis(33);
        let sps = make_rtp(0x1001, 101, 93_000, false, SPS_NALU);
        assert_eq!(
            processor
                .push_video_packet(&mut seg, MIME_TYPE_H264, &sps, t1)
                .await,
            0
        );

        // Inject BOTH a late non-marker packet and a late marker=true packet
        // mid-keyframe. Neither may poison parser_h264's buffer or flush SPS!
        let late_non_marker = make_rtp(0x1001, 98, 84_000, false, POISON_NALU);
        let late_marker = make_rtp(0x1001, 99, 87_000, true, POISON_NALU);
        assert_eq!(
            processor
                .push_video_packet(
                    &mut seg,
                    MIME_TYPE_H264,
                    &late_non_marker,
                    t1 + Duration::from_millis(1),
                )
                .await,
            0
        );
        assert_eq!(
            processor
                .push_video_packet(
                    &mut seg,
                    MIME_TYPE_H264,
                    &late_marker,
                    t1 + Duration::from_millis(2),
                )
                .await,
            0
        );

        // Finish the keyframe: PPS (seq=102, marker=false) + IDR (seq=103, marker=true).
        let pps = make_rtp(0x1001, 102, 93_000, false, PPS_NALU);
        let idr = make_rtp(0x1001, 103, 93_000, true, IDR_NALU);
        assert_eq!(
            processor
                .push_video_packet(&mut seg, MIME_TYPE_H264, &pps, t1)
                .await,
            0
        );
        assert_eq!(
            processor
                .push_video_packet(&mut seg, MIME_TYPE_H264, &idr, t1)
                .await,
            1
        );

        seg.flush().await.unwrap();
        assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);
        assert!(op.exists("mid-keyframe-reorder/v_init.m4s").await.unwrap());

        let seg_bytes = op
            .read("mid-keyframe-reorder/v_seg_0001.m4s")
            .await
            .unwrap()
            .to_vec();
        assert!(
            !seg_bytes
                .windows(POISON_NALU.len())
                .any(|w| w == POISON_NALU),
            "reordered NALU bytes leaked into fMP4 segment"
        );
    }

    fn make_stap_a_keyframe_payload() -> Vec<u8> {
        let mut stap = vec![0x78]; // STAP-A indicator (NRI=3, Type=24)
        for nalu in [SPS_NALU, PPS_NALU, IDR_NALU] {
            stap.extend_from_slice(&(nalu.len() as u16).to_be_bytes());
            stap.extend_from_slice(nalu);
        }
        stap
    }

    #[tokio::test]
    async fn same_ssrc_restart_preserves_leading_keyframe_and_av_sync() {
        let (_tmp, op, mut seg) = test_segmenter("same-ssrc-restart").await;
        let mut processor = MediaPacketProcessor::new("test_stream".to_string(), 48_000);
        seg.expect_video_track(MIME_TYPE_H264, Some(96), Some(0x1001), None);

        let base = Instant::now();

        // Phase 1: short 1-second burst of P-frames only (seq 40..70, no SPS/PPS
        // yet so v_init.m4s is still uninitialized).
        let mut v_seq: u16 = 40;
        let mut v_ts: u32 = 120_000;
        for frame_idx in 0..30u32 {
            let at = base + Duration::from_nanos(u64::from(frame_idx) * 33_333_333);
            let p = make_rtp(0x1001, v_seq, v_ts, true, NON_IDR_NALU);
            v_seq = v_seq.wrapping_add(1);
            assert_eq!(
                processor
                    .push_video_packet(&mut seg, MIME_TYPE_H264, &p, at)
                    .await,
                1
            );
            v_ts = v_ts.wrapping_add(3_000);
        }
        assert!(!op.exists("same-ssrc-restart/v_init.m4s").await.unwrap());

        // Phase 2: 4-second pause, then same-SSRC restart at seq=1, ts=0 using a
        // single-packet STAP-A keyframe (SPS+PPS+IDR in 1 RTP packet) followed
        // by P-frames only. packets 1..=2 are held until packet 3 confirms the
        // reset and flushes all 3 frames in order, preserving the leading STAP-A
        // keyframe so v_init.m4s initializes cleanly.
        let stap_payload = Bytes::from(make_stap_a_keyframe_payload());
        let mut v_seq2: u16 = 1;
        let mut v_ts2: u32 = 0;
        let mut total_phase2_written = 0usize;
        for frame_idx in 0..150u32 {
            let at = base
                + Duration::from_secs(5)
                + Duration::from_nanos(u64::from(frame_idx) * 33_333_333);
            let pkt = if frame_idx == 0 {
                let mut pkt = Packet::default();
                pkt.header.ssrc = 0x1001;
                pkt.header.sequence_number = v_seq2;
                pkt.header.timestamp = v_ts2;
                pkt.header.marker = true;
                pkt.payload = stap_payload.clone();
                pkt
            } else {
                make_rtp(0x1001, v_seq2, v_ts2, true, NON_IDR_NALU)
            };
            v_seq2 = v_seq2.wrapping_add(1);
            let written = processor
                .push_video_packet(&mut seg, MIME_TYPE_H264, &pkt, at)
                .await;
            if frame_idx < 2 {
                assert_eq!(written, 0, "packets 1..=2 held awaiting confirmation");
            } else if frame_idx == 2 {
                assert_eq!(written, 3, "packet 3 flushes STAP-A keyframe + 2 P-frames");
            } else {
                assert_eq!(written, 1);
            }
            total_phase2_written += written;
            v_ts2 = v_ts2.wrapping_add(3_000);
        }
        assert_eq!(total_phase2_written, 150);
        assert!(
            op.exists("same-ssrc-restart/v_init.m4s").await.unwrap(),
            "leading STAP-A keyframe on same-SSRC reset must initialize v_init.m4s"
        );

        // Phase 3: another 3-second pause on the now-initialized stream, then a
        // second same-SSRC restart at seq=1, ts=0 with a 3-packet keyframe
        // (SPS+PPS+IDR) for 5 seconds, verifying timeline duration across pause.
        let mut v_seq3: u16 = 1;
        let mut v_ts3: u32 = 0;
        for frame_idx in 0..150u32 {
            let at = base
                + Duration::from_secs(13)
                + Duration::from_nanos(u64::from(frame_idx) * 33_333_333);
            let written = if frame_idx == 0 {
                push_h264_keyframe(&mut processor, &mut seg, 0x1001, &mut v_seq3, v_ts3, at).await
            } else {
                let p = make_rtp(0x1001, v_seq3, v_ts3, true, NON_IDR_NALU);
                v_seq3 = v_seq3.wrapping_add(1);
                processor
                    .push_video_packet(&mut seg, MIME_TYPE_H264, &p, at)
                    .await
            };
            assert_eq!(written, 1);
            v_ts3 = v_ts3.wrapping_add(3_000);
        }

        seg.flush().await.unwrap();
        assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);

        let mpd_bytes = op.read("same-ssrc-restart/manifest.mpd").await.unwrap();
        let mpd = String::from_utf8(mpd_bytes.to_vec()).unwrap();
        let video_durs = parse_segment_durations(&mpd, "video");
        let video_secs = video_durs.iter().sum::<u64>() as f64 / 90_000.0;
        // Phase 1 had no SPS/PPS so Segmenter initialized at t=5s with the 4s
        // pause duration (~4.03s) + 5s Phase 2 + 3s pause + 5s Phase 3 ≈ 17s.
        assert!(
            (video_secs - 17.0).abs() < 0.25,
            "expected ~17s initialized video timeline across two same-SSRC resets, got {video_secs:.3}s"
        );
    }

    #[tokio::test]
    async fn video_track_disconnect_and_resubscribe_preserves_av_sync_and_clears_partial_nalu() {
        const STALE_PARTIAL_NALU: &[u8] = &[0x41, 0xBA, 0xAD, 0xF0, 0x0D];

        let (_tmp, op, mut seg) = test_segmenter("track-resubscribe").await;
        let mut processor = MediaPacketProcessor::new("test_stream".to_string(), 48_000);
        seg.expect_video_track(MIME_TYPE_H264, Some(96), Some(0x1001), None);

        let base = Instant::now();

        // Phase 1: 12 seconds of video on SSRC 0x1001.
        let mut v_seq: u16 = 5_000;
        let mut v_ts: u32 = 300_000;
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
            assert_eq!(written, 1);
            v_ts = v_ts.wrapping_add(3_000);
        }

        // Leave an incomplete non-marker packet in the H.264 parser right before
        // the video track receiver closes (`reset_video()`).
        let dangling = make_rtp(0x1001, v_seq, v_ts, false, STALE_PARTIAL_NALU);
        assert_eq!(
            processor
                .push_video_packet(
                    &mut seg,
                    MIME_TYPE_H264,
                    &dangling,
                    base + Duration::from_secs(12),
                )
                .await,
            0
        );
        processor.reset_video();

        // Phase 2: 5-second video outage while audio continues, then video
        // re-subscribes at t=17s (even reusing SSRC 0x1001 and seq=1) for 12s.
        let mut v_seq2: u16 = 1;
        let mut v_ts2: u32 = 0;
        for frame_idx in 0..360u32 {
            let at = base
                + Duration::from_secs(17)
                + Duration::from_nanos(u64::from(frame_idx) * 33_333_333);
            let written = if frame_idx.is_multiple_of(60) {
                push_h264_keyframe(&mut processor, &mut seg, 0x1001, &mut v_seq2, v_ts2, at).await
            } else {
                let p = make_rtp(0x1001, v_seq2, v_ts2, true, NON_IDR_NALU);
                v_seq2 = v_seq2.wrapping_add(1);
                processor
                    .push_video_packet(&mut seg, MIME_TYPE_H264, &p, at)
                    .await
            };
            assert_eq!(written, 1);
            v_ts2 = v_ts2.wrapping_add(3_000);
        }

        // Continuous audio for all 29 seconds.
        let mut a_seq: u16 = 1;
        let mut a_ts: u32 = 0;
        for pkt_idx in 0..1450u32 {
            let at = base + Duration::from_millis(u64::from(pkt_idx) * 20);
            let pkt = make_rtp(0x2002, a_seq, a_ts, false, OPUS_FRAME);
            a_seq = a_seq.wrapping_add(1);
            assert_eq!(processor.push_audio_packet(&mut seg, &pkt, at).await, 1);
            a_ts = a_ts.wrapping_add(960);
        }

        seg.flush().await.unwrap();
        assert_eq!(seg.media_outcome(), RecordingMediaOutcome::Complete);

        let mpd_bytes = op.read("track-resubscribe/manifest.mpd").await.unwrap();
        let mpd = String::from_utf8(mpd_bytes.to_vec()).unwrap();
        let video_durs = parse_segment_durations(&mpd, "video");
        let audio_durs = parse_segment_durations(&mpd, "audio");
        let video_secs = video_durs.iter().sum::<u64>() as f64 / 90_000.0;
        let audio_secs = audio_durs.iter().sum::<u64>() as f64 / 48_000.0;

        assert!(
            (video_secs - 29.0).abs() < 0.25,
            "expected ~29s video timeline across reset_video() pause, got {video_secs:.3}s"
        );
        assert!(
            (audio_secs - 29.0).abs() < 0.25,
            "expected ~29s audio timeline, got {audio_secs:.3}s"
        );
        assert!(
            (video_secs - audio_secs).abs() < 0.25,
            "A/V sync lost across reset_video() pause: video={video_secs:.3}s audio={audio_secs:.3}s"
        );

        // Verify dangling partial NALU bytes before reset_video() never leaked
        // into any recorded video segment.
        for idx in 1..=video_durs.len() {
            let seg_path = format!("track-resubscribe/v_seg_{idx:04}.m4s");
            let bytes = op.read(&seg_path).await.unwrap().to_vec();
            assert!(
                !bytes
                    .windows(STALE_PARTIAL_NALU.len())
                    .any(|w| w == STALE_PARTIAL_NALU),
                "stale partial NALU from before reset_video() leaked into {seg_path}"
            );
        }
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
