use std::sync::Arc;
use std::time::{Duration, Instant};

use super::RecordingInfo;
use crate::recorder::codec::Av1RtpParser;
use crate::recorder::codec::H265RtpParser;
use crate::recorder::codec::h264::H264RtpParser;
use crate::recorder::codec::opus::OpusRtpParser;
use crate::recorder::codec::vp9::Vp9RtpParser;
use crate::recorder::rtp_timestamp::{
    RtpPacketGate, RtpSampleTracker, SampleTimestampClock, TimestampStep,
};
use crate::recorder::segmenter::{RecordingMediaOutcome, Segmenter};
use crate::stream::manager::Manager;
use anyhow::{Result, anyhow};
use api::recorder::RecordingStatus;
use bytes::Bytes;
use chrono::Utc;
use opendal::Operator;
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_AV1, MIME_TYPE_H264, MIME_TYPE_HEVC, MIME_TYPE_OPUS, MIME_TYPE_VP9,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TRACK_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct RecordingTask {
    pub stream: String,
    pub info: RecordingInfo,
    started_at: Instant,
    base_dir_override: Option<String>,
    op: Operator,
    handle: JoinHandle<RecordingMediaOutcome>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

pub struct RecordingStopOutcome {
    pub status: RecordingStatus,
    pub end_ts: i64,
    pub duration_ms: i32,
}

impl RecordingTask {
    pub async fn spawn(
        manager: Arc<Manager>,
        stream: &str,
        path_prefix_override: Option<String>,
        record_audio: bool,
        record_video: bool,
        uploader: Option<Arc<crate::recorder::uploader::UploadManager>>,
        local_dir: Option<String>,
    ) -> Result<Self> {
        let stream_name = stream.to_string();
        let base_dir_override = path_prefix_override;

        // Get storage Operator
        let op = {
            let guard = crate::recorder::STORAGE.read().await;
            match guard.as_ref() {
                Some(op) => {
                    tracing::debug!(
                        "[recorder] obtained storage operator for stream {}",
                        stream_name
                    );
                    op.clone()
                }
                None => {
                    let err_msg =
                        format!("storage operator not initialized for stream {stream_name}");
                    tracing::error!("[recorder] {}", err_msg);
                    return Err(anyhow!(err_msg));
                }
            }
        };

        // Directory prefix, allow override; default to /<stream_id>/<record_id>
        // record_id unix timestamp(10)
        let generated_record_id = chrono::Utc::now().timestamp();
        let (path_prefix, override_provided) = if let Some(ref p) = base_dir_override {
            (p.clone(), true)
        } else {
            (format!("{}/{}", stream_name, generated_record_id), false)
        };

        let derived_record_id = path_prefix
            .rsplit('/')
            .find(|segment| {
                !segment.is_empty()
                    && segment.len() >= 10
                    && segment.chars().all(|c| c.is_ascii_digit())
            })
            .and_then(|s| s.parse::<i64>().ok());

        let record_id = if override_provided {
            derived_record_id.unwrap_or(0)
        } else {
            generated_record_id
        };

        tracing::info!(
            "[recorder] initializing recording for stream {} with path prefix: {}",
            stream_name,
            path_prefix
        );

        // Initialize Segmenter
        let mut segmenter = match Segmenter::new(
            op.clone(),
            stream_name.clone(),
            path_prefix.clone(),
            uploader,
            local_dir,
        )
        .await
        {
            Ok(seg) => {
                tracing::debug!(
                    "[recorder] segmenter initialized for stream {} at path {}",
                    stream_name,
                    path_prefix
                );
                seg
            }
            Err(e) => {
                tracing::error!(
                    "[recorder] failed to initialize segmenter for stream {}: {}",
                    stream_name,
                    e
                );
                return Err(e);
            }
        };

        // Obtain PeerForward from Manager
        let peer_forward_opt = manager.get_forward(&stream_name).await;

        let forward = peer_forward_opt.ok_or(anyhow!("stream forward not found"))?;

        // Subscribe to track change notifications to avoid polling
        let mut track_change_rx = forward.subscribe_tracks_change();

        // Wait for at least one media track (video preferred, audio fallback)
        let mut video_track_info_opt = None;
        let mut audio_track_info_opt = None;
        let mut codec_mime_opt: Option<String> = None;
        let mut video_receiver_opt = None;
        let mut audio_receiver_opt = None;

        let deadline = tokio::time::Instant::now() + TRACK_WAIT_TIMEOUT;

        loop {
            if record_video && video_track_info_opt.is_none() {
                video_track_info_opt = forward.first_video_track_info().await;
                if let Some(info) = video_track_info_opt.as_ref() {
                    codec_mime_opt = Some(info.codec_mime.clone());
                }
            }

            if record_video && video_track_info_opt.is_some() && video_receiver_opt.is_none() {
                video_receiver_opt = forward.subscribe_video_rtp().await;
            }

            if record_audio && audio_track_info_opt.is_none() {
                audio_track_info_opt = forward.first_audio_track_info().await;
            }

            if record_audio && audio_receiver_opt.is_none() {
                audio_receiver_opt = forward.subscribe_audio_rtp().await;
            }

            let have_video =
                record_video && codec_mime_opt.is_some() && video_receiver_opt.is_some();
            let have_audio = record_audio && audio_receiver_opt.is_some();

            if have_video || have_audio {
                break;
            }

            if let Some((expected_video, expected_audio)) =
                forward.negotiated_publish_track_counts().await
                && !(record_video && expected_video > 0)
                && !(record_audio && expected_audio > 0)
            {
                return Err(crate::recorder::MissingRequestedTrack {
                    audio: record_audio,
                    video: record_video,
                }
                .into());
            }

            tracing::debug!(
                "[recorder] waiting for media tracks of stream {}",
                stream_name
            );
            match tokio::time::timeout_at(deadline, track_change_rx.recv()).await {
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    return Err(anyhow!("forward closed while waiting for media tracks"));
                }
                Err(_) => {
                    return Err(crate::recorder::MissingRequestedTrack {
                        audio: record_audio,
                        video: record_video,
                    }
                    .into());
                }
            }
        }

        if let Some(codec) = codec_mime_opt.as_ref() {
            tracing::info!(
                "[recorder] stream {} use video codec {}",
                stream_name,
                codec
            );
            if !is_supported_video_codec(codec) {
                return Err(crate::recorder::UnsupportedVideoCodec(codec.clone()).into());
            }
        } else if record_video {
            tracing::info!(
                "[recorder] stream {} has no video track yet; starting with audio (Opus)",
                stream_name
            );
        } else {
            tracing::info!(
                "[recorder] stream {} recording audio-only (Opus)",
                stream_name
            );
        }

        if audio_receiver_opt.is_some() && audio_track_info_opt.is_none() {
            audio_track_info_opt = forward.first_audio_track_info().await;
        }
        if let Some(info) = audio_track_info_opt.as_ref()
            && !info.codec_mime.is_empty()
            && !is_supported_audio_codec(&info.codec_mime)
        {
            return Err(crate::recorder::UnsupportedAudioCodec(info.codec_mime.clone()).into());
        }

        if video_receiver_opt.is_some() {
            let info = match video_track_info_opt.take() {
                Some(info) => Some(info),
                None => forward.first_video_track_info().await,
            };
            if let Some(info) = info {
                codec_mime_opt = Some(info.codec_mime.clone());
                segmenter.expect_video_track(
                    info.codec_mime.clone(),
                    info.payload_type,
                    info.ssrc,
                    Some(info.fmtp.as_str()),
                );
                segmenter.configure_video_from_track_metadata(&info.codec_mime, None, None);
                tracing::info!(
                    "[recorder] stream {} video track detected codec={} payload_type={:?} ssrc={:?}",
                    stream_name,
                    info.codec_mime,
                    info.payload_type,
                    info.ssrc
                );
            }
        }

        if audio_receiver_opt.is_some() {
            tracing::info!("[recorder] stream {} audio track detected", stream_name);
        }

        let mut audio_clock_rate = 48_000;
        if audio_receiver_opt.is_some() {
            let info = match audio_track_info_opt.take() {
                Some(info) => Some(info),
                None => forward.first_audio_track_info().await,
            };
            if let Some(info) = info {
                let crate::forward::AudioTrackInfo {
                    clock_rate,
                    channels,
                    codec_mime,
                    fmtp,
                } = info;
                if clock_rate > 0 {
                    audio_clock_rate = clock_rate;
                }
                let fmtp_opt = if fmtp.trim().is_empty() {
                    None
                } else {
                    Some(fmtp.as_str())
                };
                segmenter.configure_audio_track(clock_rate, channels, codec_mime, fmtp_opt);
            }
        }

        tracing::info!(
            "[recorder] subscribed RTP for stream {} video={} audio={}",
            stream_name,
            video_receiver_opt.is_some(),
            audio_receiver_opt.is_some()
        );

        let stream_name_cloned = stream_name.clone();
        let forward_clone = forward.clone();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();

        let manifest_path = format!("{}/manifest.mpd", path_prefix);
        let op_for_task = op.clone();

        let handle = tokio::spawn(async move {
            let mut segmenter = segmenter;
            let mut audio_clock_rate = audio_clock_rate;
            let mut video_rx_opt = video_receiver_opt;
            let mut audio_rx_opt = audio_receiver_opt;
            let mut codec_mime_opt = codec_mime_opt;
            let mut missing_video_codec_logged = false;
            let mut unsupported_audio_codec_logged = false;
            let mut track_change_closed = false;
            let mut processor =
                MediaPacketProcessor::new(stream_name_cloned.clone(), audio_clock_rate);

            let mut frame_cnt_video: u64 = 0;
            let mut frame_cnt_audio: u64 = 0;
            let mut last_log = Instant::now();

            // Timer for checking keyframe request (video only)
            let mut keyframe_check_interval = tokio::time::interval(Duration::from_secs(1));

            // Track PLI request success for logging
            let mut last_pli_log = Instant::now();
            if video_rx_opt.is_some() {
                request_keyframe(&forward_clone, &stream_name_cloned, &mut segmenter).await;
            }

            loop {
                tokio::select! {
                    biased;
                    _ = &mut shutdown_rx => {
                        tracing::info!("[recorder] received stop signal for stream {}", stream_name_cloned);
                        break;
                    },
                    _ = keyframe_check_interval.tick(), if video_rx_opt.is_some() => {
                        if segmenter.should_request_keyframe() {
                            request_keyframe(&forward_clone, &stream_name_cloned, &mut segmenter).await;
                            if last_pli_log.elapsed() >= Duration::from_secs(30) {
                                tracing::info!("[recorder] {} PLI stats: {}", stream_name_cloned, segmenter.pli_stats());
                                last_pli_log = Instant::now();
                            }
                        }
                    },

                    result = async {
                        match video_rx_opt.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    }, if video_rx_opt.is_some() => {
                        match result {
                            Ok(packet) => {
                                if codec_mime_opt.is_none() {
                                    codec_mime_opt = forward_clone
                                        .first_video_track_info()
                                        .await
                                        .map(|info| info.codec_mime);
                                }

                                let Some(codec_mime) = codec_mime_opt.as_ref() else {
                                    if !missing_video_codec_logged {
                                        tracing::warn!(
                                            "[recorder] {} received video RTP but video codec metadata is unavailable; payload_type={} ssrc={}",
                                            stream_name_cloned,
                                            packet.header.payload_type,
                                            packet.header.ssrc
                                        );
                                        missing_video_codec_logged = true;
                                    }
                                    continue;
                                };

                                frame_cnt_video += processor
                                    .push_video_packet(&mut segmenter, codec_mime, &packet, Instant::now())
                                    .await as u64;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::warn!(
                                    "[recorder] {} video RTP receiver lagged, skipped {} packets",
                                    stream_name_cloned,
                                    skipped
                                );
                                processor.on_video_lagged();
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                video_rx_opt = None;
                                processor.reset_video();
                            }
                        }
                    },

                    result = async {
                        match audio_rx_opt.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    }, if audio_rx_opt.is_some() => {
                        match result {
                            Ok(packet) => {
                                frame_cnt_audio += processor
                                    .push_audio_packet(&mut segmenter, &packet, Instant::now())
                                    .await as u64;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::warn!(
                                    "[recorder] {} audio RTP receiver lagged, skipped {} packets",
                                    stream_name_cloned,
                                    skipped
                                );
                                processor.on_audio_lagged();
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                audio_rx_opt = None;
                                processor.reset_audio();
                            }
                        }
                    },

                    change = track_change_rx.recv(), if ((record_video && video_rx_opt.is_none()) || (record_audio && audio_rx_opt.is_none() && !unsupported_audio_codec_logged)) && !track_change_closed => {
                        if matches!(change, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                            track_change_closed = true;
                            if video_rx_opt.is_none() && audio_rx_opt.is_none() {
                                break;
                            }
                            continue;
                        }

                        if record_video && codec_mime_opt.is_none() {
                            if let Some(info) = forward_clone.first_video_track_info().await {
                                codec_mime_opt = Some(info.codec_mime);
                            }
                            if let Some(codec) = codec_mime_opt.as_ref() {
                                tracing::info!(
                                    "[recorder] stream {} detected video codec {}",
                                    stream_name_cloned,
                                    codec
                                );
                                if !is_supported_video_codec(codec) {
                                    tracing::warn!(
                                        "[recorder] stream {} video codec {} is not supported by recorder",
                                        stream_name_cloned,
                                        codec
                                    );
                                }
                            }
                        }

                        if record_video
                            && codec_mime_opt.is_some()
                            && video_rx_opt.is_none()
                            && let Some(rx) = forward_clone.subscribe_video_rtp().await
                        {
                            if let Some(info) = forward_clone.first_video_track_info().await {
                                codec_mime_opt = Some(info.codec_mime.clone());
                                segmenter.expect_video_track(
                                    info.codec_mime.clone(),
                                    info.payload_type,
                                    info.ssrc,
                                    Some(info.fmtp.as_str()),
                                );
                                segmenter.configure_video_from_track_metadata(&info.codec_mime, None, None);
                            }
                            tracing::info!(
                                "[recorder] stream {} video track became available",
                                stream_name_cloned
                            );
                            video_rx_opt = Some(rx);
                            request_keyframe(&forward_clone, &stream_name_cloned, &mut segmenter).await;
                        }

                        if record_audio
                            && !unsupported_audio_codec_logged
                            && audio_rx_opt.is_none()
                        {
                            let audio_info = forward_clone.first_audio_track_info().await;
                            if let Some(info) = audio_info.as_ref()
                                && !info.codec_mime.is_empty()
                                && !is_supported_audio_codec(&info.codec_mime)
                            {
                                tracing::warn!(
                                    "[recorder] stream {} audio codec {} is not supported by recorder; skipping audio track",
                                    stream_name_cloned,
                                    info.codec_mime
                                );
                                unsupported_audio_codec_logged = true;
                            } else if let Some(rx) = forward_clone.subscribe_audio_rtp().await {
                                if let Some(info) = audio_info {
                                    let crate::forward::AudioTrackInfo {
                                        clock_rate,
                                        channels,
                                        codec_mime,
                                        fmtp,
                                    } = info;
                                    if clock_rate > 0 && clock_rate != audio_clock_rate {
                                        audio_clock_rate = clock_rate;
                                        processor.configure_audio_clock_rate(audio_clock_rate);
                                    }
                                    let fmtp_opt = if fmtp.trim().is_empty() {
                                        None
                                    } else {
                                        Some(fmtp.as_str())
                                    };
                                    segmenter.configure_audio_track(
                                        clock_rate, channels, codec_mime, fmtp_opt,
                                    );
                                }
                                tracing::info!(
                                    "[recorder] stream {} audio track became available",
                                    stream_name_cloned
                                );
                                audio_rx_opt = Some(rx);
                            }
                        }
                    }
                }

                if video_rx_opt.is_none() && audio_rx_opt.is_none() {
                    break;
                }

                if last_log.elapsed() >= Duration::from_secs(5) {
                    match (video_rx_opt.is_some(), audio_rx_opt.is_some()) {
                        (true, true) => {
                            tracing::info!(
                                "[recorder] stream {} received {} video frames and {} audio packets in last 5s",
                                stream_name_cloned,
                                frame_cnt_video,
                                frame_cnt_audio
                            );
                            frame_cnt_audio = 0;
                        }
                        (true, false) => {
                            tracing::info!(
                                "[recorder] stream {} received {} video frames in last 5s",
                                stream_name_cloned,
                                frame_cnt_video
                            );
                            frame_cnt_audio = 0;
                        }
                        (false, true) => {
                            tracing::info!(
                                "[recorder] stream {} received {} audio packets in last 5s",
                                stream_name_cloned,
                                frame_cnt_audio
                            );
                            frame_cnt_audio = 0;
                        }
                        (false, false) => {}
                    }
                    frame_cnt_video = 0;
                    last_log = Instant::now();
                }
            }

            if let Err(e) = segmenter.flush().await {
                tracing::debug!("[recorder] {} flush error: {}", stream_name_cloned, e);
                return RecordingMediaOutcome::Failed;
            }

            let outcome = segmenter.media_outcome();
            match op_for_task.exists(&manifest_path).await {
                Ok(true) => outcome,
                Ok(false) => {
                    tracing::warn!(
                        "[recorder] {} no media manifest written at {}; mark recording as failed",
                        stream_name_cloned,
                        manifest_path
                    );
                    RecordingMediaOutcome::Failed
                }
                Err(e) => {
                    tracing::warn!(
                        "[recorder] {} failed to verify media manifest at {}: {}; mark recording as failed",
                        stream_name_cloned,
                        manifest_path,
                        e
                    );
                    RecordingMediaOutcome::Failed
                }
            }
        });

        let info = RecordingInfo {
            record_dir: path_prefix,
            record_id,
            start_ts_micros: Utc::now().timestamp_micros(),
            audio: record_audio,
            video: record_video,
        };

        Ok(Self {
            stream: stream_name,
            info,
            started_at: Instant::now(),
            base_dir_override,
            op,
            handle,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    pub async fn stop(mut self) -> RecordingStopOutcome {
        let stream = std::mem::take(&mut self.stream);
        tracing::info!("[recorder] stopping recording for stream {}", stream);

        if let Some(tx) = self.shutdown_tx.take()
            && tx.send(()).is_err()
        {
            tracing::debug!(
                "[recorder] stop signal dropped for stream {} (task already ended)",
                stream
            );
        }

        let status = match self.handle.await {
            Ok(RecordingMediaOutcome::Complete) => {
                let manifest_path = format!("{}/manifest.mpd", self.info.record_dir);
                match self.op.exists(&manifest_path).await {
                    Ok(true) => {
                        tracing::info!("[recorder] recording task for stream {} completed", stream);
                        RecordingStatus::Completed
                    }
                    Ok(false) => {
                        tracing::warn!(
                            "[recorder] recording task for stream {} ended without manifest {}; mark failed",
                            stream,
                            manifest_path
                        );
                        RecordingStatus::Failed
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[recorder] recording task for stream {} could not verify manifest {}: {}; mark failed",
                            stream,
                            manifest_path,
                            e
                        );
                        RecordingStatus::Failed
                    }
                }
            }
            Ok(RecordingMediaOutcome::Degraded) => {
                tracing::warn!(
                    "[recorder] recording task for stream {} completed degraded; expected video was missing from output",
                    stream
                );
                RecordingStatus::Failed
            }
            Ok(RecordingMediaOutcome::Failed) => {
                tracing::warn!(
                    "[recorder] recording task for stream {} completed without media samples",
                    stream
                );
                RecordingStatus::Failed
            }
            Err(e) => {
                if e.is_cancelled() {
                    tracing::warn!(
                        "[recorder] recording task for stream {} cancelled before completion",
                        stream
                    );
                } else {
                    tracing::error!(
                        "[recorder] recording task for stream {} exited with error: {}",
                        stream,
                        e
                    );
                }
                RecordingStatus::Failed
            }
        };

        let end_ts = Utc::now().timestamp_micros();
        let duration_ms = self.started_at.elapsed().as_millis().min(i32::MAX as u128) as i32;

        RecordingStopOutcome {
            status,
            end_ts,
            duration_ms,
        }
    }
}

async fn request_keyframe(
    forward: &crate::forward::PeerForward,
    stream_name: &str,
    segmenter: &mut Segmenter,
) {
    let Some(video_track) = forward.first_video_track().await else {
        tracing::warn!(
            "[recorder] {} cannot request keyframe: video track unavailable",
            stream_name
        );
        return;
    };
    let Some(ssrc) = video_track.ssrcs().await.into_iter().next() else {
        tracing::warn!(
            "[recorder] {} cannot request keyframe: video SSRC unavailable",
            stream_name
        );
        return;
    };

    match forward
        .send_rtcp_to_publish(
            crate::forward::rtcp::RtcpMessage::PictureLossIndication,
            ssrc,
        )
        .await
    {
        Ok(()) => {
            segmenter.record_pli_request();
            tracing::debug!(
                "[recorder] {} sent codec-agnostic PLI request for source ssrc {}",
                stream_name,
                ssrc
            );
        }
        Err(e) => {
            tracing::warn!(
                "[recorder] {} failed to send PLI for source ssrc {}: {:?}",
                stream_name,
                ssrc,
                e
            );
        }
    }
}

fn should_log_video_parser_counter(count: u64) -> bool {
    count <= 3 || count.is_power_of_two() || count.is_multiple_of(500)
}

pub(super) struct MediaPacketProcessor {
    stream_name: String,
    unsupported_video_codec_logged: bool,
    parser_h264: H264RtpParser,
    parser_h265: H265RtpParser,
    parser_av1: Av1RtpParser,
    parser_vp9: Vp9RtpParser,
    video_packets: RtpPacketGate<rtc::rtp::packet::Packet>,
    video_clock: SampleTimestampClock,
    video_partial_timestamp: Option<u32>,
    video_epoch_reset_pending: bool,
    video_frame_contiguous: bool,
    video_discontinuity_cnt: u64,
    parser_audio: OpusRtpParser,
    audio_timestamps: RtpSampleTracker<rtc::rtp::packet::Packet>,
    audio_discontinuity_cnt: u64,
    rtp_cnt_video: u64,
    parser_pending_cnt_video: u64,
    parser_error_cnt_video: u64,
}

impl MediaPacketProcessor {
    pub(super) fn new(stream_name: String, audio_clock_rate: u32) -> Self {
        let audio_clock_rate = if audio_clock_rate > 0 {
            audio_clock_rate
        } else {
            48_000
        };
        let audio_fallback_ticks = (audio_clock_rate / 50).max(1);
        Self {
            stream_name,
            unsupported_video_codec_logged: false,
            parser_h264: H264RtpParser::new(),
            parser_h265: H265RtpParser::new(),
            parser_av1: Av1RtpParser::new(),
            parser_vp9: Vp9RtpParser::new(),
            video_packets: RtpPacketGate::new(90_000),
            video_clock: SampleTimestampClock::new(90_000, 3_000),
            video_partial_timestamp: None,
            video_epoch_reset_pending: false,
            video_frame_contiguous: true,
            video_discontinuity_cnt: 0,
            parser_audio: OpusRtpParser::new(),
            audio_timestamps: RtpSampleTracker::new(audio_clock_rate, audio_fallback_ticks),
            audio_discontinuity_cnt: 0,
            rtp_cnt_video: 0,
            parser_pending_cnt_video: 0,
            parser_error_cnt_video: 0,
        }
    }

    pub(super) fn configure_audio_clock_rate(&mut self, audio_clock_rate: u32) {
        let audio_clock_rate = if audio_clock_rate > 0 {
            audio_clock_rate
        } else {
            48_000
        };
        let audio_fallback_ticks = (audio_clock_rate / 50).max(1);
        self.audio_timestamps = RtpSampleTracker::new(audio_clock_rate, audio_fallback_ticks);
    }

    fn reset_video_parsers(&mut self) {
        self.parser_h264 = H264RtpParser::new();
        self.parser_h265 = H265RtpParser::new();
        self.parser_av1 = Av1RtpParser::new();
        self.parser_vp9 = Vp9RtpParser::new();
        self.video_partial_timestamp = None;
    }

    pub(super) fn reset_video(&mut self) {
        self.reset_video_parsers();
        self.video_packets.on_track_disconnect();
    }

    pub(super) fn on_video_lagged(&mut self) {
        self.reset_video_parsers();
        self.video_packets.on_lagged();
        self.video_frame_contiguous = false;
    }

    pub(super) fn reset_audio(&mut self) {
        self.audio_timestamps.on_track_disconnect();
    }

    pub(super) fn on_audio_lagged(&mut self) {
        self.audio_timestamps.on_lagged();
    }

    pub(super) async fn push_video_packet(
        &mut self,
        segmenter: &mut Segmenter,
        codec_mime: &str,
        packet: &rtc::rtp::packet::Packet,
        received_at: Instant,
    ) -> usize {
        self.rtp_cnt_video += 1;
        if self.rtp_cnt_video == 1 || self.rtp_cnt_video.is_multiple_of(1500) {
            tracing::debug!(
                "[segmenter] {} video RTP packets={} marker={} timestamp={} payload_len={}",
                self.stream_name,
                self.rtp_cnt_video,
                packet.header.marker,
                packet.header.timestamp,
                packet.payload.len()
            );
        }

        if !is_supported_video_codec(codec_mime) {
            if !self.unsupported_video_codec_logged {
                tracing::warn!(
                    "[recorder] {} unsupported video codec {}; skip video packets",
                    self.stream_name,
                    codec_mime
                );
                self.unsupported_video_codec_logged = true;
            }
            return 0;
        }

        let accepted_packets = self.video_packets.push(
            packet.header.ssrc,
            packet.header.sequence_number,
            packet.header.timestamp,
            received_at,
            packet,
        );

        let mut frames_written = 0usize;
        let mut accepted_any = false;
        for accepted in accepted_packets {
            accepted_any = true;
            if self
                .process_accepted_video_packet(
                    segmenter,
                    codec_mime,
                    &accepted.payload,
                    accepted.received_at,
                    accepted.epoch_reset,
                    accepted.sequence_contiguous,
                )
                .await
            {
                frames_written += 1;
            }
        }

        if !accepted_any {
            tracing::debug!(
                "[recorder] {} dropping or holding out-of-order video RTP packet ssrc={} sequence={} timestamp={}",
                self.stream_name,
                packet.header.ssrc,
                packet.header.sequence_number,
                packet.header.timestamp
            );
        }

        frames_written
    }

    async fn process_accepted_video_packet(
        &mut self,
        segmenter: &mut Segmenter,
        codec_mime: &str,
        packet: &rtc::rtp::packet::Packet,
        received_at: Instant,
        epoch_reset: bool,
        sequence_contiguous: bool,
    ) -> bool {
        let pkt_ts = packet.header.timestamp;

        if epoch_reset {
            self.reset_video_parsers();
            self.video_epoch_reset_pending = true;
            self.video_frame_contiguous = true;
        } else {
            if !sequence_contiguous {
                self.video_frame_contiguous = false;
            }
            if let Some(partial_ts) = self.video_partial_timestamp
                && (!sequence_contiguous || partial_ts != pkt_ts)
            {
                self.reset_video_parsers();
                self.video_frame_contiguous = false;
            }
        }

        let mut frame_written = false;

        if codec_mime.eq_ignore_ascii_case(MIME_TYPE_H264) {
            match self.parser_h264.push_packet(packet) {
                Ok(Some((frame, _))) => {
                    let duration_ticks = self.next_video_duration_ticks(packet, received_at);
                    if let Err(e) = segmenter
                        .push_h264(Bytes::from(frame), duration_ticks)
                        .await
                    {
                        tracing::warn!(
                            "[recorder] {} failed to process H264 frame (storage error?): {}",
                            self.stream_name,
                            e
                        );
                    }
                    frame_written = true;
                }
                Ok(None) => {
                    self.video_partial_timestamp = Some(pkt_ts);
                    self.parser_pending_cnt_video += 1;
                }
                Err(e) => {
                    self.video_partial_timestamp = None;
                    self.parser_error_cnt_video += 1;
                    log_video_parser_error(
                        &self.stream_name,
                        codec_mime,
                        self.parser_error_cnt_video,
                        self.rtp_cnt_video,
                        packet,
                        &e,
                    );
                }
            }
        } else if codec_mime.eq_ignore_ascii_case(MIME_TYPE_HEVC) {
            match self.parser_h265.push_packet(packet) {
                Ok(Some((frame, is_keyframe))) => {
                    let duration_ticks = self.next_video_duration_ticks(packet, received_at);
                    if let Err(e) = segmenter.push_h265(frame.freeze(), duration_ticks).await {
                        tracing::warn!(
                            "[recorder] {} failed to process H265 frame: {}",
                            self.stream_name,
                            e
                        );
                    } else if is_keyframe {
                        tracing::trace!("[recorder] {} processed H265 keyframe", self.stream_name);
                    }
                    frame_written = true;
                }
                Ok(None) => {
                    self.video_partial_timestamp = Some(pkt_ts);
                    self.parser_pending_cnt_video += 1;
                }
                Err(e) => {
                    self.video_partial_timestamp = None;
                    self.parser_error_cnt_video += 1;
                    log_video_parser_error(
                        &self.stream_name,
                        codec_mime,
                        self.parser_error_cnt_video,
                        self.rtp_cnt_video,
                        packet,
                        &e,
                    );
                }
            }
        } else if codec_mime.eq_ignore_ascii_case(MIME_TYPE_AV1) {
            match self.parser_av1.push_packet(packet) {
                Ok(Some(frame)) => {
                    let duration_ticks = self.next_video_duration_ticks(packet, received_at);
                    if let Err(e) = segmenter.push_av1(frame.freeze(), duration_ticks).await {
                        tracing::warn!(
                            "[recorder] {} failed to process AV1 frame: {}",
                            self.stream_name,
                            e
                        );
                    }
                    frame_written = true;
                }
                Ok(None) => {
                    self.video_partial_timestamp = Some(pkt_ts);
                    self.parser_pending_cnt_video += 1;
                }
                Err(e) => {
                    self.video_partial_timestamp = None;
                    self.parser_error_cnt_video += 1;
                    log_video_parser_error(
                        &self.stream_name,
                        codec_mime,
                        self.parser_error_cnt_video,
                        self.rtp_cnt_video,
                        packet,
                        &e,
                    );
                }
            }
        } else if codec_mime.eq_ignore_ascii_case(MIME_TYPE_VP9) {
            match self.parser_vp9.push_packet(packet) {
                Ok(Some(frame)) => {
                    let duration_ticks = self.next_video_duration_ticks(packet, received_at);
                    if let Err(e) = segmenter.push_vp9(Bytes::from(frame), duration_ticks).await {
                        tracing::warn!(
                            "[recorder] {} failed to process VP9 frame: {}",
                            self.stream_name,
                            e
                        );
                    }
                    frame_written = true;
                }
                Ok(None) => {
                    self.video_partial_timestamp = Some(pkt_ts);
                    self.parser_pending_cnt_video += 1;
                }
                Err(e) => {
                    self.video_partial_timestamp = None;
                    self.parser_error_cnt_video += 1;
                    log_video_parser_error(
                        &self.stream_name,
                        codec_mime,
                        self.parser_error_cnt_video,
                        self.rtp_cnt_video,
                        packet,
                        &e,
                    );
                }
            }
        }

        if !frame_written
            && packet.header.marker
            && self.parser_error_cnt_video == 0
            && should_log_video_parser_counter(self.parser_pending_cnt_video)
        {
            tracing::warn!(
                "[recorder] {} {} parser has not emitted a frame at marker; rtp_packets={} pending_packets={} last_ts={} payload_type={} payload_len={}",
                self.stream_name,
                codec_mime,
                self.rtp_cnt_video,
                self.parser_pending_cnt_video,
                pkt_ts,
                packet.header.payload_type,
                packet.payload.len()
            );
        }

        frame_written
    }

    fn next_video_duration_ticks(
        &mut self,
        packet: &rtc::rtp::packet::Packet,
        received_at: Instant,
    ) -> u32 {
        self.video_partial_timestamp = None;
        let force_discontinuity = std::mem::take(&mut self.video_epoch_reset_pending);
        let contiguous = std::mem::replace(&mut self.video_frame_contiguous, true);
        let step = self.video_clock.advance(
            packet.header.ssrc,
            packet.header.timestamp,
            received_at,
            force_discontinuity,
            contiguous,
        );
        if step.discontinuity {
            log_timestamp_discontinuity(
                &self.stream_name,
                "video",
                &mut self.video_discontinuity_cnt,
                packet.header.ssrc,
                packet.header.sequence_number,
                packet.header.timestamp,
                step,
            );
        }
        step.duration_ticks
    }

    pub(super) async fn push_audio_packet(
        &mut self,
        segmenter: &mut Segmenter,
        packet: &rtc::rtp::packet::Packet,
        received_at: Instant,
    ) -> usize {
        let emitted = self.audio_timestamps.push(
            packet.header.ssrc,
            packet.header.sequence_number,
            packet.header.timestamp,
            received_at,
            packet,
        );

        let mut written = 0usize;
        for sample in emitted {
            let (payload, _) = match self.parser_audio.push_packet(&sample.payload) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if sample.step.discontinuity {
                log_timestamp_discontinuity(
                    &self.stream_name,
                    "audio",
                    &mut self.audio_discontinuity_cnt,
                    sample.ssrc,
                    sample.sequence,
                    sample.timestamp,
                    sample.step,
                );
            }
            if let Err(e) = segmenter
                .push_opus(Bytes::from(payload), sample.step.duration_ticks)
                .await
            {
                tracing::warn!(
                    "[recorder] {} failed to process Opus frame (storage error?): {}",
                    self.stream_name,
                    e
                );
            }
            written += 1;
        }

        if written == 0 {
            tracing::debug!(
                "[recorder] {} dropping or holding out-of-order audio RTP packet ssrc={} sequence={} timestamp={}",
                self.stream_name,
                packet.header.ssrc,
                packet.header.sequence_number,
                packet.header.timestamp
            );
        }

        written
    }
}

fn log_timestamp_discontinuity(
    stream_name: &str,
    media: &str,
    discontinuity_count: &mut u64,
    ssrc: u32,
    sequence: u16,
    timestamp: u32,
    step: TimestampStep,
) {
    *discontinuity_count += 1;
    if should_log_video_parser_counter(*discontinuity_count) {
        tracing::warn!(
            "[recorder] {} {} RTP timestamp discontinuity #{}; ssrc={} sequence={} timestamp={} using {} ticks",
            stream_name,
            media,
            *discontinuity_count,
            ssrc,
            sequence,
            timestamp,
            step.duration_ticks
        );
    } else {
        tracing::debug!(
            "[recorder] {} {} RTP timestamp discontinuity #{}; ssrc={} sequence={} timestamp={} using {} ticks",
            stream_name,
            media,
            *discontinuity_count,
            ssrc,
            sequence,
            timestamp,
            step.duration_ticks
        );
    }
}

fn log_video_parser_error(
    stream_name: &str,
    codec_mime: &str,
    parser_error_count: u64,
    rtp_packet_count: u64,
    packet: &rtc::rtp::packet::Packet,
    error: &anyhow::Error,
) {
    if should_log_video_parser_counter(parser_error_count) {
        tracing::warn!(
            "[recorder] {} {} parser error {}; rtp_packets={} marker={} timestamp={} payload_type={} payload_len={} error={}",
            stream_name,
            codec_mime,
            parser_error_count,
            rtp_packet_count,
            packet.header.marker,
            packet.header.timestamp,
            packet.header.payload_type,
            packet.payload.len(),
            error
        );
    }
}

fn is_supported_video_codec(codec_mime: &str) -> bool {
    codec_mime.eq_ignore_ascii_case(MIME_TYPE_H264)
        || codec_mime.eq_ignore_ascii_case(MIME_TYPE_HEVC)
        || codec_mime.eq_ignore_ascii_case(MIME_TYPE_AV1)
        || codec_mime.eq_ignore_ascii_case(MIME_TYPE_VP9)
}

fn is_supported_audio_codec(codec_mime: &str) -> bool {
    codec_mime.eq_ignore_ascii_case(MIME_TYPE_OPUS)
}

impl RecordingTask {
    pub(crate) fn has_exceeded(&self, max_duration: Duration) -> bool {
        self.started_at.elapsed() >= max_duration
    }

    pub(crate) fn next_rotation_base_dir(&self) -> Option<String> {
        self.base_dir_override
            .as_ref()
            .map(|current| Self::derive_next_base_dir(current))
    }

    fn derive_next_base_dir(current: &str) -> String {
        let trimmed = current.trim_end_matches('/');
        let next_ts = chrono::Utc::now().timestamp().to_string();
        if trimmed.is_empty() {
            return next_ts;
        }

        let mut segments: Vec<&str> = trimmed.split('/').collect();
        if let Some(last) = segments.last()
            && Self::looks_like_timestamp(last)
        {
            segments.pop();
        }

        if segments.is_empty() {
            next_ts
        } else {
            let mut new_path = segments.join("/");
            new_path.push('/');
            new_path.push_str(&next_ts);
            new_path
        }
    }

    fn looks_like_timestamp(segment: &str) -> bool {
        segment.len() >= 9 && segment.chars().all(|c| c.is_ascii_digit())
    }
}
