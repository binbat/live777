use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use anyhow::{Result, anyhow};
use libwish::Client;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtc::shared::marshal::{Marshal, MarshalSize};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use webrtc::data_channel::DataChannel;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceConnectionState, RTCIceGatheringState, RTCIceServer,
    RTCPeerConnectionState, RTCSessionDescription, Registry,
};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};

use crate::datachannel::{
    CableRouter, DEFAULT_CABLE_LABEL, run_cable_send_dispatch, run_data_channel_loop,
};
use crate::utils;
use crate::utils::stats::RtcpStats;

use super::rtcp_forward;

/// One-way-delay (OWD) tracker for a received track.
///
/// The sender's RTCP Sender Report carries an (NTP wall clock, RTP timestamp)
/// pair; mapping each RTP packet through it yields the packet's send wall
/// time, so `now - send_time` is the encoder→SFU→receiver one-way delay.
/// Both ends must be NTP-synced (LAN ≈ ±1–2 ms).
struct OwdTracker {
    kind: RtpCodecKind,
    clock_rate: u32,
    /// Latest SR mapping: (raw NTP timestamp, RTP timestamp).
    sr: Option<(u64, u32)>,
    ema: Option<f64>,
    min: f64,
    max: f64,
    n: u64,
}

impl OwdTracker {
    fn new(kind: RtpCodecKind, clock_rate: u32) -> Self {
        Self {
            kind,
            clock_rate,
            sr: None,
            ema: None,
            min: f64::MAX,
            max: f64::MIN,
            n: 0,
        }
    }

    fn update_sr(&mut self, ntp_time: u64, rtp_time: u32) {
        self.sr = Some((ntp_time, rtp_time));
    }

    /// One-way delay in ms for a packet with RTP timestamp `rtp_ts` received
    /// at wall time `now_unix_secs`, or None without a usable SR mapping.
    fn owd_ms(&self, rtp_ts: u32, now_unix_secs: f64) -> Option<f64> {
        let (ntp_raw, sr_rtp) = self.sr?;
        // Wrap-aware delta from the SR reference timestamp.
        let mut d = rtp_ts as i64 - sr_rtp as i64;
        if d > (1i64 << 31) {
            d -= 1i64 << 32;
        } else if d < -(1i64 << 31) {
            d += 1i64 << 32;
        }
        if d < 0 {
            return None;
        }
        let sr_unix_secs = (ntp_raw >> 32) as f64
            + (ntp_raw & 0xffff_ffff) as f64 / 4_294_967_296.0
            - 2_208_988_800.0;
        let packet_wall = sr_unix_secs + d as f64 / f64::from(self.clock_rate);
        Some((now_unix_secs - packet_wall) * 1000.0)
    }

    /// Record one packet; logs an aggregate line every 120 packets.
    fn record(&mut self, rtp_ts: u32) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let Some(lat) = self.owd_ms(rtp_ts, now) else {
            return;
        };
        self.ema = Some(self.ema.map_or(lat, |e| 0.9 * e + 0.1 * lat));
        self.min = self.min.min(lat);
        self.max = self.max.max(lat);
        self.n += 1;
        if self.n % 120 == 1 && self.n > 1 {
            info!(
                "WHEP {} owd-latency: cur={:.1}ms ema={:.1}ms min={:.1}ms max={:.1}ms (n={})",
                self.kind,
                lat,
                self.ema.unwrap_or(lat),
                self.min,
                self.max,
                self.n
            );
        }
    }
}

/// Setup and media milestones reached by a WHEP client session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WhepSessionStage {
    PeerCreated = 1,
    SdpExchanged = 2,
    IceConnected = 3,
    FirstPacket = 4,
}

/// Monotonic setup/media progress shared with callers that need diagnostics.
#[derive(Debug, Clone, Default)]
pub struct WhepSessionProgress(Arc<AtomicU8>);

impl WhepSessionProgress {
    pub fn snapshot(&self) -> u8 {
        self.0.load(Ordering::Acquire)
    }

    pub fn reached_in(snapshot: u8, stage: WhepSessionStage) -> bool {
        snapshot >= stage as u8
    }

    pub fn reached(&self, stage: WhepSessionStage) -> bool {
        Self::reached_in(self.snapshot(), stage)
    }

    pub(crate) fn advance(&self, stage: WhepSessionStage) {
        self.0.fetch_max(stage as u8, Ordering::AcqRel);
    }
}

