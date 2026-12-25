use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{RwLock, broadcast};

use anyhow::{Result, anyhow};
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RTCRtpCodecParameters};
use rtc::shared::marshal::{Marshal, MarshalSize};

use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, trace, warn};

use crate::config::{RtspConfig, RtspListen};
use crate::forward::rtcp::{
    FirSequenceTracker, PUBLISHER_KEYFRAME_EGRESS_INTERVAL, PublisherKeyframeThrottle, RtcpMessage,
    build_fir_packet, fir_target_ssrcs,
};
use crate::forward::track::PublishTrackRemote;
use crate::stream::manager::Manager;
use rtc_rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc_rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtsp::{ServerConfig, udp_route};

const DEFAULT_STREAM: &str = "rtsp";

/// Sequence for the virtual-subscriber ids of RTSP pull clients
/// (`virtual-rtsp-pull-N`): each PLAYing pull taps tracks directly, so it
/// registers on the manager to stay visible and counted as on-demand
/// demand.
static PULL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub async fn start_rtsp_server(
    manager: Arc<Manager>,
    config: RtspConfig,
    cancel: CancellationToken,
) -> Result<()> {
    let listen = RtspListen::parse(&config.listen)
        .map_err(|e| anyhow!("invalid RTSP listen URL '{}': {e}", config.listen))?;
    info!(
        "Starting RTSP server on {} (auth: {})",
        listen.addr,
        listen.enable_auth()
    );
    let listen_addr = format_bind_addr(listen.addr);
    let handler = RtspHandler {
        manager,
        stream_ready: Arc::new(RwLock::new(HashMap::new())),
    };
    let server_config = ServerConfig {
        listen_addr: listen.addr,
        max_connections: config.max_connections,
        session_timeout: config.session_timeout,
        enable_auth: listen.enable_auth(),
        username: listen.username.clone().unwrap_or_default(),
        password: listen.password.clone().unwrap_or_default(),
        realm: config.realm.clone(),
    };

    let listener = tokio::net::TcpListener::bind(&listen_addr)
        .await
        .map_err(|e| anyhow!("failed to bind RTSP server on {listen_addr}: {e}"))?;

    tokio::spawn(async move {
        if let Err(e) = rtsp::run_rtsp_server(
            listener,
            rtsp::SessionMode::Mixed,
            handler,
            server_config,
            cancel,
        )
        .await
        {
            error!("RTSP server error: {}", e);
        }
    });

    Ok(())
}

#[derive(Clone)]
struct RtspHandler {
    manager: Arc<Manager>,
    stream_ready: Arc<RwLock<HashMap<String, broadcast::Sender<()>>>>,
}

#[async_trait::async_trait]
impl rtsp::server::SessionHandler for RtspHandler {
    async fn on_announce(&self, path: String, sdp: Vec<u8>) -> Result<()> {
        let stream_id = stream_id_from_path(path);
        let media_info = rtsp::parse_media_info_from_sdp(&sdp)?;

        // Recreate the stream so a new publisher always starts from a clean state.
        // A provisioned stream is only reset to standby by the teardown (it
        // still exists), so the create is conditional on the forward being gone.
        let _ = self.manager.teardown_stream(&stream_id).await;
        if self.manager.get_forward(&stream_id).await.is_none() {
            self.manager.stream_create(stream_id.clone()).await?;
        }
        let forward = self
            .manager
            .get_forward(&stream_id)
            .await
            .ok_or_else(|| anyhow!("Forward {} disappeared after create", stream_id))?;

        if let Some(video) = &media_info.video_codec {
            let codec = video_codec_to_rtc(video);
            if let Err(e) = forward.add_virtual_track(RtpCodecKind::Video, codec).await {
                warn!(
                    "Failed to add virtual video track for {}: {:?}",
                    stream_id, e
                );
            }
        }
        if let Some(audio) = &media_info.audio_codec {
            let codec = audio_codec_to_rtc(audio);
            if let Err(e) = forward.add_virtual_track(RtpCodecKind::Audio, codec).await {
                warn!(
                    "Failed to add virtual audio track for {}: {:?}",
                    stream_id, e
                );
            }
        }

        self.notify_stream_ready(&stream_id).await;

        info!("RTSP push accepted for stream {}", stream_id);
        Ok(())
    }

