use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use auth::AuthPrincipal;
use chrono::Utc;
use rtc::rtp_transceiver::PayloadType;
use rtc::rtp_transceiver::rtp_sender::{RTCRtpCodec, RtpCodecKind};
use rtc::shared::marshal::MarshalSize;
use tokio::sync::{RwLock, broadcast, watch};
use tokio::time::{Duration, Instant, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use webrtc::data_channel::DataChannel;
use webrtc::media_stream::track_local::{TrackLocal, TrackLocalEvent};
use webrtc::peer_connection::{PeerConnection, RTCPeerConnectionState};
use webrtc::rtp_transceiver::RtpSender;

use crate::error::AppError;
use crate::forward::message::SessionInfo;
use crate::forward::rtcp::{
    self, RtcpMessage, SUBSCRIBER_KEYFRAME_RELAY_INTERVAL, SubscriberKeyframeThrottle,
};
use crate::forward::stats::MediaStats;
use crate::new_broadcast_channel;
use crate::{constant, result::Result};

use super::media::MediaInfo;
use super::message::CascadeInfo;
use super::track::ForwardData;
use super::track::PublishTrackRemote;

use super::codec_compat::*;

type SelectLayerBody = (RtpCodecKind, String);
type OptionalRtpSender = Option<Arc<dyn RtpSender>>;

const TRACK_BIND_RETRY_DELAY: Duration = Duration::from_millis(20);
const TRACK_BIND_RETRY_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the forward loop tolerates continuous write failures while the
/// peer sits in `Disconnected`. ICE recovery restores successful writes
/// quickly, and a peer that never recovers is normally closed by the
/// connection-state watchdog (which ends this loop via the terminal-state
/// branch). If the close never propagates — observed: the sender channel is
/// already closed and every write fails, yet the state stays `Disconnected`
/// — an unbounded wait would turn this task into a zombie that drains the
/// publish ring at sleep pace and floods the log with lag warnings.
const DISCONNECTED_WRITE_GIVE_UP: Duration = Duration::from_secs(15);

struct BoundPublishTrack {
    recv: broadcast::Receiver<ForwardData>,
    track: Arc<dyn TrackLocal>,
    payload_type: Option<PayloadType>,
    source_codec: RTCRtpCodec,
    selected_codec: RTCRtpCodec,
    /// First SSRC of the bound publish track, used to detect that the
    /// bound publisher was replaced while change events lagged.
    publish_ssrc: u32,
}

struct SubscribeForwardChannel {
    publish_rtcp_sender: broadcast::Sender<(RtcpMessage, u32)>,
    select_layer_recv: broadcast::Receiver<SelectLayerBody>,
    publish_track_change: broadcast::Receiver<()>,
    /// Kept so the forward task can nudge itself (and the other media-kind
    /// task) into a re-bind after it drops a stale binding.
    publish_track_change_sender: broadcast::Sender<()>,
    connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
    generation_id: u64,
    /// Per-session outbound counters, shared by the audio/video forward
    /// tasks of one subscriber.
    stats: Arc<MediaStats>,
}

pub(crate) struct SubscribeRuntime {
    pub(crate) connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
    pub(crate) generation_id: u64,
    pub(crate) owner: Option<AuthPrincipal>,
}

pub(crate) struct SubscribeRTCPeerConnection {
    pub(crate) id: String,
    pub(crate) cascade: Option<CascadeInfo>,
    pub(crate) owner: Option<AuthPrincipal>,
    pub(crate) peer: Arc<dyn PeerConnection>,
    pub(crate) create_at: i64,
    select_layer_sender: broadcast::Sender<SelectLayerBody>,
    pub(crate) media_info: MediaInfo,
    connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
    /// Outbound media counters for this subscriber (both media kinds).
    pub(crate) stats: Arc<MediaStats>,
    /// Cancelled on drop — every session-removal path drops the session —
    /// killing this session's data-channel forwarding tasks. The webrtc
    /// driver never delivers `OnClose` for a server-side
    /// `PeerConnection::close` (it aborts first), so without this those
    /// tasks parked on `poll()` forever.
    dc_cancel: CancellationToken,
    /// Set once this session's server-side cable channels were created (on
    /// the first inbound channel announce — an incoming DCEP OPEN proves
    /// the SCTP association is established and the DTLS role resolved, so
    /// the server's stream-id parity cannot collide with the client's
    /// channels and the OPEN write is not dropped as non-Established).
    pub(crate) cables_spawned: std::sync::atomic::AtomicBool,
    /// This session's open datachannels by label, registered when they are
    /// bridged onto a cable bus. Backs the targeted HTTP injection lookup;
    /// entries of channels closed mid-session are evicted on send failure.
    pub(crate) channels: Arc<std::sync::Mutex<HashMap<String, Arc<dyn DataChannel>>>>,
}

impl SubscribeRTCPeerConnection {
    pub(crate) async fn new(
        cascade: Option<CascadeInfo>,
        (stream, id): (String, String),
        (peer, media_info): (Arc<dyn PeerConnection>, MediaInfo),
        publish_rtcp_sender: broadcast::Sender<(RtcpMessage, u32)>,
        (publish_tracks, publish_track_change): (
            Arc<RwLock<Vec<PublishTrackRemote>>>,
            broadcast::Sender<()>, // use subscribe
        ),
        (video_sender, audio_sender): (OptionalRtpSender, OptionalRtpSender),
        runtime: SubscribeRuntime,
    ) -> Self {
        let select_layer_sender = new_broadcast_channel!(1);
        let owner = runtime.owner;
        let connection_state_rx = runtime.connection_state_rx;
        let track_binding_publish_rid = Arc::new(RwLock::new(HashMap::new()));
        let stats = Arc::new(MediaStats::new());
        let dc_cancel = CancellationToken::new();
        let video_source_ssrc = Arc::new(AtomicU32::new(0));
        let feedback_throttle =
            Arc::new(std::sync::Mutex::new(SubscriberKeyframeThrottle::default()));
        let video_sender_ssrc = match video_sender.as_ref() {
            Some(sender) => Some(Self::resolve_sender_ssrc(sender).await),
            None => None,
        };
        for (sender, kind, pre_ssrc) in [
            (video_sender, RtpCodecKind::Video, video_sender_ssrc),
            (audio_sender, RtpCodecKind::Audio, None),
        ] {
            let Some(sender) = sender else {
                continue;
            };
            let sender_ssrc = match pre_ssrc {
                Some(ssrc) => ssrc,
                None => Self::resolve_sender_ssrc(&sender).await,
            };
            // In rtc 0.22 (endpoint.rs), compound RTCP packets route to the
            // track matching the *first* packet's destination SSRC. Under
            // BUNDLE, [RR(audio), PLI(video)] arrives on the audio sender's
            // track, so poll every present sender when video is negotiated
            // and filter by `video_sender_ssrc`.
            if let Some(expected_video_ssrc) = video_sender_ssrc {
                let track = sender.track().await;
                tokio::spawn(Self::relay_track_keyframe_feedback(
                    stream.clone(),
                    id.clone(),
                    track,
                    expected_video_ssrc,
                    video_source_ssrc.clone(),
                    feedback_throttle.clone(),
                    publish_rtcp_sender.clone(),
                    dc_cancel.clone(),
                ));
            }
            tokio::spawn(Self::sender_forward_rtp(
                stream.clone(),
                id.clone(),
                sender,
                sender_ssrc,
                kind,
                video_source_ssrc.clone(),
                track_binding_publish_rid.clone(),
                publish_tracks.clone(),
                SubscribeForwardChannel {
                    publish_rtcp_sender: publish_rtcp_sender.clone(),
                    select_layer_recv: select_layer_sender.subscribe(),
                    publish_track_change: publish_track_change.subscribe(),
                    publish_track_change_sender: publish_track_change.clone(),
                    connection_state_rx: connection_state_rx.clone(),
                    generation_id: runtime.generation_id,
                    stats: stats.clone(),
                },
            ));
        }
        let _ = publish_track_change.send(());
        Self {
            id,
            cascade,
            owner,
            peer,
            create_at: Utc::now().timestamp_millis(),
            select_layer_sender,
            media_info,
            connection_state_rx,
            stats,
            dc_cancel,
            cables_spawned: std::sync::atomic::AtomicBool::new(false),
            channels: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// This session's own connection-state channel, used to gate data-channel
    /// sends until the peer is Connected.
    pub(crate) fn connection_state_rx(&self) -> watch::Receiver<RTCPeerConnectionState> {
        self.connection_state_rx.clone()
    }

    #[cfg(feature = "cascade")]
    pub(crate) fn connection_state(&self) -> RTCPeerConnectionState {
        *self.connection_state_rx.borrow()
    }

    /// Token that stops this session's data-channel forwarding tasks.
    pub(crate) fn dc_cancel_token(&self) -> CancellationToken {
        self.dc_cancel.clone()
    }

    pub(crate) async fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            create_at: self.create_at,
            leave_at: 0,
            state: *self.connection_state_rx.borrow(),
            cascade: self.cascade.clone(),
            has_data_channel: self.media_info.has_data_channel,
            stats: self.stats.snapshot(),
        }
    }

    /// Try to bind to an existing publish track. Returns (new_recv, new_track) if successful.
    #[allow(clippy::too_many_arguments)]
    async fn try_bind_publish_track(
        stream: &str,
        id: &str,
        sender: &Arc<dyn RtpSender>,
        kind: RtpCodecKind,
        sender_ssrc: u32,
        track_binding_publish_rid: &Arc<RwLock<HashMap<String, String>>>,
        publish_tracks: &Arc<RwLock<Vec<PublishTrackRemote>>>,
        forward_channel: &SubscribeForwardChannel,
        _virtual_sender: &broadcast::Sender<ForwardData>,
    ) -> Option<BoundPublishTrack> {
        // Read the current binding and then clone the publish tracks under
        // their respective read locks without an await point in between. This
        // avoids seeing a binding that was updated after the publish track
        // snapshot (or vice versa) due to a task yield. The publish tracks are
        // cloned (they are Arc-based) so the RwLock read guard can be dropped
        // before any await points below.
        let current_rid = {
            let binding = track_binding_publish_rid.read().await;
            binding.get(&kind.to_string()).cloned()
        };

        if current_rid
            .as_ref()
            .is_some_and(|r| r == constant::RID_DISABLE)
        {
            return None;
        }

        let publish_tracks: Vec<PublishTrackRemote> = {
            let tracks = publish_tracks.read().await;
            tracks.iter().cloned().collect()
        };

        if publish_tracks.is_empty() {
            return None;
        }

        for publish_track in publish_tracks.iter() {
            if publish_track.kind() != kind {
                continue;
            }

            if publish_track.generation_id() != forward_channel.generation_id {
                info!(
                    "[{}] [{}] {} subscriber session marked stale because codec changed: subscriber_generation={}, publish_generation={}",
                    stream,
                    id,
                    kind,
                    forward_channel.generation_id,
                    publish_track.generation_id(),
                );
                return None;
            }

            let publisher_codec = match publish_track {
                PublishTrackRemote::Real { track, .. } => {
                    let ssrcs = track.ssrcs().await;
                    let first_ssrc = ssrcs.first().copied().unwrap_or(0);
                    track.codec(first_ssrc).await.unwrap_or_default()
                }
                #[cfg(feature = "source")]
                PublishTrackRemote::Virtual(v) => v.codec_params.rtp_codec.clone(),
            };

            // Normalize the publisher codec to match what the sender was
            // created with: zero constraint byte in profile-level-id, strip
            // sprop-parameter-sets.  Without this, rtp_codecs_match won't
            // find the exact match (PT 103) and select_compatible_codec
            // falls back to the first H264 in MediaEngine order (PT 119,
            // High Profile) which Chrome rejects.
            let publisher_codec = Self::normalize_publisher_codec(publisher_codec);

            let (codec, payload_type) =
                Self::select_sender_codec(stream, id, kind, sender, publisher_codec.clone()).await;

            let sender_track = sender.track().await;
            let sender_track_codec = sender_track.codec(sender_ssrc).await;
            // Always reuse the already-bound sender track, even when the
            // selected codec differs from the track's declared codec.
            // `RtpSender::replace_track` in webrtc-rs 0.20 swaps only the
            // core track descriptor and never `bind()`s the new
            // TrackLocalStaticRTP, so every write to it fails with
            // "track is not binding yet" and the subscriber stays muted
            // forever (issue #406). The core validates outgoing packets
            // against the sender's *negotiated* codec set and SSRC, not the
            // track's declared codec, so reusing the bound track while
            // rewriting the payload type per packet is safe.
            if sender_track_codec
                .as_ref()
                .is_some_and(|sender_track_codec| {
                    sender_track_codec_compatible(sender_track_codec, &codec)
                })
            {
                info!(
                    "[{}] [{}] {} subscribe reusing bound sender track: sender_codec={}, selected_codec={}, payload_type={:?}, ssrc={}",
                    stream,
                    id,
                    kind,
                    Self::format_codec(sender_track_codec.as_ref().expect("checked above")),
                    Self::format_codec(&codec),
                    payload_type,
                    sender_ssrc,
                );
            } else {
                info!(
                    "[{}] [{}] {} subscribe codec switched; keeping bound sender track (replace_track would stay unbound): sender_codec={}, selected_codec={}, payload_type={:?}, ssrc={}",
                    stream,
                    id,
                    kind,
                    sender_track_codec
                        .as_ref()
                        .map(Self::format_codec)
                        .unwrap_or_else(|| "<none>".to_string()),
                    Self::format_codec(&codec),
                    payload_type,
                    sender_ssrc,
                );
            }
            let track: Arc<dyn TrackLocal> = sender_track.clone();

            let new_recv = publish_track.subscribe();

            let ssrc = match publish_track {
                PublishTrackRemote::Real { track, .. } => {
                    let ssrcs = track.ssrcs().await;
                    ssrcs.first().copied().unwrap_or(0)
                }
                #[cfg(feature = "source")]
                PublishTrackRemote::Virtual(v) => v.ssrc(),
            };

            let _ = forward_channel
                .publish_rtcp_sender
                .send((RtcpMessage::PictureLossIndication, ssrc));

            {
                let mut binding = track_binding_publish_rid.write().await;
                // Validate: only update if the binding hasn't been changed
                // by a concurrent handler since we read current_rid above.
                // (Currently the handlers are sequential within this task,
                // but this guards against future refactors that introduce
                // parallelism.)
                if binding.get(&kind.to_string()).map(|r| r.as_str()) == current_rid.as_deref() {
                    binding.insert(kind.to_string(), publish_track.rid().to_string());
                }
            }
            return Some(BoundPublishTrack {
                recv: new_recv,
                track,
                payload_type,
                source_codec: publisher_codec,
                selected_codec: codec,
                publish_ssrc: ssrc,
            });
        }
        None
    }

    /// Reset the current publish-track binding: re-subscribe to the silent
    /// virtual sender, clear all bound-track state, and drop the rid binding
    /// (unless the layer is explicitly disabled — that choice must survive
    /// re-binds). Used when the publisher goes away, when the bound track
    /// turns out to be stale, and when write retries are exhausted so the
    /// forward task can bind again on the next track-change event.
    #[allow(clippy::too_many_arguments)]
    fn unbind_publish_track(
        kind: RtpCodecKind,
        video_source_ssrc: &AtomicU32,
        rid_map: &mut HashMap<String, String>,
        virtual_sender: &broadcast::Sender<ForwardData>,
        recv: &mut broadcast::Receiver<ForwardData>,
        track: &mut Option<Arc<dyn TrackLocal>>,
        payload_type: &mut Option<PayloadType>,
        source_codec: &mut Option<RTCRtpCodec>,
        selected_codec: &mut Option<RTCRtpCodec>,
        pre_rid: &mut Option<String>,
        publish_ssrc: &mut Option<u32>,
        transient_write_error_since: &mut Option<Instant>,
    ) {
        *recv = virtual_sender.subscribe();
        *track = None;
        *payload_type = None;
        *source_codec = None;
        *selected_codec = None;
        *pre_rid = None;
        *publish_ssrc = None;
        *transient_write_error_since = None;
        if kind == RtpCodecKind::Video {
            video_source_ssrc.store(0, Ordering::Relaxed);
        }

        if rid_map
            .get(&kind.to_string())
            .is_some_and(|rid| rid != constant::RID_DISABLE)
        {
            rid_map.remove(&kind.to_string());
        }
    }

    fn format_codec(codec: &RTCRtpCodec) -> String {
        format!(
            "{}/{}/channels={}/fmtp={}",
            codec.mime_type, codec.clock_rate, codec.channels, codec.sdp_fmtp_line
        )
    }

    /// Normalize a publisher codec so it can be matched against the
    /// subscriber's sender codecs.  Zeroes the H264 profile-level-id
    /// constraint byte and strips sprop keys (browsers get SPS/PPS
    /// in-band).  The sender was already created with the normalized
    /// codec; this ensures `rtp_codecs_match` finds the exact match.
    fn normalize_publisher_codec(mut codec: RTCRtpCodec) -> RTCRtpCodec {
        use crate::forward::codec_compat::{is_av1_codec, is_h264_codec, is_h265_codec};
        if is_h264_codec(&codec) || is_h265_codec(&codec) || is_av1_codec(&codec) {
            // H264: strip sprop-parameter-sets (browsers receive SPS/PPS
            // in-band).  H265: keep sprop-vps/sps/pps — they are required
            // for webrtc-rs sender codec matching in internal.rs.
            let sprop_keys: &[&str] = if is_h264_codec(&codec) {
                &["sprop-parameter-sets"]
            } else {
                &[]
            };
            let plid_key: Option<&str> = if is_h264_codec(&codec) {
                Some("profile-level-id")
            } else {
                None
            };
            codec.sdp_fmtp_line = codec
                .sdp_fmtp_line
                .split(';')
                .filter_map(|part| {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    if let Some((k, v)) = trimmed.split_once('=') {
                        let key = k.trim();
                        if sprop_keys.iter().any(|sk| key.eq_ignore_ascii_case(sk)) {
                            return None;
                        }
                        if let Some(plk) = plid_key
                            && key.eq_ignore_ascii_case(plk)
                            && v.len() == 6
                        {
                            let normalized =
                                format!("{}00{}", &v[0..2], &v[4..6]).to_ascii_lowercase();
                            return Some(format!("{}={}", key, normalized));
                        }
                    }
                    Some(trimmed.to_owned())
                })
                .collect::<Vec<_>>()
                .join(";");
        }
        codec
    }

    async fn select_sender_codec(
        stream: &str,
        id: &str,
        kind: RtpCodecKind,
        sender: &Arc<dyn RtpSender>,
        publisher_codec: RTCRtpCodec,
    ) -> (RTCRtpCodec, Option<PayloadType>) {
        let Ok(params) = sender.get_parameters().await else {
            return (publisher_codec, None);
        };

        if params.rtp_parameters.codecs.is_empty() {
            return (publisher_codec, None);
        }

        // Log the full sender codec list to diagnose PT selection issues.
        let codec_list: Vec<String> = params
            .rtp_parameters
            .codecs
            .iter()
            .map(|c| format!("pt={}/{}", c.payload_type, c.rtp_codec.mime_type))
            .collect();
        info!(
            "[{}] [{}] {} sender codecs ({}): {:?}; publisher={}",
            stream,
            id,
            kind,
            codec_list.len(),
            codec_list,
            Self::format_codec(&publisher_codec)
        );

        let matched = select_compatible_codec(&publisher_codec, &params.rtp_parameters.codecs);

        let selected = match matched {
            Some(c) => c,
            None => {
                warn!(
                    "[{}] [{}] {} publisher codec {} is not compatible with subscriber send_codecs",
                    stream,
                    id,
                    kind,
                    Self::format_codec(&publisher_codec)
                );
                return (publisher_codec, None);
            }
        };

        if selected.rtp_codec.mime_type.is_empty() {
            return (publisher_codec, None);
        }

        // Use the selected codec as-is without merging publisher sprop.
        // Browsers receive SPS/PPS/VPS in-band from the RTP stream.
        let selected_rtp_codec = selected.rtp_codec.clone();

        let mut updated_params = params.clone();
        for encoding in updated_params.encodings.iter_mut() {
            encoding.codec = Some(selected_rtp_codec.clone());
        }
        if let Err(e) = sender.set_parameters(updated_params, None).await {
            debug!(
                "[{}] [{}] {} failed to update encoding codec: {}",
                stream, id, kind, e
            );
        }

        (selected_rtp_codec, Some(selected.payload_type))
    }

    /// States in which forwarding can never resume. `Disconnected` is
    /// deliberately excluded: ICE may recover from it, so the write loop
    /// waits it out instead (see `spawn_disconnected_watchdog` for the
    /// bounded-escalation path).
    fn is_terminal_connection_state(state: RTCPeerConnectionState) -> bool {
        matches!(
            state,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        )
    }

    fn spawn_startup_pli_burst(
        stream: String,
        id: String,
        kind: RtpCodecKind,
        publish_rtcp_sender: broadcast::Sender<(RtcpMessage, u32)>,
        source_ssrc: u32,
    ) {
        if kind != RtpCodecKind::Video || source_ssrc == 0 {
            return;
        }

        tokio::spawn(async move {
            for delay in [
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
            ] {
                sleep(delay).await;
                if publish_rtcp_sender
                    .send((RtcpMessage::PictureLossIndication, source_ssrc))
                    .is_err()
                {
                    debug!(
                        "[{}] [{}] {} startup PLI burst stopped for source ssrc {}",
                        stream, id, kind, source_ssrc
                    );
                    break;
                }
                debug!(
                    "[{}] [{}] {} startup PLI burst sent for source ssrc {}",
                    stream, id, kind, source_ssrc
                );
            }
        });
    }

    async fn resolve_sender_ssrc(sender: &Arc<dyn RtpSender>) -> u32 {
        if let Ok(params) = sender.get_parameters().await
            && let Some(ssrc) = params
                .encodings
                .first()
                .and_then(|e| e.rtp_coding_parameters.ssrc)
            && ssrc != 0
        {
            return ssrc;
        }
        sender
            .track()
            .await
            .ssrcs()
            .await
            .first()
            .copied()
            .filter(|&ssrc| ssrc != 0)
            .unwrap_or_else(rand::random::<u32>)
    }

    #[allow(clippy::too_many_arguments)]
    async fn relay_track_keyframe_feedback(
        stream: String,
        id: String,
        track: Arc<dyn TrackLocal>,
        video_sender_ssrc: u32,
        video_source_ssrc: Arc<AtomicU32>,
        throttle: Arc<std::sync::Mutex<SubscriberKeyframeThrottle>>,
        publish_rtcp_sender: broadcast::Sender<(RtcpMessage, u32)>,
        cancel: CancellationToken,
    ) {
        loop {
            let event = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                event = track.poll() => event,
            };
            match event {
                Some(TrackLocalEvent::OnRtcpPacket(packets)) => {
                    handle_subscriber_rtcp_packets(
                        &stream,
                        &id,
                        &packets,
                        video_sender_ssrc,
                        &video_source_ssrc,
                        &throttle,
                        &publish_rtcp_sender,
                        std::time::Instant::now(),
                    );
                }
                Some(_) => {}
                None => break,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn sender_forward_rtp(
        stream: String,
        id: String,
        sender: Arc<dyn RtpSender>,
        sender_ssrc: u32,
        kind: RtpCodecKind,
        video_source_ssrc: Arc<AtomicU32>,
        track_binding_publish_rid: Arc<RwLock<HashMap<String, String>>>,
        publish_tracks: Arc<RwLock<Vec<PublishTrackRemote>>>,
        mut forward_channel: SubscribeForwardChannel,
    ) {
        info!("[{}] [{}] {} up", stream, id, kind);

        let mut pre_rid: Option<String> = None;
        let virtual_sender = new_broadcast_channel!(1);
        let mut recv = virtual_sender.subscribe();
        let mut track = None;
        let mut first_packet = true;
        let mut transient_write_error_since = None;
        let mut disconnected_write_error_since = None;
        let mut last_lagged_warn = Instant::now();
        let mut lagged_suppressed = 0u64;
        let mut source_codec = None;
        let mut selected_codec = None;

        // Check for existing publish tracks immediately at startup,
        // so we don't depend on a potentially-missed publish_track_change event.
        let mut payload_type = None;
        let mut publish_ssrc = None;

        if let Some(bound) = Self::try_bind_publish_track(
            &stream,
            &id,
            &sender,
            kind,
            sender_ssrc,
            &track_binding_publish_rid,
            &publish_tracks,
            &forward_channel,
            &virtual_sender,
        )
        .await
        {
            recv = bound.recv;
            track = Some(bound.track);
            payload_type = bound.payload_type;
            source_codec = Some(bound.source_codec);
            selected_codec = Some(bound.selected_codec);
            publish_ssrc = Some(bound.publish_ssrc);
            if kind == RtpCodecKind::Video {
                video_source_ssrc.store(bound.publish_ssrc, Ordering::Relaxed);
            }
            transient_write_error_since = None;
        }

        loop {
            tokio::select! {
                publish_change = forward_channel.publish_track_change.recv() => {
                    debug!("{} {} recv publish track_change", stream, id);

                    if publish_change.is_err() {
                        continue;
                    }

                    {
                        let mut rid_map = track_binding_publish_rid.write().await;
                        let pts = publish_tracks.read().await;
                        let current_rid = rid_map.get(&kind.to_string()).cloned();

                        if pts.is_empty() {
                            debug!("{} {} publish track len 0 , probably offline", stream, id);
                            Self::unbind_publish_track(
                                kind,
                                &video_source_ssrc,
                                &mut rid_map,
                                &virtual_sender,
                                &mut recv,
                                &mut track,
                                &mut payload_type,
                                &mut source_codec,
                                &mut selected_codec,
                                &mut pre_rid,
                                &mut publish_ssrc,
                                &mut transient_write_error_since,
                            );
                            continue;
                        }

                        if track.is_some() {
                            // Change events can coalesce or lag while a
                            // publisher is replaced, so a bound track is not
                            // proof of a live binding: keep it only if the
                            // bound publish track (by SSRC) is still present,
                            // otherwise unbind and fall through to re-bind.
                            let mut bound_track_present = false;
                            for publish_track in pts.iter() {
                                if publish_track.kind() != kind {
                                    continue;
                                }
                                let ssrc = match publish_track {
                                    PublishTrackRemote::Real { track, .. } => track
                                        .ssrcs()
                                        .await
                                        .first()
                                        .copied()
                                        .unwrap_or(0),
                                    #[cfg(feature = "source")]
                                    PublishTrackRemote::Virtual(v) => v.ssrc(),
                                };
                                if publish_ssrc == Some(ssrc) {
                                    bound_track_present = true;
                                    break;
                                }
                            }
                            if bound_track_present {
                                continue;
                            }
                            info!(
                                "[{}] [{}] {} bound publish track is gone (publisher replaced), re-binding",
                                stream, id, kind
                            );
                            Self::unbind_publish_track(
                                kind,
                                &video_source_ssrc,
                                &mut rid_map,
                                &virtual_sender,
                                &mut recv,
                                &mut track,
                                &mut payload_type,
                                &mut source_codec,
                                &mut selected_codec,
                                &mut pre_rid,
                                &mut publish_ssrc,
                                &mut transient_write_error_since,
                            );
                        }

                        if current_rid.as_deref() == Some(constant::RID_DISABLE) {
                            continue;
                        }
                    }

                    if let Some(bound) = Self::try_bind_publish_track(
                        &stream, &id, &sender, kind, sender_ssrc,
                        &track_binding_publish_rid, &publish_tracks, &forward_channel, &virtual_sender,
                    ).await {
                        recv = bound.recv;
                        track = Some(bound.track);
                        payload_type = bound.payload_type;
                        source_codec = Some(bound.source_codec);
                        selected_codec = Some(bound.selected_codec);
                        publish_ssrc = Some(bound.publish_ssrc);
                        if kind == RtpCodecKind::Video {
                            video_source_ssrc.store(bound.publish_ssrc, Ordering::Relaxed);
                        }
                        transient_write_error_since = None;
                    }
                }

                rtp_result = recv.recv() => {
                    match rtp_result {
                        Ok(packet) => {
                            match track {
                                None => continue,
                                Some(ref local_track) => {
                                    let mut packet = packet.as_ref().clone();
                                    let source_ssrc = packet.header.ssrc;
                                    if kind == RtpCodecKind::Video && source_ssrc != 0 {
                                        video_source_ssrc.store(source_ssrc, Ordering::Relaxed);
                                        if publish_ssrc == Some(0) {
                                            publish_ssrc = Some(source_ssrc);
                                        }
                                    }
                                    let input_payload_type = packet.header.payload_type;
                                    // Rewrite SSRC to match the sender's SSRC.
                                    // The rtc-layer write_rtp validates that packet.ssrc
                                    // is in sender.track().await.ssrcs(), so it must match.
                                    packet.header.ssrc = sender_ssrc;
                                    if let Some(payload_type) = payload_type {
                                        packet.header.payload_type = payload_type;
                                    }
                                    let outgoing_payload_type = packet.header.payload_type;
                                    // Header extension ids are negotiated per PeerConnection.
                                    // Publisher-side MID/RID/TWCC extension ids may not match
                                    // the WHEP subscriber's extmap, while the subscriber already
                                    // has this SSRC declared in its SDP answer.

                                    packet.header.extension = false;
                                    packet.header.extension_profile = 0;
                                    packet.header.extensions.clear();
                                    packet.header.extensions_padding = 0;

                                    // Fix H264 STAP-A NRI header.
                                    // ffmpeg's RTSP muxer sets NRI=0 in
                                    // the STAP-A header byte, but
                                    // RFC 6184 §5.6 requires NRI to be
                                    // the maximum of all aggregated NAL
                                    // units.  Chrome enforces this and
                                    // silently drops STAP-A packets
                                    // with incorrect NRI.
                                    if packet.payload.len() > 1
                                        && (packet.payload[0] & 0x1F) == 24
                                    {
                                        let mut max_nri: u8 = 0;
                                        let mut pos = 1usize;
                                        let payload = &packet.payload;
                                        while pos + 2 <= payload.len() {
                                            let size =
                                                u16::from_be_bytes([
                                                    payload[pos],
                                                    payload[pos + 1],
                                                ]) as usize;
                                            pos += 2;
                                            if size == 0
                                                || pos + size > payload.len()
                                            {
                                                break;
                                            }
                                            let nri =
                                                (payload[pos] >> 5) & 0x03;
                                            if nri > max_nri {
                                                max_nri = nri;
                                            }
                                            pos += size;
                                        }
                                        if max_nri > 0 {
                                            let mut payload_mut =
                                                packet.payload.to_vec();
                                            payload_mut[0] = (payload_mut[0]
                                                & 0x9F)
                                                | (max_nri << 5);
                                            packet.payload =
                                                bytes::Bytes::from(payload_mut);
                                        }
                                    }

                                    // H264 STAP-A NRI fix applied above when needed.

                                    let packet_bytes = packet.marshal_size() as u64;
                                    if let Err(err) = local_track.write_rtp(packet).await {
                                        // The webrtc crate surfaces pre-ready
                                        // write failures as untyped
                                        // `Error::Other` strings ("track is
                                        // not binding yet", "DTLS transport
                                        // has not started yet", ...), so they
                                        // cannot be matched precisely. Treat
                                        // every write error as transient
                                        // while the peer may still be coming
                                        // up: bounded by
                                        // TRACK_BIND_RETRY_TIMEOUT and cut
                                        // short on terminal states.
                                        let state =
                                            *forward_channel.connection_state_rx.borrow();
                                        if Self::is_terminal_connection_state(state) {
                                            warn!(
                                                "[{}] [{}] {} track write stopped because peer is {}: {}",
                                                stream, id, kind, state, err
                                            );
                                            break;
                                        }
                                        if state == RTCPeerConnectionState::Disconnected {
                                            // ICE may recover on its own, so
                                            // wait the state out without
                                            // consuming the bind-retry
                                            // budget — killing the loop here
                                            // would leave a zombie session if
                                            // the peer later reconnects. A
                                            // peer that never recovers is
                                            // closed by the connection-state
                                            // watchdog, which ends this loop
                                            // via the terminal branch above;
                                            // if that close never propagates,
                                            // DISCONNECTED_WRITE_GIVE_UP is
                                            // the backstop that keeps this
                                            // task from zombifying.
                                            let started = disconnected_write_error_since
                                                .get_or_insert_with(Instant::now);
                                            if started.elapsed() >= DISCONNECTED_WRITE_GIVE_UP {
                                                warn!(
                                                    "[{}] [{}] {} track write giving up after {}ms with peer stuck in disconnected, stopping forward loop",
                                                    stream,
                                                    id,
                                                    kind,
                                                    started.elapsed().as_millis(),
                                                );
                                                break;
                                            }
                                            transient_write_error_since = None;
                                            debug!(
                                                "[{}] [{}] {} track write paused while peer is disconnected: {}",
                                                stream, id, kind, err
                                            );
                                            sleep(TRACK_BIND_RETRY_DELAY).await;
                                            continue;
                                        }
                                        disconnected_write_error_since = None;
                                        let now = Instant::now();
                                        let started = transient_write_error_since.get_or_insert(now);
                                        let elapsed = started.elapsed();
                                        if elapsed >= TRACK_BIND_RETRY_TIMEOUT {
                                            // Giving up on this binding.
                                            // This fires both for a peer
                                            // that never came up and for a
                                            // genuinely broken track — the
                                            // untyped error cannot tell
                                            // them apart. Unbind and wait
                                            // for the next track-change
                                            // event instead of dying, so
                                            // forwarding can resume once
                                            // the subscriber side is ready.
                                            warn!(
                                                "[{}] [{}] {} track write giving up after {}ms of retries, state={}, source_codec={}, selected_codec={}, payload_type={:?}, input_payload_type={}, outgoing_payload_type={}, ssrc={}: {}",
                                                stream,
                                                id,
                                                kind,
                                                elapsed.as_millis(),
                                                state,
                                                source_codec
                                                    .as_ref()
                                                    .map(Self::format_codec)
                                                    .unwrap_or_else(|| "<none>".to_string()),
                                                selected_codec
                                                    .as_ref()
                                                    .map(Self::format_codec)
                                                    .unwrap_or_else(|| "<none>".to_string()),
                                                payload_type,
                                                input_payload_type,
                                                outgoing_payload_type,
                                                sender_ssrc,
                                                err
                                            );
                                            {
                                                let mut rid_map =
                                                    track_binding_publish_rid.write().await;
                                                Self::unbind_publish_track(
                                                    kind,
                                                    &video_source_ssrc,
                                                    &mut rid_map,
                                                    &virtual_sender,
                                                    &mut recv,
                                                    &mut track,
                                                    &mut payload_type,
                                                    &mut source_codec,
                                                    &mut selected_codec,
                                                    &mut pre_rid,
                                                    &mut publish_ssrc,
                                                    &mut transient_write_error_since,
                                                );
                                            }
                                            // Nudge an immediate re-bind
                                            // attempt; if writes keep
                                            // failing, the budget above
                                            // rate-limits the cycle to one
                                            // per TRACK_BIND_RETRY_TIMEOUT.
                                            let _ = forward_channel
                                                .publish_track_change_sender
                                                .send(());
                                            continue;
                                        }
                                        debug!(
                                            "[{}] [{}] {} track write deferred for {}ms, state={}: {}",
                                            stream,
                                            id,
                                            kind,
                                            elapsed.as_millis(),
                                            state,
                                            err
                                        );
                                        sleep(TRACK_BIND_RETRY_DELAY).await;
                                        continue;
                                    }
                                    // Outbound media stats: only packets
                                    // actually written to the subscriber.
                                    forward_channel.stats.inc(packet_bytes);
                                    transient_write_error_since = None;
                                    disconnected_write_error_since = None;
                                    if first_packet {
                                        info!(
                                            "[{}] [{}] {} first RTP packet written: source_codec={}, selected_codec={}, payload_type={:?}, ssrc={}",
                                            stream, id, kind,
                                            source_codec.as_ref().map(Self::format_codec).unwrap_or_else(|| "<none>".to_string()),
                                            selected_codec.as_ref().map(Self::format_codec).unwrap_or_else(|| "<none>".to_string()),
                                            payload_type, sender_ssrc,
                                        );
                                        if kind == RtpCodecKind::Video {
                                            let _ = forward_channel
                                                .publish_rtcp_sender
                                                .send((RtcpMessage::PictureLossIndication, source_ssrc));
                                            debug!(
                                                "[{}] [{}] {} sent first-packet PLI for source ssrc {}",
                                                stream, id, kind, source_ssrc
                                            );
                                            Self::spawn_startup_pli_burst(
                                                stream.clone(),
                                                id.clone(),
                                                kind,
                                                forward_channel.publish_rtcp_sender.clone(),
                                                source_ssrc,
                                            );
                                        }
                                        first_packet = false;
                                    } // if first_packet
                            } // Some(ref local_track)
                            } // match track
                        } // Ok(packet)
                        Err(err) => {
                            if matches!(err, broadcast::error::RecvError::Closed) {
                                // The bound publisher's RTP sender was
                                // dropped (publisher removed or replaced). A
                                // closed broadcast never yields packets
                                // again, so unbind and nudge a re-bind
                                // instead of spinning on Closed forever.
                                warn!(
                                    "[{}] [{}] {} publish track channel closed, unbinding to re-bind",
                                    stream, id, kind
                                );
                                {
                                    let mut rid_map = track_binding_publish_rid.write().await;
                                    Self::unbind_publish_track(
                                        kind,
                                        &video_source_ssrc,
                                        &mut rid_map,
                                        &virtual_sender,
                                        &mut recv,
                                        &mut track,
                                        &mut payload_type,
                                        &mut source_codec,
                                        &mut selected_codec,
                                        &mut pre_rid,
                                        &mut publish_ssrc,
                                        &mut transient_write_error_since,
                                    );
                                }
                                let _ = forward_channel.publish_track_change_sender.send(());
                                continue;
                            }
                            // Rate-limit: a slow or stuck consumer lags on
                            // nearly every receive once the publish ring is
                            // full (at 120fps that is ~50 warns per second),
                            // so report at most once per second and fold the
                            // skipped ones into a suppression count.
                            lagged_suppressed += 1;
                            if last_lagged_warn.elapsed() >= Duration::from_secs(1) {
                                warn!(
                                    "[{}] [{}] {} rtp receiver err: {} ({} suppressed)",
                                    stream, id, kind, err, lagged_suppressed - 1
                                );
                                last_lagged_warn = Instant::now();
                                lagged_suppressed = 0;
                            }
                        }
                    }
                }

                select_layer_result = forward_channel.select_layer_recv.recv() => {
                    match select_layer_result {
                        Ok(select_layer_body) => {
                            if select_layer_body.0 != kind {
                                continue;
                            }

                            let select_rid = select_layer_body.1;

                            // Read the current binding without taking a write lock.
                            let current_rid = {
                                let binding = track_binding_publish_rid.read().await;
                                binding.get(&kind.to_string()).cloned()
                            };

                            if current_rid == Some(select_rid.clone()) {
                                continue;
                            }

                            // Disabling the layer is a synchronous map update.
                            if select_rid == constant::RID_DISABLE {
                                if let Some(ref rid) = current_rid {
                                    recv = virtual_sender.subscribe();
                                    track = None;
                                    payload_type = None;
                                    source_codec = None;
                                    selected_codec = None;
                                    publish_ssrc = None;
                                    if kind == RtpCodecKind::Video {
                                        video_source_ssrc.store(0, Ordering::Relaxed);
                                    }
                                    pre_rid = Some(rid.clone());
                                    {
                                        let mut binding = track_binding_publish_rid.write().await;
                                        if binding.get(&kind.to_string()).map(|r| r.as_str()) == current_rid.as_deref() {
                                            binding.insert(kind.to_string(), select_rid);
                                        }
                                    }
                                }
                                continue;
                            }

                            // Re-enable from disabled: pick the previously active RID or the
                            // first available publish track of this kind.
                            let new_rid: Option<String> = match &current_rid {
                                None => Some(select_rid.clone()),
                                Some(current_rid)
                                    if current_rid == constant::RID_DISABLE
                                        && select_rid == constant::RID_ENABLE =>
                                {
                                    let publish_tracks = publish_tracks.read().await;
                                    match &pre_rid {
                                        Some(pre_rid) => Some(pre_rid.clone()),
                                        None => publish_tracks
                                            .iter()
                                            .find(|t| t.kind() == kind)
                                            .map(|t| t.rid().to_string()),
                                    }
                                }
                                _ => Some(select_rid.clone()),
                            };

                            let Some(new_rid) = new_rid else { continue; };

                            // Find the target publish track without holding the write lock.
                            let publish_tracks = publish_tracks.read().await;
                            let publish_track = publish_tracks.iter().find(|t| {
                                t.kind() == kind
                                    && (t.rid() == new_rid || new_rid == constant::RID_ENABLE)
                            });
                            let Some(publish_track) = publish_track else { continue; };

                            if publish_track.generation_id() != forward_channel.generation_id {
                                info!(
                                    "[{}] [{}] {} subscriber session marked stale because codec changed: subscriber_generation={}, publish_generation={}",
                                    stream,
                                    id,
                                    kind,
                                    forward_channel.generation_id,
                                    publish_track.generation_id(),
                                );
                                continue;
                            }

                            let publisher_codec = match publish_track {
                                PublishTrackRemote::Real { track, .. } => {
                                    let ssrcs = track.ssrcs().await;
                                    let first_ssrc = ssrcs.first().copied().unwrap_or(0);
                                    track.codec(first_ssrc).await.unwrap_or_default()
                                }
                                #[cfg(feature = "source")]
                                PublishTrackRemote::Virtual(v) => v.codec_params.rtp_codec.clone(),
                            };
                            let (codec, new_payload_type) =
                                Self::select_sender_codec(&stream, &id, kind, &sender, publisher_codec.clone()).await;

                            // Always reuse the already-bound sender track, even
                            // when the layer's codec differs from the track's
                            // declared codec: webrtc-rs 0.20 `replace_track`
                            // never re-binds the new track, so every write to
                            // it fails with 'track is not binding yet' (issue
                            // #406). The core validates outgoing packets
                            // against the sender's *negotiated* codec set and
                            // SSRC, not the track's declared codec.
                            let sender_track = sender.track().await;
                            let sender_track_codec = sender_track.codec(sender_ssrc).await;
                            if sender_track_codec.as_ref().is_some_and(
                                |sender_track_codec| {
                                    sender_track_codec_compatible(sender_track_codec, &codec)
                                }
                            ) {
                                info!(
                                    "[{}] [{}] {} layer switch reusing bound sender track: sender_codec={}, selected_codec={}, payload_type={:?}, ssrc={}",
                                    stream,
                                    id,
                                    kind,
                                    Self::format_codec(sender_track_codec.as_ref().expect("checked above")),
                                    Self::format_codec(&codec),
                                    new_payload_type,
                                    sender_ssrc,
                                );
                            } else {
                                info!(
                                    "[{}] [{}] {} layer switch codec changed; keeping bound sender track (replace_track would stay unbound): sender_codec={}, selected_codec={}, payload_type={:?}, ssrc={}",
                                    stream,
                                    id,
                                    kind,
                                    sender_track_codec
                                        .as_ref()
                                        .map(Self::format_codec)
                                        .unwrap_or_else(|| "<none>".to_string()),
                                    Self::format_codec(&codec),
                                    new_payload_type,
                                    sender_ssrc,
                                );
                            }
                            let track_to_use: Arc<dyn TrackLocal> = sender_track.clone();

                            recv = publish_track.subscribe();
                            track = Some(track_to_use);
                            payload_type = new_payload_type;
                            source_codec = Some(publisher_codec);
                            selected_codec = Some(codec);
                            transient_write_error_since = None;

                            let ssrc = match publish_track {
                                PublishTrackRemote::Real { track, .. } => {
                                    let ssrcs = track.ssrcs().await;
                                    ssrcs.first().copied().unwrap_or(0)
                                }
                                #[cfg(feature = "source")]
                                PublishTrackRemote::Virtual(v) => v.ssrc(),
                            };
                            publish_ssrc = Some(ssrc);
                            if kind == RtpCodecKind::Video {
                                video_source_ssrc.store(ssrc, Ordering::Relaxed);
                            }

                            let _ = forward_channel
                                .publish_rtcp_sender
                                .send((RtcpMessage::PictureLossIndication, ssrc));

                            {
                                let mut binding = track_binding_publish_rid.write().await;
                                // Validate: only update if the binding hasn't changed
                                // since we read current_rid above. Guards against
                                // future refactors that introduce parallel handlers.
                                if binding.get(&kind.to_string()).map(|r| r.as_str()) == current_rid.as_deref() {
                                    binding.insert(kind.to_string(), new_rid.clone());
                                }
                            }
                            info!("[{}] [{}] {} select layer to {}", stream, id, kind, new_rid);
                        }
                        Err(e) => {
                            debug!("select_layer_recv err : {:?}", e);
                            break;
                        }
                    }
                }
            }
        }

        debug!("[{}] [{}] {} down", stream, id, kind);
    }

    pub(crate) fn select_kind_rid(&self, kind: RtpCodecKind, rid: String) -> Result<()> {
        if let Err(err) = self.select_layer_sender.send((kind, rid)) {
            Err(AppError::throw(format!("select layer send err: {err}")))
        } else {
            Ok(())
        }
    }
}

impl Drop for SubscribeRTCPeerConnection {
    fn drop(&mut self) {
        self.dc_cancel.cancel();
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_subscriber_rtcp_packets(
    stream: &str,
    id: &str,
    packets: &[Box<dyn rtc::rtcp::packet::Packet>],
    video_sender_ssrc: u32,
    video_source_ssrc: &AtomicU32,
    throttle: &std::sync::Mutex<SubscriberKeyframeThrottle>,
    publish_rtcp_sender: &broadcast::Sender<(RtcpMessage, u32)>,
    now: std::time::Instant,
) -> usize {
    let mapped_ssrc = video_source_ssrc.load(Ordering::Relaxed);
    if mapped_ssrc == 0 {
        return 0;
    }

    // Prefer FIR over PLI when both arrive in the same compound event, and
    // emit at most one relayed request per event.
    let mut selected: Option<RtcpMessage> = None;
    for packet in packets {
        let Some(msg) = RtcpMessage::from_keyframe_packet(packet.as_ref()) else {
            continue;
        };
        if !rtcp::packet_targets_ssrc(packet.as_ref(), video_sender_ssrc) {
            continue;
        }
        selected = match selected {
            Some(RtcpMessage::FullIntraRequest) => Some(RtcpMessage::FullIntraRequest),
            _ => Some(msg),
        };
    }

    let Some(msg) = selected else {
        return 0;
    };

    let allowed = throttle.lock().unwrap().allow_and_record(
        mapped_ssrc,
        now,
        SUBSCRIBER_KEYFRAME_RELAY_INTERVAL,
    );
    if !allowed {
        debug!(
            "[{}] [{}] throttled subscriber {:?} for source ssrc {}",
            stream, id, msg, mapped_ssrc
        );
        return 0;
    }

    // Ignore SendError (no active publisher receiver right now) so the relay
    // loop stays alive across publisher replacement.
    let _ = publish_rtcp_sender.send((msg, mapped_ssrc));
    debug!(
        "[{}] [{}] relayed subscriber {:?} (sender ssrc {} -> source ssrc {})",
        stream, id, msg, video_sender_ssrc, mapped_ssrc
    );
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::media_stream::MediaStreamTrack;
    use rtc::rtp::packet::Packet;
    use rtc::rtp_transceiver::rtp_sender::RTCRtpCodecParameters;
    use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;

    /// The unbind reset behind "closed publish channel → re-bind",
    /// "stale binding → re-bind" and "write budget exhausted → re-bind":
    /// all bound state is cleared, the receiver is moved back to the
    /// virtual (silent) sender, and the rid binding is dropped — unless
    /// the layer was explicitly disabled, which must survive re-binds.
    #[tokio::test]
    async fn unbind_publish_track_clears_state_and_preserves_disable_rid() {
        let kind = RtpCodecKind::Video;
        let virtual_sender: broadcast::Sender<ForwardData> = new_broadcast_channel!(4);
        let codec = RTCRtpCodec::default()
            .with_mime_type("video/H264".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("".to_string())
            .with_rtcp_feedback(vec![]);

        for bound_rid in [Some("f"), Some(constant::RID_DISABLE), None] {
            let bound_sender: broadcast::Sender<ForwardData> = new_broadcast_channel!(4);
            let mut rid_map = HashMap::new();
            if let Some(rid) = bound_rid {
                rid_map.insert(kind.to_string(), rid.to_string());
            }
            let mut recv = bound_sender.subscribe();
            let mut track: Option<Arc<dyn TrackLocal>> =
                Some(Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
                    "webrtc".to_string(),
                    "webrtc-video".to_string(),
                    "webrtc".to_string(),
                    kind,
                    vec![],
                ))));
            let mut payload_type: Option<PayloadType> = Some(111);
            let mut source_codec = Some(codec.clone());
            let mut selected_codec = Some(codec.clone());
            let mut pre_rid = Some("f".to_string());
            let mut publish_ssrc = Some(4242);
            let video_source_ssrc = AtomicU32::new(4242);
            let mut transient_write_error_since = Some(Instant::now());

            SubscribeRTCPeerConnection::unbind_publish_track(
                kind,
                &video_source_ssrc,
                &mut rid_map,
                &virtual_sender,
                &mut recv,
                &mut track,
                &mut payload_type,
                &mut source_codec,
                &mut selected_codec,
                &mut pre_rid,
                &mut publish_ssrc,
                &mut transient_write_error_since,
            );

            assert!(track.is_none());
            assert!(payload_type.is_none());
            assert!(source_codec.is_none());
            assert!(selected_codec.is_none());
            assert!(pre_rid.is_none());
            assert!(publish_ssrc.is_none());
            assert!(transient_write_error_since.is_none());
            assert_eq!(
                video_source_ssrc.load(Ordering::Relaxed),
                if kind == RtpCodecKind::Video { 0 } else { 4242 }
            );

            if bound_rid == Some(constant::RID_DISABLE) {
                assert_eq!(
                    rid_map.get(&kind.to_string()).map(String::as_str),
                    Some(constant::RID_DISABLE),
                    "an explicit disable must survive unbind"
                );
            } else {
                assert!(!rid_map.contains_key(&kind.to_string()));
            }

            // The receiver is re-subscribed to the virtual sender: dropping
            // the old bound sender must not close it (this was the stranded
            // "connected but muted" state), and virtual traffic flows.
            drop(bound_sender);
            assert!(matches!(
                recv.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            virtual_sender.send(Arc::new(Packet::default())).unwrap();
            assert!(recv.try_recv().is_ok());
        }
    }

    #[test]
    fn terminal_connection_states_stop_track_write_retries() {
        assert!(SubscribeRTCPeerConnection::is_terminal_connection_state(
            RTCPeerConnectionState::Failed
        ));
        assert!(SubscribeRTCPeerConnection::is_terminal_connection_state(
            RTCPeerConnectionState::Closed
        ));
        // Disconnected is recoverable — the write loop waits it out.
        assert!(!SubscribeRTCPeerConnection::is_terminal_connection_state(
            RTCPeerConnectionState::Disconnected
        ));
        assert!(!SubscribeRTCPeerConnection::is_terminal_connection_state(
            RTCPeerConnectionState::Connected
        ));
        assert!(!SubscribeRTCPeerConnection::is_terminal_connection_state(
            RTCPeerConnectionState::New
        ));
    }

    #[test]
    fn g722_codec_match_ignores_case_and_compares_clock_rate() {
        let track_codec = RTCRtpCodec::default()
            .with_mime_type("audio/G722".to_string())
            .with_clock_rate(8000)
            .with_channels(0)
            .with_sdp_fmtp_line("".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("audio/g722".to_string())
            .with_clock_rate(8000)
            .with_channels(0)
            .with_sdp_fmtp_line("".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(rtp_codecs_match(&track_codec, &selected_codec));
    }

    #[test]
    fn h264_codec_selection_prefers_matching_fmtp_over_first_h264() {
        let source_codec = RTCRtpCodec::default()
            .with_mime_type("video/H264".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line(
                "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                    .to_string(),
            )
            .with_rtcp_feedback(vec![]);
        let high_profile = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/H264".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line(
                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640032"
                            .to_string(),
                    )
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(123);
        let baseline_profile = RTCRtpCodecParameters::default()
            .with_rtp_codec(source_codec.clone())
            .with_payload_type(102);

        let selected = select_compatible_codec(&source_codec, &[high_profile, baseline_profile])
            .expect("matching H264 codec should be selected");

        assert_eq!(selected.payload_type, 102);
        assert_eq!(selected.rtp_codec.sdp_fmtp_line, source_codec.sdp_fmtp_line);
    }

    #[test]
    fn h265_codec_selection_prefers_matching_profile_over_first_h265() {
        let source_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("level-id=123;profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
            .with_rtcp_feedback(vec![]);
        let main_10_profile = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/H265".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line(
                        "level-id=180;profile-id=2;tier-flag=0;tx-mode=SRST".to_string(),
                    )
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(51);
        let main_profile = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/H265".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line(
                        "level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST".to_string(),
                    )
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(49);

        let selected = select_compatible_codec(&source_codec, &[main_10_profile, main_profile])
            .expect("matching H265 profile should be selected");

        assert_eq!(selected.payload_type, 49);
        assert!(selected.rtp_codec.sdp_fmtp_line.contains("profile-id=1"));
    }

    #[test]
    fn h265_sender_track_reuse_allows_lower_level_with_same_profile() {
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("level-id=123;profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn h265_sender_track_reuse_rejects_insufficient_level() {
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(!sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn h265_codec_selection_accepts_subscriber_omitting_level_id() {
        // A subscriber offer that omits level-id (common from Safari/WebKit)
        // must not be rejected just because the publisher advertises a high
        // level. The level gate only applies when both sides declare level-id.
        let source_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
            .with_rtcp_feedback(vec![]);
        let subscriber = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/H265".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line("profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(49);

        let selected = select_compatible_codec(&source_codec, &[subscriber])
            .expect("subscriber omitting level-id should match a high-level publisher");
        assert_eq!(selected.payload_type, 49);
    }

    #[test]
    fn h265_codec_selection_rejects_insufficient_subscriber_level() {
        // When both sides declare level-id, a subscriber whose level is below
        // the publisher's cannot receive the stream.
        let source_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("level-id=180;profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
            .with_rtcp_feedback(vec![]);
        let subscriber = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/H265".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line(
                        "level-id=93;profile-id=1;tier-flag=0;tx-mode=SRST".to_string(),
                    )
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(49);

        assert!(
            select_compatible_codec(&source_codec, &[subscriber]).is_none(),
            "subscriber at Level 3.1 cannot receive a Level 6.0 stream"
        );
    }

    #[test]
    fn h265_codec_selection_accepts_missing_candidate_profile_id() {
        // Browsers such as Safari/WebKit may omit profile-id from their offer;
        // the inferred default is Main profile (profile-id=1), so a Main-profile
        // publisher should still be compatible.
        let source_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=1;tier-flag=0;sprop-vps=QAEMAf//AWAAAAMAkAAAAwAAAwBaoA==;sprop-sps=QgEBAWAAAAMAkAAAAwAAAwBaoA==;sprop-pps=RAHAcYMS".to_string())
            .with_rtcp_feedback(vec![]);
        let webkit_codec = RTCRtpCodecParameters::default()
            .with_rtp_codec(RTCRtpCodec::default()
                .with_mime_type("video/H265".to_string())
                .with_clock_rate(90000)
                .with_channels(0)
                .with_sdp_fmtp_line("sprop-vps=QAEMAf//AWAAAAMAkAAAAwAAAwBaoA==;sprop-sps=QgEBAWAAAAMAkAAAAwAAAwBaoA==;sprop-pps=RAHAcYMS".to_string())
                .with_rtcp_feedback(vec![]))
            .with_payload_type(35);

        assert!(h265_codecs_are_compatible(
            &webkit_codec.rtp_codec,
            &source_codec
        ));
    }

    #[test]
    fn h265_codec_selection_rejects_incompatible_profile_id() {
        // Chromium may offer H265 with profile-id=2 (Main 10), which cannot
        // decode a Main-profile (profile-id=1) bitstream.
        let source_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=1;tier-flag=0;sprop-vps=QAEMAf//AWAAAAMAkAAAAwAAAwBaoA==;sprop-sps=QgEBAWAAAAMAkAAAAwAAAwBaoA==;sprop-pps=RAHAcYMS".to_string())
            .with_rtcp_feedback(vec![]);
        let main_10_profile = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/H265".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line(
                        "profile-id=2;tier-flag=0;level-id=180;tx-mode=SRST".to_string(),
                    )
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(51);

        assert!(!h265_codecs_are_compatible(
            &main_10_profile.rtp_codec,
            &source_codec
        ));
    }

    #[test]
    fn av1_sender_track_reuse_allows_lower_level_idx_with_same_profile() {
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=3;tier=0".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn av1_sender_track_reuse_accepts_higher_existing_profile() {
        // The bound sender track was negotiated with a higher profile than the
        // new selected stream, so it can be reused.
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=2;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=3;tier=0".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn av1_sender_track_reuse_rejects_incompatible_profile() {
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=2;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(!sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn av1_sender_track_reuse_accepts_profile_parameter_name() {
        // Chrome answers use `profile`, while rtc-rs uses `profile-id`.
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=1;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile=0;level-idx=3;tier=0".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn av1_sender_track_reuse_rejects_higher_tier() {
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=3;tier=1".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(!sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn video_codec_selection_does_not_fallback_to_different_codec_family() {
        let source_codec = RTCRtpCodec::default()
            .with_mime_type("video/H265".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("level-id=186;profile-id=1;tier-flag=0;tx-mode=SRST".to_string())
            .with_rtcp_feedback(vec![]);
        let subscriber_vp8 = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/VP8".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line("".to_string())
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(96);

        assert!(select_compatible_codec(&source_codec, &[subscriber_vp8],).is_none());
    }

    #[test]
    fn av1_codec_selection_prefers_matching_profile() {
        let source_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);
        let profile_1 = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/AV1".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line("profile=1;level-idx=5;tier=0".to_string())
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(47);
        let profile_0 = RTCRtpCodecParameters::default()
            .with_rtp_codec(
                RTCRtpCodec::default()
                    .with_mime_type("video/AV1".to_string())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line("profile-id=0;level-idx=5;tier=0".to_string())
                    .with_rtcp_feedback(vec![]),
            )
            .with_payload_type(41);

        let selected = select_compatible_codec(&source_codec, &[profile_1, profile_0])
            .expect("matching AV1 profile should be selected");

        assert_eq!(selected.payload_type, 41);
        assert!(selected.rtp_codec.sdp_fmtp_line.contains("profile-id=0"));
    }

    #[test]
    fn av1_codecs_with_mismatched_profile_are_incompatible() {
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile=1;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(!sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn av1_codecs_with_matching_profile_are_compatible() {
        let sender_track_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile-id=0;level-idx=5;tier=0".to_string())
            .with_rtcp_feedback(vec![]);
        let selected_codec = RTCRtpCodec::default()
            .with_mime_type("video/AV1".to_string())
            .with_clock_rate(90000)
            .with_channels(0)
            .with_sdp_fmtp_line("profile=0;level-idx=3;tier=0".to_string())
            .with_rtcp_feedback(vec![]);

        assert!(sender_track_codec_compatible(
            &sender_track_codec,
            &selected_codec
        ));
    }

    #[test]
    fn subscriber_rtcp_relay_gates_remaps_and_throttles() {
        use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;

        let (tx, mut rx) = broadcast::channel(8);
        let source_ssrc = AtomicU32::new(0);
        let throttle = std::sync::Mutex::new(SubscriberKeyframeThrottle::default());
        let sender_ssrc = 0xaaaa_0001;
        let t0 = std::time::Instant::now();

        let pli = || -> Box<dyn rtc::rtcp::packet::Packet> {
            Box::new(
                PictureLossIndication::default()
                    .with_sender_ssrc(0x9999)
                    .with_media_ssrc(sender_ssrc),
            )
        };
        let fir = |ssrc| -> Box<dyn rtc::rtcp::packet::Packet> {
            Box::new(rtcp::build_fir_packet(ssrc, 4))
        };

        // Unbound (source_ssrc == 0) drops feedback.
        assert_eq!(
            handle_subscriber_rtcp_packets(
                "s",
                "sub1",
                &[pli()],
                sender_ssrc,
                &source_ssrc,
                &throttle,
                &tx,
                t0,
            ),
            0
        );
        assert!(rx.try_recv().is_err());

        // Bound to upstream SSRC: feedback targeting another SSRC is ignored.
        source_ssrc.store(0xbbbb_0002, Ordering::Relaxed);
        assert_eq!(
            handle_subscriber_rtcp_packets(
                "s",
                "sub1",
                &[fir(0xdead_beef)],
                sender_ssrc,
                &source_ssrc,
                &throttle,
                &tx,
                t0,
            ),
            0
        );

        // Compound PLI + FIR targeting sender_ssrc prefers FIR and remaps SSRC.
        assert_eq!(
            handle_subscriber_rtcp_packets(
                "s",
                "sub1",
                &[pli(), fir(sender_ssrc)],
                sender_ssrc,
                &source_ssrc,
                &throttle,
                &tx,
                t0,
            ),
            1
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            (RtcpMessage::FullIntraRequest, 0xbbbb_0002)
        );

        // Within 200ms on the same source SSRC, repeated PLI is throttled.
        assert_eq!(
            handle_subscriber_rtcp_packets(
                "s",
                "sub1",
                &[pli()],
                sender_ssrc,
                &source_ssrc,
                &throttle,
                &tx,
                t0 + std::time::Duration::from_millis(100),
            ),
            0
        );

        // Switching source SSRC bypasses cooldown and relays immediately.
        source_ssrc.store(0xcccc_0003, Ordering::Relaxed);
        assert_eq!(
            handle_subscriber_rtcp_packets(
                "s",
                "sub1",
                &[pli()],
                sender_ssrc,
                &source_ssrc,
                &throttle,
                &tx,
                t0 + std::time::Duration::from_millis(120),
            ),
            1
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            (RtcpMessage::PictureLossIndication, 0xcccc_0003)
        );
    }
}