/// Connection-level options for an outgoing WHEP peer.
#[derive(Clone)]
pub struct WhepPeerOptions {
    /// ICE servers used for gathering the offer; an empty list means host
    /// candidates only. The upstream's own ice-servers from the WHEP
    /// response Link headers replace this list via `set_configuration` once
    /// the answer arrives.
    pub ice_servers: Vec<RTCIceServer>,
    /// Local UDP/TCP bind addresses ICE binds to. Empty falls back to
    /// auto-discovered interface UDP addresses (or `127.0.0.1:0` when none
    /// are available).
    pub ice_addrs: api::webrtc::IceClientAddrs,
    /// External 1:1 NAT IP mappings applied to candidates in the offer.
    pub ice_external_ips: Vec<String>,
    /// Candidate type emitted for `ice_external_ips` (`host` or `srflx`).
    pub ice_external_ip_type: api::webrtc::IceExternalIpType,
    /// Create the DataChannel joining the matching cable for bidirectional
    /// messaging. Pull-only consumers (e.g. the liveion WHEP source) should
    /// disable it.
    pub control_channel: bool,
    /// Label of the DataChannel this peer creates (when `control_channel`
    /// is on). Joins the matching cable on the server.
    pub cable_label: String,
    /// Bound offer/answer setup so a failed or timed-out POST can be cleaned
    /// up while the peer is still available.
    pub setup_timeout: Option<std::time::Duration>,
    /// Optional monotonic progress reporter used by load tests and probes.
    pub progress: Option<WhepSessionProgress>,
}

impl Default for WhepPeerOptions {
    fn default() -> Self {
        Self {
            ice_servers: Vec::new(),
            ice_addrs: api::webrtc::IceClientAddrs::default(),
            ice_external_ips: Vec::new(),
            ice_external_ip_type: api::webrtc::IceExternalIpType::default(),
            control_channel: true,
            cable_label: DEFAULT_CABLE_LABEL.to_string(),
            setup_timeout: None,
            progress: None,
        }
    }
}