    async fn on_describe(&self, path: String) -> Result<Vec<u8>> {
        let stream_id = stream_id_from_path(path);
        // An on-demand stream starts its configured sources here so the
        // tracks exist by the time the SDP is built.
        #[cfg(feature = "source")]
        self.manager
            .ensure_on_demand_source(&stream_id)
            .await
            .map_err(|e| anyhow!("on-demand source not ready: {e:?}"))?;
        let forward = wait_for_forward(&self.manager, &self.stream_ready, &stream_id)
            .await
            .map_err(|e| anyhow!("Stream {} not available: {}", stream_id, e))?;
        let tracks = wait_for_tracks(&forward)
            .await
            .map_err(|e| anyhow!("Stream {} has no tracks: {}", stream_id, e))?;
        Ok(build_sdp_from_tracks(&tracks)?.into_bytes())
    }

    async fn on_session(
        &self,
        path: String,
        mode: rtsp::SessionMode,
        media_info: rtsp::MediaInfo,
        endpoint: rtsp::SessionEndpoint,
        cancel: CancellationToken,
    ) -> Result<()> {
        let stream_id = stream_id_from_path(path);

        match mode {
            rtsp::SessionMode::Push => {
                let (mut rx, tx) = match endpoint {
                    rtsp::SessionEndpoint::Push(rx, tx) => (rx, tx),
                    _ => return Err(anyhow!("Expected push endpoint")),
                };

                let forward = self.manager.get_or_create_forward(&stream_id).await;
                let channel_to_kind = build_channel_kind_map(&media_info);

                // Forward RTCP keyframe requests from pull subscribers back to the
                // push client on its RTCP channel.
                let rtcp_channel = media_info
                    .video_transport
                    .as_ref()
                    .and_then(|t| t.tcp_channels())
                    .map(|(_, rtcp)| rtcp)
                    .unwrap_or(1);
                let mut rtcp_rx = forward.internal.publish_rtcp_channel.subscribe();
                let stream_id_for_rtcp = stream_id.clone();
                let push_cancel = cancel.child_token();
                let rtcp_cancel = push_cancel.clone();
                tokio::spawn(async move {
                    let mut fir_seq = FirSequenceTracker::default();
                    let mut keyframe_throttle = PublisherKeyframeThrottle::default();
                    loop {
                        tokio::select! {
                            _ = rtcp_cancel.cancelled() => break,
                            result = rtcp_rx.recv() => {
                                let (msg, ssrc) = match result {
                                    Ok(v) => v,
                                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                        debug!(
                                            "RTCP feedback lagged for {}, skipped {} messages",
                                            stream_id_for_rtcp, skipped
                                        );
                                        continue;
                                    }
                                    Err(broadcast::error::RecvError::Closed) => break,
                                };
                                let now = std::time::Instant::now();
                                if matches!(
                                    msg,
                                    RtcpMessage::PictureLossIndication
                                        | RtcpMessage::FullIntraRequest
                                ) && !keyframe_throttle.should_allow(
                                    ssrc,
                                    now,
                                    PUBLISHER_KEYFRAME_EGRESS_INTERVAL,
                                ) {
                                    debug!(
                                        "Throttled RTCP {:?} for {} ssrc {}",
                                        msg, stream_id_for_rtcp, ssrc
                                    );
                                    continue;
                                }
                                let packet = match msg {
                                    RtcpMessage::PictureLossIndication => {
                                        let pli = PictureLossIndication::default()
                                            .with_sender_ssrc(0)
                                            .with_media_ssrc(ssrc);
                                        match pli.marshal() {
                                            Ok(buf) => buf.to_vec(),
                                            Err(e) => {
                                                debug!(
                                                    "Failed to marshal PLI for {}: {}",
                                                    stream_id_for_rtcp, e
                                                );
                                                continue;
                                            }
                                        }
                                    }
                                    RtcpMessage::FullIntraRequest => {
                                        let fir = build_fir_packet(ssrc, fir_seq.next(ssrc));
                                        match fir.marshal() {
                                            Ok(buf) => buf.to_vec(),
                                            Err(e) => {
                                                debug!(
                                                    "Failed to marshal FIR for {}: {}",
                                                    stream_id_for_rtcp, e
                                                );
                                                continue;
                                            }
                                        }
                                    }
                                    _ => continue,
                                };
                                if tx.send((rtcp_channel, packet)).await.is_err() {
                                    debug!("RTCP feedback channel closed for {}", stream_id_for_rtcp);
                                    break;
                                }
                                keyframe_throttle.record_sent(ssrc, now);
                            }
                        }
                    }
                });

                let manager = self.manager.clone();
                let stream_ready = self.stream_ready.clone();
                tokio::spawn(async move {
                    while let Some((channel, data)) = rx.recv().await {
                        let Some(&kind) = channel_to_kind.get(&channel) else {
                            continue;
                        };

                        if channel % 2 != 0 {
                            // RTCP from the push client. The push client is the
                            // publisher, so do not echo its own keyframe requests
                            // back to itself.
                            continue;
                        }

                        let result = match kind {
                            RtpCodecKind::Video => forward.inject_video_rtp(&data).await,
                            RtpCodecKind::Audio => forward.inject_audio_rtp(&data).await,
                            _ => continue,
                        };
                        if let Err(e) = result {
                            trace!(
                                "Failed to inject {:?} RTP for stream {}: {:?}",
                                kind, stream_id, e
                            );
                        }
                    }
                    info!("RTSP push forward stopped for {}", stream_id);
                    push_cancel.cancel();
                    if let Err(e) = manager.teardown_stream(&stream_id).await {
                        debug!(
                            "Failed to delete stream {} on push disconnect: {}",
                            stream_id, e
                        );
                    }
                    let mut map = stream_ready.write().await;
                    map.remove(&stream_id);
                });
            }
            rtsp::SessionMode::Pull => {
                let (tx, mut rtcp_rx) = match endpoint {
                    rtsp::SessionEndpoint::Pull(tx, rtcp_rx) => (tx, rtcp_rx),
                    _ => return Err(anyhow!("Expected pull endpoint")),
                };

                let pull_cancel = cancel.child_token();
                let manager = self.manager.clone();
                let stream_ready = self.stream_ready.clone();
                let rtcp_manager = self.manager.clone();
                let rtcp_stream_id = stream_id.clone();
                let rtcp_cancel = pull_cancel.child_token();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = rtcp_cancel.cancelled() => break,
                            maybe_rtcp = rtcp_rx.recv() => {
                                let Some((_, data)) = maybe_rtcp else {
                                    break;
                                };
                                forward_rtcp_to_publish(&rtcp_manager, &rtcp_stream_id, &data).await;
                            }
                        }
                    }
                });

                // A pull client taps tracks directly (no subscribe
                // session): register it as a virtual subscriber so it shows
                // up in the API and keeps the on-demand sources alive.
                #[cfg(feature = "source")]
                {
                    let manager = self.manager.clone();
                    let stream_id = stream_id.clone();
                    let detach_cancel = pull_cancel.clone();
                    let pull_id = format!(
                        "virtual-rtsp-pull-{}",
                        PULL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    );
                    let virtual_stats = manager
                        .add_virtual_subscriber(&stream_id, pull_id.clone())
                        .await;
                    // The safety-net timer may have stopped the source
                    // between DESCRIBE and PLAY (or this client never sent
                    // DESCRIBE): make sure the on-demand source is running
                    // before tapping its tracks.
                    if let Err(e) = manager.ensure_on_demand_source(&stream_id).await {
                        manager
                            .remove_virtual_subscriber(&stream_id, &pull_id, &virtual_stats)
                            .await;
                        return Err(anyhow!("on-demand source not ready: {e:?}"));
                    }
                    tokio::spawn(async move {
                        detach_cancel.cancelled().await;
                        manager
                            .remove_virtual_subscriber(&stream_id, &pull_id, &virtual_stats)
                            .await;
                    });
                }

                tokio::spawn(async move {
                    let forward = match wait_for_forward(&manager, &stream_ready, &stream_id).await
                    {
                        Ok(f) => f,
                        Err(e) => {
                            error!("RTSP pull forward failed for {}: {}", stream_id, e);
                            return;
                        }
                    };
                    let tracks = match wait_for_tracks(&forward).await {
                        Ok(t) => t,
                        Err(e) => {
                            error!("RTSP pull no tracks for {}: {}", stream_id, e);
                            return;
                        }
                    };

                    // Use the negotiated TCP interleaved channels when available;
                    // fall back to the fixed UDP channel map (video=0/1, audio=2/3).
                    let channel_for = |kind| match kind {
                        RtpCodecKind::Video => media_info
                            .video_transport
                            .as_ref()
                            .and_then(|t| t.tcp_channels())
                            .unwrap_or((udp_route::VIDEO_RTP, udp_route::VIDEO_RTCP)),
                        RtpCodecKind::Audio => media_info
                            .audio_transport
                            .as_ref()
                            .and_then(|t| t.tcp_channels())
                            .unwrap_or((udp_route::AUDIO_RTP, udp_route::AUDIO_RTCP)),
                        _ => (udp_route::VIDEO_RTP, udp_route::VIDEO_RTCP),
                    };

                    for track in tracks {
                        let (rtp_channel, rtcp_channel) = channel_for(track.kind());

                        // RTP forward. Outgoing packets are re-stamped with
                        // the payload type the pull SDP advertises for this
                        // track — the publisher's own PT (e.g. the static 9
                        // of G722) does not necessarily match it.
                        let payload_type = track.codec().sdp_payload_type();
                        let tx_clone = tx.clone();
                        let mut packet_rx = track.subscribe();
                        let task_cancel = pull_cancel.child_token();
                        tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    _ = task_cancel.cancelled() => break,
                                    result = packet_rx.recv() => {
                                        let packet = match result {
                                            Ok(p) => p,
                                            Err(_) => break,
                                        };
                                        let mut packet = (*packet).clone();
                                        packet.header.payload_type = payload_type;
                                        let mut buf = vec![0u8; packet.marshal_size()];
                                        if Marshal::marshal_to(&packet, &mut buf).is_err() {
                                            continue;
                                        }
                                        if tx_clone.send((rtp_channel, buf)).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        });

                        // RTCP sender reports.
                        let tx_clone = tx.clone();
                        let track = track.clone();
                        let task_cancel = pull_cancel.child_token();
                        tokio::spawn(async move {
                            let mut interval = tokio::time::interval(Duration::from_secs(5));
                            loop {
                                tokio::select! {
                                    _ = task_cancel.cancelled() => break,
                                    _ = interval.tick() => {
                                        // RTSP forwarding keeps the publish
                                        // track's SSRC on the wire, so the SR
                                        // uses the track's own SSRC here.
                                        if let Some(packet) =
                                            track.generate_sender_report(track.publish_ssrc())
                                        {
                                            match packet.marshal() {
                                                Ok(buf) => {
                                                    if tx_clone
                                                        .send((rtcp_channel, buf.to_vec()))
                                                        .await
                                                        .is_err()
                                                    {
                                                        break;
                                                    }
                                                }
                                                Err(e) => {
                                                    debug!("Failed to marshal sender report: {}", e);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        });
                    }
                });
            }
            rtsp::SessionMode::Mixed => return Err(anyhow!("session mode must be resolved")),
        }

        Ok(())
    }

    async fn on_rtcp(&self, path: String, data: Vec<u8>) -> Result<()> {
        let stream_id = stream_id_from_path(path);
        forward_rtcp_to_publish(&self.manager, &stream_id, &data).await;
        Ok(())
    }
}

fn stream_id_from_path(path: String) -> String {
    if path.is_empty() {
        DEFAULT_STREAM.to_string()
    } else {
        path
    }
}

/// Build a map from interleaved channel number to codec kind using the
/// negotiated transport. TCP channels come from the SETUP response; UDP falls
/// back to the fixed channel map (video=0/1, audio=2/3).
fn build_channel_kind_map(media_info: &rtsp::MediaInfo) -> HashMap<u8, RtpCodecKind> {
    let mut map = HashMap::new();

    if let Some(ref transport) = media_info.video_transport {
        let (rtp, rtcp) = transport
            .tcp_channels()
            .unwrap_or((udp_route::VIDEO_RTP, udp_route::VIDEO_RTCP));
        map.insert(rtp, RtpCodecKind::Video);
        map.insert(rtcp, RtpCodecKind::Video);
    }

    if let Some(ref transport) = media_info.audio_transport {
        let (rtp, rtcp) = transport
            .tcp_channels()
            .unwrap_or((udp_route::AUDIO_RTP, udp_route::AUDIO_RTCP));
        map.insert(rtp, RtpCodecKind::Audio);
        map.insert(rtcp, RtpCodecKind::Audio);
    }

    map
}

/// Parse incoming RTCP from a pull client and forward PLI/FIR to the publisher
/// when the SSRC matches the current video track.
async fn forward_rtcp_to_publish(manager: &Manager, stream_id: &str, data: &[u8]) {
    let mut reader = data;
    let packets = match rtc_rtcp::packet::unmarshal(&mut reader) {
        Ok(packets) => packets,
        Err(e) => {
            debug!("Failed to parse RTCP for stream {}: {}", stream_id, e);
            return;
        }
    };

    let Some(forward) = manager.get_forward(stream_id).await else {
        return;
    };

    for packet in packets {
        let any = packet.as_any();
        let (msg, target_ssrcs) = if let Some(pli) = any.downcast_ref::<PictureLossIndication>() {
            (RtcpMessage::PictureLossIndication, vec![pli.media_ssrc])
        } else if let Some(fir) = any.downcast_ref::<FullIntraRequest>() {
            (RtcpMessage::FullIntraRequest, fir_target_ssrcs(fir))
        } else {
            continue;
        };

        // Collect video track references while holding the read lock, then
        // release before awaiting source_ssrc() so writers on publish_tracks
        // (e.g. codec renegotiation) are not starved.
        let video_tracks: Vec<_> = {
            let tracks = forward.internal.publish_tracks.read().await;
            tracks
                .iter()
                .filter(|t| t.kind() == RtpCodecKind::Video)
                .cloned()
                .collect()
        };
        for media_ssrc in target_ssrcs {
            let mut matches = false;
            for t in &video_tracks {
                if t.source_ssrc().await == media_ssrc {
                    matches = true;
                    break;
                }
            }

            if matches {
                let _ = forward
                    .internal
                    .publish_rtcp_channel
                    .send((msg, media_ssrc));
                debug!(
                    "Forwarded RTCP keyframe request {:?} for stream {} ssrc {}",
                    msg, stream_id, media_ssrc
                );
            }
        }
    }
}

impl RtspHandler {
    async fn notify_stream_ready(&self, stream_id: &str) {
        let map = self.stream_ready.read().await;
        if let Some(tx) = map.get(stream_id) {
            let _ = tx.send(());
        }
    }
}

async fn wait_for_forward(
    manager: &Manager,
    stream_ready: &Arc<RwLock<HashMap<String, broadcast::Sender<()>>>>,
    stream_id: &str,
) -> Result<crate::forward::PeerForward> {
    if let Some(forward) = manager.get_forward(stream_id).await {
        return Ok(forward);
    }

    let (tx, mut rx) = {
        let mut map = stream_ready.write().await;
        if let Some(forward) = manager.get_forward(stream_id).await {
            return Ok(forward);
        }
        let tx = map
            .entry(stream_id.to_string())
            .or_insert_with(|| broadcast::channel(1).0)
            .clone();
        let rx = tx.subscribe();
        (tx, rx)
    };

    if let Some(forward) = manager.get_forward(stream_id).await {
        return Ok(forward);
    }

    let wait_result = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await;

    match wait_result {
        Err(_elapsed) => {
            // Timed out waiting for a publisher. Drop our receiver first so
            // receiver_count() accurately reflects the remaining waiters.
            drop(rx);
            let mut map = stream_ready.write().await;
            if tx.receiver_count() == 0 && manager.get_forward(stream_id).await.is_none() {
                map.remove(stream_id);
            }
            return Err(anyhow!("Timeout waiting for forward {}", stream_id));
        }
        Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
            // The broadcast channel cycled past unread messages (e.g. a
            // re-announce overwrote the notification). The forward was
            // already created before the notification was sent, so if it
            // still exists we can return it directly.
            drop(rx);
            let mut map = stream_ready.write().await;
            if tx.receiver_count() == 0 && manager.get_forward(stream_id).await.is_none() {
                map.remove(stream_id);
            }
            drop(map);
            if let Some(forward) = manager.get_forward(stream_id).await {
                return Ok(forward);
            }
            return Err(anyhow!(
                "Stream ready notification lagged for {}",
                stream_id
            ));
        }
        // RecvError::Closed is technically unreachable here because `tx`
        // stays alive in scope.  Kept as a defensive branch in case a
        // future refactor introduces an early drop of the broadcast sender.
        Ok(Err(_)) => {
            return Err(anyhow!("Stream ready channel closed for {}", stream_id));
        }
        Ok(Ok(())) => {}
    }

    // The forward is now available. Remove the coordination entry so it does
    // not linger for the lifetime of the stream; new pull clients will find
    // the forward directly via manager.get_forward().
    {
        let mut map = stream_ready.write().await;
        map.remove(stream_id);
    }

    manager
        .get_forward(stream_id)
        .await
        .ok_or_else(|| anyhow!("Forward {} disappeared", stream_id))
}