/// Set up a WHEP client peer with `options`, POST the offer and apply the
/// answer; see [`WhepPeerOptions`] for the connection-level knobs.
#[allow(clippy::too_many_arguments)]
pub async fn setup_whep_peer(
    ct: CancellationToken,
    client: &mut Client,
    video_send: mpsc::Sender<Vec<u8>>,
    audio_send: mpsc::Sender<Vec<u8>>,
    codec_info: Arc<Mutex<rtsp::CodecInfo>>,
    options: WhepPeerOptions,
    state_tx: Option<watch::Sender<RTCPeerConnectionState>>,
    video_mime_tx: Option<watch::Sender<Option<String>>>,
) -> Result<(
    Arc<dyn PeerConnection>,
    RTCSessionDescription,
    Arc<RtcpStats>,
    mpsc::UnboundedReceiver<Vec<u8>>,
    mpsc::UnboundedSender<Vec<u8>>,
)> {
    let gather_complete = Arc::new(Notify::new());
    let (dc_recv_tx, dc_recv_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (dc_send_tx, dc_send_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let cable = if options.control_channel {
        let router = CableRouter::new();
        run_cable_send_dispatch(dc_send_rx, router.clone(), "whepfrom");
        Some((dc_recv_tx, router))
    } else {
        None
    };

    let setup_timeout = options.setup_timeout;
    let progress = options.progress.clone();
    let reader_ct = ct.child_token();
    let setup_complete = Arc::new(AtomicBool::new(false));
    let peer = create_peer(
        ct.clone(),
        reader_ct.clone(),
        setup_complete.clone(),
        video_send,
        audio_send,
        codec_info.clone(),
        options,
        gather_complete.clone(),
        cable,
        state_tx,
        video_mime_tx,
    )
    .await?;
    if let Some(progress) = &progress {
        progress.advance(WhepSessionStage::PeerCreated);
    }

    let answer = tokio::select! {
        answer = async {
            if let Some(timeout) = setup_timeout {
                tokio::time::timeout(
                    timeout,
                    utils::webrtc::setup_connection(peer.clone(), client, gather_complete),
                )
                .await
                .map_err(|_| anyhow!("timed out setting up WHEP peer after {timeout:?}"))??;
            } else {
                utils::webrtc::setup_connection(peer.clone(), client, gather_complete).await?;
            }

            peer.remote_description()
                .await
                .ok_or_else(|| anyhow!("No remote description"))
        } => answer,
        _ = ct.cancelled() => Err(anyhow!("WHEP peer setup cancelled")),
    };
    let answer = match answer {
        Ok(answer) => {
            setup_complete.store(true, Ordering::Release);
            if let Some(progress) = &progress {
                progress.advance(WhepSessionStage::SdpExchanged);
            }
            answer
        }
        Err(error) => {
            if !ct.is_cancelled() {
                tracing::error!("WHEP peer setup failed: {error:#}");
            }
            reader_ct.cancel();
            crate::utils::shutdown::graceful_shutdown("WHEP", client, peer).await;
            return Err(error);
        }
    };

    let stats = Arc::new(RtcpStats::new());

    Ok((peer, answer, stats, dc_recv_rx, dc_send_tx))
}

/// Forward RTCP feedback (e.g. PLI from downstream subscribers) to the
/// remote track of a WHEP peer, so it reaches the upstream publisher.
///
/// `data` is a marshalled RTCP packet buffer as received from the RTP side;
/// packets without a destination SSRC, or whose destination matches no
/// remote track, are dropped.
pub async fn forward_rtcp_to_peer(data: &[u8], peer: &Arc<dyn PeerConnection>) {
    let mut cursor = Cursor::new(data);
    match rtc_rtcp::packet::unmarshal(&mut cursor) {
        Ok(packets) => {
            for packet in packets {
                crate::whip::log_rtcp_feedback_packet("WHEP peer RTCP", packet.as_ref());
                forward_rtcp_packet_to_peer(packet, peer).await;
            }
        }
        Err(e) => {
            warn!("Failed to parse RTCP: {}", e);
        }
    }
}

async fn forward_rtcp_packet_to_peer(
    packet: Box<dyn rtc_rtcp::packet::Packet + Send + Sync>,
    peer: &Arc<dyn PeerConnection>,
) {
    let destination_ssrcs = packet.destination_ssrc();
    if destination_ssrcs.is_empty() {
        debug!("Dropping RTCP packet without destination SSRC");
        return;
    }

    let receivers = peer.get_receivers().await;
    let mut target_track = None;
    for receiver in receivers {
        let track = receiver.track().await;
        let track_ssrcs = track.ssrcs().await;
        if destination_ssrcs
            .iter()
            .any(|destination| track_ssrcs.contains(destination))
        {
            target_track = Some(track);
            break;
        }
    }

    let Some(track) = target_track else {
        warn!(
            "Dropping RTCP packet for unknown WHEP destination SSRC(s): {:?}",
            destination_ssrcs
        );
        return;
    };

    if let Err(error) = track.write_rtcp(vec![packet]).await {
        warn!("Failed to forward RTCP packet to WHEP track: {}", error);
    }
}

#[derive(Clone)]
struct WhepTrackHandler {
    ct: CancellationToken,
    reader_ct: CancellationToken,
    setup_complete: Arc<AtomicBool>,
    gather_complete: Arc<Notify>,
    video_send: Option<mpsc::Sender<Vec<u8>>>,
    audio_send: Option<mpsc::Sender<Vec<u8>>>,
    codec_info: Arc<Mutex<rtsp::CodecInfo>>,
    state_tx: Option<watch::Sender<RTCPeerConnectionState>>,
    video_mime_tx: Option<watch::Sender<Option<String>>>,
    /// Cumulative count of dropped video RTP packets due to a full channel.
    video_drop_count: Arc<AtomicU64>,
    /// Cumulative count of dropped audio RTP packets due to a full channel.
    audio_drop_count: Arc<AtomicU64>,
    /// Cable plumbing (present when `control_channel` is on): accepted
    /// server-created cable channels are bridged like the self-created one.
    cable: Option<(mpsc::UnboundedSender<Vec<u8>>, CableRouter)>,
    progress: Option<WhepSessionProgress>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for WhepTrackHandler {
    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        if matches!(
            state,
            RTCIceConnectionState::Connected | RTCIceConnectionState::Completed
        ) && let Some(progress) = &self.progress
        {
            progress.advance(WhepSessionStage::IceConnected);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        info!("WHEP connection state changed: {}", state);
        if state == RTCPeerConnectionState::Connected
            && let Some(progress) = &self.progress
        {
            progress.advance(WhepSessionStage::IceConnected);
        }
        if let Some(tx) = &self.state_tx {
            let _ = tx.send(state);
        }
        match state {
            RTCPeerConnectionState::Failed => {
                self.reader_ct.cancel();
                if self.setup_complete.load(Ordering::Acquire) {
                    self.ct.cancel();
                }
                warn!("WHEP connection closed due to failure");
            }
            RTCPeerConnectionState::Closed => {
                self.reader_ct.cancel();
                if self.setup_complete.load(Ordering::Acquire) {
                    self.ct.cancel();
                }
                info!("WHEP connection closed normally");
            }
            _ => debug!("WHEP connection state: {}", state),
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let kind = track.kind().await;
        let ssrcs = track.ssrcs().await;
        let track_id = track.track_id().await;
        info!(
            "WHEP on_track: kind={}, ssrcs={:?}, id={}",
            kind, ssrcs, track_id
        );

        // Report the negotiated mime type as soon as the track is known so
        // callers (e.g. the rsmpeg probe) can select a decoder without waiting
        // for the first RTP packet. Do NOT populate codec_info here: the
        // payload type is not known until the first RTP packet arrives, and
        // using 0 would cause SDP filtering to discard all payload formats and
        // produce an invalid "m=video 9 RTP/AVP" line.
        let first_ssrc = ssrcs.first().copied().unwrap_or(0);
        let on_track_codec = track.codec(first_ssrc).await;
        if let Some(codec) = &on_track_codec {
            debug!(
                "WHEP on_track codec: kind={}, mime={}",
                kind, codec.mime_type
            );
            if kind == RtpCodecKind::Video
                && let Some(tx) = &self.video_mime_tx
            {
                let _ = tx.send(Some(codec.mime_type.clone()));
            }
        }

        // Select the appropriate sender channel
        let sender = match kind {
            RtpCodecKind::Video => self.video_send.clone(),
            RtpCodecKind::Audio => self.audio_send.clone(),
            _ => None,
        };

        if let Some(sender) = sender {
            let track_clone = track.clone();
            let codec_info = self.codec_info.clone();
            let video_mime_tx = self.video_mime_tx.clone();
            let drop_count = match kind {
                RtpCodecKind::Video => self.video_drop_count.clone(),
                RtpCodecKind::Audio => self.audio_drop_count.clone(),
                _ => unreachable!("sender is only Some for video/audio"),
            };
            let on_track_codec = on_track_codec.clone();
            let ct = self.reader_ct.clone();
            let progress = self.progress.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1500];
                let mut first_packet = true;
                let mut first_packet_forwarded = false;
                let mut owd = OwdTracker::new(
                    kind,
                    on_track_codec
                        .as_ref()
                        .map(|c| c.clock_rate)
                        .unwrap_or(90000),
                );
                loop {
                    tokio::select! {
                        event = track_clone.poll() => {
                            match event {
                                Some(TrackRemoteEvent::OnRtpPacket(rtp_packet)) => {
                                    owd.record(rtp_packet.header.timestamp);
                                    if first_packet {
                                        let first_packet_codec = track_clone
                                            .codec(rtp_packet.header.ssrc)
                                            .await
                                            .or(on_track_codec.clone());
                                        if let Some(codec) = first_packet_codec {
                                            let codec_params =
                                                rtc::rtp_transceiver::rtp_sender::RTCRtpCodecParameters::default()
                                                    .with_rtp_codec(codec.clone())
                                                    .with_payload_type(rtp_packet.header.payload_type);
                                            let mut info = codec_info.lock().await;
                                            match kind {
                                                RtpCodecKind::Video => {
                                                    info.video_codec = Some(codec_params.clone());
                                                    // Only report the MIME type from the first
                                                    // packet if on_track did not already provide
                                                    // it, avoiding duplicate watch-channel updates.
                                                    if on_track_codec.is_none() && let Some(tx) = &video_mime_tx {
                                                        let _ = tx.send(Some(codec.mime_type.clone()));
                                                    }
                                                }
                                                RtpCodecKind::Audio => {
                                                    info.audio_codec = Some(codec_params);
                                                }
                                                _ => {}
                                            }
                                        }
                                        first_packet = false;
                                    }
                                    let size = rtp_packet.marshal_size();
                                    if size > buf.len() {
                                        warn!("WHEP: RTP packet too large ({} bytes)", size);
                                        continue;
                                    }
                                    if let Err(e) = rtp_packet.marshal_to(&mut buf[..size]) {
                                        warn!("WHEP: Failed to marshal RTP packet: {}", e);
                                        continue;
                                    }
                                    match sender.try_send(buf[..size].to_vec()) {
                                        Ok(()) => {
                                            if !first_packet_forwarded {
                                                first_packet_forwarded = true;
                                                if let Some(progress) = &progress {
                                                    progress.advance(WhepSessionStage::FirstPacket);
                                                }
                                            }
                                        }
                                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                            // Decoder cannot keep up; drop the packet to
                                            // avoid unbounded memory growth.
                                            let dropped = drop_count.fetch_add(1, Ordering::Relaxed) + 1;
                                            if dropped <= 10 || dropped % 100 == 0 {
                                                warn!(
                                                    "WHEP: {} channel full, dropping packet (total dropped {})",
                                                    kind, dropped
                                                );
                                            } else {
                                                debug!(
                                                    "WHEP: {} channel full, dropping packet (total dropped {})",
                                                    kind, dropped
                                                );
                                            }
                                        }
                                        Err(_) => {
                                            debug!("WHEP: {} channel receiver dropped, stopping", kind);
                                            break;
                                        }
                                    }
                                }
                                Some(TrackRemoteEvent::OnEnded) => {
                                    info!("WHEP: {} track ended", kind);
                                    break;
                                }
                                Some(TrackRemoteEvent::OnRtcpPacket(packets)) => {
                                    for pkt in &packets {
                                        if let Some(sr) = pkt
                                            .as_any()
                                            .downcast_ref::<rtc_rtcp::sender_report::SenderReport>(
                                        ) {
                                            debug!(
                                                "WHEP: RTCP SR for {} ssrc={} ntp={:#x} rtp={}",
                                                kind, sr.ssrc, sr.ntp_time, sr.rtp_time
                                            );
                                            owd.update_sr(sr.ntp_time, sr.rtp_time);
                                        }
                                    }
                                }
                                None => {
                                    debug!("WHEP: {} track poll returned None", kind);
                                    break;
                                }
                                _ => {}
                            }
                        }
                        _ = ct.cancelled() => {
                            info!("WHEP: {} RTP reader cancelled", kind);
                            break;
                        }
                    }
                }
                info!("WHEP: {} RTP reader stopped", kind);
            });
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            info!("WHEP ICE gathering complete");
            self.gather_complete.notify_one();
        }
    }

    /// Server-created cable channels arrive here; bridge them like the
    /// self-created control channel (which the server closes when it owns
    /// the cable).
    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let Some((tx, router)) = &self.cable else {
            debug!("WHEP: ignoring unexpected inbound data channel");
            return;
        };
        let label = dc.label().await.unwrap_or_default();
        info!("WHEP: accepted data channel '{}'", label);
        run_data_channel_loop(dc, tx.clone(), router.clone(), "whepfrom");
    }
}

#[allow(clippy::too_many_arguments)]
async fn create_peer(
    ct: CancellationToken,
    reader_ct: CancellationToken,
    setup_complete: Arc<AtomicBool>,
    video_send: mpsc::Sender<Vec<u8>>,
    audio_send: mpsc::Sender<Vec<u8>>,
    codec_info: Arc<Mutex<rtsp::CodecInfo>>,
    options: WhepPeerOptions,
    gather_complete: Arc<Notify>,
    cable: Option<(mpsc::UnboundedSender<Vec<u8>>, CableRouter)>,
    state_tx: Option<watch::Sender<RTCPeerConnectionState>>,
    video_mime_tx: Option<watch::Sender<Option<String>>>,
) -> Result<Arc<dyn PeerConnection>> {
    let mut media_engine = MediaEngine::default();
    media_engine.register_default_codecs()?;

    let handler: Arc<dyn PeerConnectionEventHandler> = Arc::new(WhepTrackHandler {
        ct,
        reader_ct,
        setup_complete,
        gather_complete,
        video_send: Some(video_send),
        audio_send: Some(audio_send),
        codec_info,
        state_tx,
        video_mime_tx,
        video_drop_count: Arc::new(AtomicU64::new(0)),
        audio_drop_count: Arc::new(AtomicU64::new(0)),
        cable: cable.clone(),
        progress: options.progress.clone(),
    });

    let config = RTCConfigurationBuilder::new()
        .with_ice_servers(options.ice_servers.clone())
        .build();

    // The default interceptor chain terminates inbound RTCP unless an
    // interceptor marks it `DeliverToApplication`, so TrackRemote would never
    // surface OnRtcpPacket. Register the marker wire-most so Sender Reports
    // reach the track readers for one-way-delay measurement.
    let registry = Registry::new();
    let registry = registry.with(
        rtc::interceptor::Slot::Wire.app_side(1),
        rtcp_forward::RtcpForwarder::new(),
    );

    // Caller-provided ICE addrs win; otherwise fall back to auto-discovered
    // interface UDP addresses (or `127.0.0.1:0` when none are available).
    let ice_addrs = if options.ice_addrs.is_empty() {
        utils::webrtc::default_ice_addrs()
    } else {
        options.ice_addrs
    };

    let builder = PeerConnectionBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .with_setting_engine(utils::webrtc::setting_engine_for_ice_with_nat(
            &ice_addrs,
            &options.ice_external_ips,
            options.ice_external_ip_type,
        ))
        .with_handler(handler)
        .with_configuration(config);

    let peer: Arc<dyn PeerConnection> = Arc::new(
        utils::webrtc::apply_ice_addrs(builder, &ice_addrs)
            .build()
            .await
            .map_err(|error| anyhow!(format!("{:?}: {}", error, error)))?,
    );

    if let Some((dc_recv_tx, router)) = &cable {
        // Create DataChannel to participate in liveion's WHEP group
        let dc = peer
            .create_data_channel(&options.cable_label, None)
            .await
            .map_err(|e| anyhow!("create_data_channel failed: {:?}", e))?;

        // Start the data channel polling loop
        run_data_channel_loop(dc, dc_recv_tx.clone(), router.clone(), "whepfrom");
    }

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
    .map_err(|error| anyhow!(format!("{:?}: {}", error, error)))?;

    peer.add_transceiver_from_kind(
        RtpCodecKind::Audio,
        Some(
            RTCRtpTransceiverInit::default()
                .with_direction(RTCRtpTransceiverDirection::Recvonly)
                .with_streams(vec![])
                .with_send_encodings(vec![]),
        ),
    )
    .await
    .map_err(|error| anyhow!(format!("{:?}: {}", error, error)))?;

    Ok(peer)
}