async fn wait_for_tracks(forward: &crate::forward::PeerForward) -> Result<Vec<PublishTrackRemote>> {
    let mut rx = forward.subscribe_tracks_change();

    loop {
        {
            let tracks = forward.internal.publish_tracks.read().await;
            if !tracks.is_empty() {
                return Ok(tracks.clone());
            }
        }

        tokio::select! {
            _ = rx.recv() => continue,
            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                return Err(anyhow!("Timeout waiting for publish tracks"));
            }
        }
    }
}

fn build_sdp_from_tracks(tracks: &[PublishTrackRemote]) -> Result<String> {
    let mut lines = vec![
        "v=0".to_string(),
        "o=- 0 0 IN IP4 127.0.0.1".to_string(),
        "s=liveion".to_string(),
        "t=0 0".to_string(),
    ];

    for track in tracks {
        let codec = track.codec();
        let pt = codec.sdp_payload_type();
        let (media, clock_rate, channels) = match codec.codec.as_str() {
            "h264" | "h265" | "hevc" | "vp8" | "vp9" | "av1" => ("video", codec.clock_rate, None),
            "opus" | "g722" | "pcma" | "pcmu" => {
                // 0 means the negotiated rtpmap carried no channel count
                // (conventional for G.711/G.722): omit the parameter rather
                // than emit an invalid `/0`.
                (
                    "audio",
                    codec.clock_rate,
                    Some(codec.channels as u8).filter(|ch| *ch > 0),
                )
            }
            _ => continue,
        };

        lines.push(format!("m={} 0 RTP/AVP {}", media, pt));
        if let Some(ch) = channels {
            lines.push(format!(
                "a=rtpmap:{} {}/{}/{}",
                pt,
                codec.codec.to_uppercase(),
                clock_rate,
                ch
            ));
        } else {
            lines.push(format!(
                "a=rtpmap:{} {}/{}",
                pt,
                codec.codec.to_uppercase(),
                clock_rate
            ));
        }
        if !codec.fmtp.is_empty() {
            lines.push(format!("a=fmtp:{} {}", pt, codec.fmtp));
        }
        let control_id = match track.kind() {
            RtpCodecKind::Video => "video",
            RtpCodecKind::Audio => "audio",
            _ => continue,
        };
        lines.push(format!("a=control:{control_id}"));
    }

    Ok(lines.join("\r\n") + "\r\n")
}

fn format_bind_addr(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) => format!("{}:{}", v4.ip(), v4.port()),
        SocketAddr::V6(v6) => format!("[{}]:{}", v6.ip(), v6.port()),
    }
}

pub(crate) fn video_codec_to_rtc(codec: &rtsp::VideoCodecParams) -> RTCRtpCodecParameters {
    crate::rtsp_codec::video_codec_to_rtc(codec)
}

fn audio_codec_to_rtc(codec: &rtsp::AudioCodecParams) -> RTCRtpCodecParameters {
    let mime_type = format!("audio/{}", codec.codec.to_uppercase());

    RTCRtpCodecParameters::default()
        .with_rtp_codec(
            RTCRtpCodec::default()
                .with_mime_type(mime_type)
                .with_clock_rate(codec.clock_rate)
                .with_channels(codec.channels)
                .with_sdp_fmtp_line(if codec.codec.to_lowercase() == "opus" {
                    "minptime=10;useinbandfec=1".to_string()
                } else {
                    String::new()
                })
                .with_rtcp_feedback(vec![]),
        )
        .with_payload_type(codec.payload_type)
}