#[cfg(test)]
mod tests {
    use super::*;

    // NTP timestamp for unix time 1_700_000_000.25s (seconds << 32 | fraction)
    fn ntp(unix_secs: f64) -> u64 {
        let ntp_secs = unix_secs + 2_208_988_800.0;
        let secs = ntp_secs as u64;
        let frac = ((ntp_secs - secs as f64) * 4_294_967_296.0) as u64;
        (secs << 32) | frac
    }

    #[test]
    fn owd_without_sr_is_none() {
        let tracker = OwdTracker::new(RtpCodecKind::Video, 90000);
        assert_eq!(tracker.owd_ms(12345, 1_700_000_000.0), None);
    }

    #[test]
    fn owd_maps_rtp_delta_to_wall_clock() {
        let mut tracker = OwdTracker::new(RtpCodecKind::Video, 90000);
        // SR: wall 1_700_000_000.00 <-> rtp 900_000
        tracker.update_sr(ntp(1_700_000_000.0), 900_000);
        // Packet 900 ticks (10ms) later, received 25ms after that wall time.
        let lat = tracker
            .owd_ms(900_900, 1_700_000_000.035)
            .expect("usable mapping");
        assert!((lat - 25.0).abs() < 1.0, "lat={lat}");
    }

    #[test]
    fn owd_handles_rtp_timestamp_wrap() {
        let mut tracker = OwdTracker::new(RtpCodecKind::Video, 90000);
        // SR reference near the u32 wrap point.
        tracker.update_sr(ntp(1_700_000_000.0), u32::MAX - 44);
        // Packet 90 ticks (1ms) after the SR point, across the wrap.
        let lat = tracker
            .owd_ms(45, 1_700_000_000.011)
            .expect("wrapped mapping");
        assert!((lat - 10.0).abs() < 1.0, "lat={lat}");
    }

    #[test]
    fn owd_rejects_packets_older_than_sr() {
        let mut tracker = OwdTracker::new(RtpCodecKind::Video, 90000);
        tracker.update_sr(ntp(1_700_000_000.0), 900_000);
        assert_eq!(tracker.owd_ms(899_000, 1_700_000_000.0), None);
    }

    #[test]
    fn session_progress_is_monotonic() {
        let progress = WhepSessionProgress::default();
        assert!(!progress.reached(WhepSessionStage::PeerCreated));

        progress.advance(WhepSessionStage::IceConnected);
        progress.advance(WhepSessionStage::SdpExchanged);

        assert!(progress.reached(WhepSessionStage::PeerCreated));
        assert!(progress.reached(WhepSessionStage::SdpExchanged));
        assert!(progress.reached(WhepSessionStage::IceConnected));
        assert!(!progress.reached(WhepSessionStage::FirstPacket));
    }
}
