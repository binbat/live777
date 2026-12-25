use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use auth::AuthPrincipal;
use chrono::Utc;
use tokio::sync::{Mutex, Notify, RwLock, broadcast, watch};
use tokio_util::sync::CancellationToken;
use tracing::trace;
use tracing::{debug, info, warn};

use crate::AppError;
use crate::event::{Event, SessionStopReason};
use crate::forward::codec_compat::{is_av1_codec, is_h264_codec, is_h265_codec};
use crate::forward::message::{ForwardInfo, SessionInfo};
use crate::forward::rtcp::RtcpMessage;
use crate::result::Result;
use crate::{metrics, new_broadcast_channel};
use rtc::ice::mdns::MulticastDnsMode;
use rtc::ice::network_type::NetworkType;
use rtc::peer_connection::configuration::interceptor_registry::{
    configure_nack, configure_rtcp_reports, configure_simulcast_extension_headers,
    configure_twcc_receiver_only, configure_twcc_sender_only,
};
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_OPUS, MIME_TYPE_VP8};
use rtc::peer_connection::transport::RTCIceCandidateType;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use webrtc::data_channel::DataChannel;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceGatheringState, RTCIceServer,
    RTCPeerConnectionState, Registry, SettingEngine, SettingEngineBuilder,
};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit, RtpSender};

use super::IceConfig;
use super::RemovePeerOutcome;
use super::media::{MediaGenerationDecision, MediaInfo, MediaProfile};
use super::message::CascadeInfo;
use super::publish::PublishRTCPeerConnection;
use super::stats::{MediaStats, StreamSample};
use super::subscribe::SubscribeRTCPeerConnection;
use super::subscribe_feedback::SubscribeFeedbackInterceptor;
#[cfg(feature = "source")]
use super::subscribe_quality::{self, SubscribeQualityInterceptor};
use super::track::{PublishTrackRemote, SharedManualTwccFeedback};

const CLOSED_SESSION_TTL_MS: i64 = 30_000;

fn video_rtcp_feedback() -> Vec<rtc::rtp_transceiver::rtp_sender::RTCPFeedback> {
    vec![
        rtc::rtp_transceiver::rtp_sender::RTCPFeedback::default()
            .with_typ("goog-remb".to_string())
            .with_parameter("".to_string()),
        rtc::rtp_transceiver::rtp_sender::RTCPFeedback::default()
            .with_typ("transport-cc".to_string())
            .with_parameter("".to_string()),
        rtc::rtp_transceiver::rtp_sender::RTCPFeedback::default()
            .with_typ("ccm".to_string())
            .with_parameter("fir".to_string()),
        rtc::rtp_transceiver::rtp_sender::RTCPFeedback::default()
            .with_typ("nack".to_string())
            .with_parameter("".to_string()),
        rtc::rtp_transceiver::rtp_sender::RTCPFeedback::default()
            .with_typ("nack".to_string())
            .with_parameter("pli".to_string()),
    ]
}
fn ensure_video_rtcp_feedback(codec: &mut RTCRtpCodec) {
    for feedback in video_rtcp_feedback() {
        if !codec.rtcp_feedback.iter().any(|existing| {
            existing.typ == feedback.typ && existing.parameter == feedback.parameter
        }) {
            codec.rtcp_feedback.push(feedback);
        }
    }
}

fn format_codec_for_log(codec: &RTCRtpCodec) -> String {
    format!(
        "{}/{}/channels={}/fmtp={}",
        codec.mime_type, codec.clock_rate, codec.channels, codec.sdp_fmtp_line
    )
}

#[derive(Clone)]
struct PublishPeerHandler {
    internal: std::sync::Weak<PeerForwardInternal>,
    /// The handler's own publish peer, filled by `set_peer` once the peer is
    /// built. Events are attributed to *this* peer rather than whatever
    /// publisher is current: after an override replace, the incumbent's late
    /// events must not tear down — or register data channels onto — the new
    /// session.
    peer: Arc<Mutex<Option<std::sync::Weak<dyn PeerConnection>>>>,
    gather_complete: Arc<Notify>,
    connection_state_tx: watch::Sender<RTCPeerConnectionState>,
}

impl PublishPeerHandler {
    async fn set_peer(&self, peer: std::sync::Weak<dyn PeerConnection>) {
        *self.peer.lock().await = Some(peer);
    }

    async fn own_peer(&self) -> Option<Arc<dyn PeerConnection>> {
        self.peer.lock().await.clone().and_then(|w| w.upgrade())
    }
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PublishPeerHandler {
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.connection_state_tx.send(state);
        if let Some(internal) = self.internal.upgrade() {
            internal.send_event();

            if let Some(pc) = self.own_peer().await {
                info!(
                    "[{}] [publish] connection state changed: {}",
                    internal.stream, state
                );
                match state {
                    RTCPeerConnectionState::Failed => {
                        spawn_failed_teardown(
                            internal.stream.clone(),
                            "publish",
                            &pc,
                            &self.internal,
                        );
                    }
                    RTCPeerConnectionState::Disconnected => {
                        // ICE may recover on its own; surface the blind spot
                        // and bound the wait — the watchdog closes the peer
                        // if it never recovers.
                        warn!(
                            "[{}] [publish] connection disconnected; waiting for recovery or failure",
                            internal.stream
                        );
                        spawn_disconnected_watchdog(
                            internal.stream.clone(),
                            "publish",
                            &self.connection_state_tx,
                            &pc,
                            &self.internal,
                        );
                    }
                    RTCPeerConnectionState::Closed => {
                        let _ = internal.remove_publish(pc).await;
                    }
                    _ => {}
                }
            }
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if let Some(internal) = self.internal.upgrade() {
            // Only accept tracks while a publish peer is still alive; a late
            // `on_track` from a torn-down publisher is dropped here. (A track
            // arriving mid-replace is attributed to the new session — see
            // `publish_session_id`.)
            let publish_peer_alive = internal
                .publish_peer_ref
                .lock()
                .await
                .as_ref()
                .and_then(|w| w.upgrade())
                .is_some();
            if publish_peer_alive {
                let _ = internal.publish_track_up(track).await;
            }
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let pc = self.own_peer().await;
        if let (Some(internal), Some(pc)) = (self.internal.upgrade(), pc) {
            let _ = internal.publish_data_channel(pc, dc, true).await;
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            info!("publish ICE gathering complete");
            self.gather_complete.notify_one();
        }
    }
}

pub(crate) const PUBLISH_CONNECTED_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(15);

pub(crate) async fn wait_for_peer_connected(
    mut peer_state_rx: watch::Receiver<RTCPeerConnectionState>,
    timeout: std::time::Duration,
    context: &str,
) -> Result<()> {
    let wait = async {
        loop {
            let state = *peer_state_rx.borrow_and_update();
            match state {
                RTCPeerConnectionState::Connected => return Ok(()),
                RTCPeerConnectionState::Failed
                | RTCPeerConnectionState::Closed
                | RTCPeerConnectionState::Disconnected => {
                    return Err(AppError::throw(format!(
                        "{context}: peer closed before Connected: state={state}"
                    )));
                }
                _ => {}
            }

            peer_state_rx.changed().await.map_err(|_| {
                AppError::throw(format!(
                    "{context}: peer connection state channel closed before Connected"
                ))
            })?;
        }
    };

    tokio::time::timeout(timeout, wait).await.map_err(|_| {
        AppError::throw(format!(
            "{context}: timed out waiting for PeerConnection Connected after {:?}",
            timeout
        ))
    })?
}

/// How long a peer may stay `Disconnected` before we stop waiting for ICE
/// recovery and close it. Teardown does NOT follow a `Closed` event —
/// `close()` aborts the webrtc driver, so the watchdog removes the session
/// directly after closing.
const DISCONNECTED_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Give a `Disconnected` peer time to recover (transient network blip, ICE
/// restart); if it is still disconnected when the grace expires, close it and
/// remove the session directly. The direct removal is load-bearing: webrtc's
/// `close()` aborts the driver task, so the `Closed` state event that would
/// normally drive session removal is never emitted, and without this the
/// session lingers as a zombie in `Disconnected` forever. Both `remove_*`
/// paths are idempotent no-ops if the `Closed` event did get delivered first.
fn spawn_disconnected_watchdog(
    stream: String,
    role: &'static str,
    connection_state_tx: &watch::Sender<RTCPeerConnectionState>,
    peer: &Arc<dyn PeerConnection>,
    internal: &std::sync::Weak<PeerForwardInternal>,
) {
    let mut state_rx = connection_state_tx.subscribe();
    let connection_state_tx = connection_state_tx.clone();
    let peer = Arc::downgrade(peer);
    let internal = internal.clone();
    tokio::spawn(async move {
        let wait = async {
            while matches!(*state_rx.borrow(), RTCPeerConnectionState::Disconnected) {
                if state_rx.changed().await.is_err() {
                    break;
                }
            }
        };
        // A timeout means the state never left Disconnected during the grace.
        if tokio::time::timeout(DISCONNECTED_CLOSE_TIMEOUT, wait)
            .await
            .is_err()
        {
            warn!(
                "[{}] [{}] connection still disconnected after {}s, closing",
                stream,
                role,
                DISCONNECTED_CLOSE_TIMEOUT.as_secs()
            );
            if let Some(peer) = peer.upgrade() {
                let _ = peer.close().await;
                let _ = connection_state_tx.send(RTCPeerConnectionState::Closed);
                if let Some(internal) = internal.upgrade() {
                    let result = match role {
                        "publish" => internal.remove_publish(peer).await,
                        "subscribe" => internal.remove_subscribe(peer).await,
                        other => {
                            warn!(
                                "[{}] [{}] unknown watchdog role, no session removed",
                                stream, other
                            );
                            return;
                        }
                    };
                    if let Err(err) = result {
                        warn!(
                            "[{}] [{}] watchdog session removal error: {:?}",
                            stream, role, err
                        );
                    }
                }
            }
        }
    });
}

/// Backstop for sessions that never reach `Connected` at all: the `Failed`
/// and `Disconnected` paths only fire once ICE actually ran, so a client
/// that dies after the answer but before connectivity checks would
/// otherwise sit in `New`/`Connecting` forever — pinning the stream against
/// both auto-delete reapers and, for a publisher, rejecting every later
/// publisher with 409. Once the state leaves New/Connecting in any
/// direction (`Connected`, `Failed`, `Closed`, or `Disconnected`, which its
/// own watchdog bounds), this task exits quietly.
fn spawn_establish_watchdog(
    stream: String,
    role: &'static str,
    connection_state_tx: &watch::Sender<RTCPeerConnectionState>,
    peer: &Arc<dyn PeerConnection>,
    internal: &std::sync::Weak<PeerForwardInternal>,
) {
    let mut connection_state_rx = connection_state_tx.subscribe();
    let connection_state_tx = connection_state_tx.clone();
    let peer = Arc::downgrade(peer);
    let internal = internal.clone();
    tokio::spawn(async move {
        let established = async {
            while matches!(
                *connection_state_rx.borrow(),
                RTCPeerConnectionState::New | RTCPeerConnectionState::Connecting
            ) {
                if connection_state_rx.changed().await.is_err() {
                    break;
                }
            }
        };
        if tokio::time::timeout(PUBLISH_CONNECTED_TIMEOUT, established)
            .await
            .is_err()
        {
            warn!(
                "[{}] [{}] connection not established after {}s, closing",
                stream,
                role,
                PUBLISH_CONNECTED_TIMEOUT.as_secs()
            );
            if let Some(peer) = peer.upgrade() {
                let _ = peer.close().await;
                let _ = connection_state_tx.send(RTCPeerConnectionState::Closed);
                if let Some(internal) = internal.upgrade() {
                    // Idempotent no-op when another path already removed (or,
                    // for publish, replaced) the session.
                    let result = match role {
                        "publish" => internal.remove_publish(peer).await,
                        "subscribe" => internal.remove_subscribe(peer).await,
                        other => {
                            warn!(
                                "[{}] [{}] unknown watchdog role, no session removed",
                                stream, other
                            );
                            return;
                        }
                    };
                    if let Err(err) = result {
                        warn!(
                            "[{}] [{}] establish watchdog session removal error: {:?}",
                            stream, role, err
                        );
                    }
                }
            }
        }
    });
}

/// Teardown for a peer whose connection went `Failed`. Runs on a detached
/// task because the connection-state callback executes on the webrtc driver
/// task and `close()` aborts that very task: awaiting the session removal
/// inline after `close()` would let the self-abort silently cancel it on the
/// next yield (lock contention is enough), leaking a zombie session.
/// Removal is direct because `close()` never emits the `Closed` event; both
/// `remove_*` paths are idempotent no-ops if another path got there first.
fn spawn_failed_teardown(
    stream: String,
    role: &'static str,
    peer: &Arc<dyn PeerConnection>,
    internal: &std::sync::Weak<PeerForwardInternal>,
) {
    let peer = Arc::downgrade(peer);
    let internal = internal.clone();
    tokio::spawn(async move {
        let Some(peer) = peer.upgrade() else {
            return;
        };
        let _ = peer.close().await;
        if let Some(internal) = internal.upgrade() {
            let result = match role {
                "publish" => internal.remove_publish(peer).await,
                "subscribe" => internal.remove_subscribe(peer).await,
                other => {
                    warn!(
                        "[{}] [{}] unknown teardown role, no session removed",
                        stream, other
                    );
                    return;
                }
            };
            if let Err(err) = result {
                warn!(
                    "[{}] [{}] failed-peer teardown error: {:?}",
                    stream, role, err
                );
            }
        }
    });
}

#[derive(Clone)]
struct SubscribePeerHandler {
    internal: std::sync::Weak<PeerForwardInternal>,
    peer: Arc<Mutex<Option<std::sync::Weak<dyn PeerConnection>>>>,
    gather_complete: Arc<Notify>,
    connection_state_tx: watch::Sender<RTCPeerConnectionState>,
}

impl SubscribePeerHandler {
    fn new(
        internal: std::sync::Weak<PeerForwardInternal>,
        gather_complete: Arc<Notify>,
        connection_state_tx: watch::Sender<RTCPeerConnectionState>,
    ) -> Self {
        Self {
            internal,
            peer: Arc::new(Mutex::new(None)),
            gather_complete,
            connection_state_tx,
        }
    }

    async fn set_peer(&self, peer: std::sync::Weak<dyn PeerConnection>) {
        *self.peer.lock().await = Some(peer);
    }
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for SubscribePeerHandler {
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.connection_state_tx.send(state);
        let pc = self.peer.lock().await.clone().and_then(|w| w.upgrade());
        if let Some(internal) = self.internal.upgrade() {
            internal.send_event();
            if let Some(pc) = pc {
                info!(
                    "[{}] [subscribe] connection state changed: {}",
                    internal.stream, state
                );
                match state {
                    RTCPeerConnectionState::Failed => {
                        spawn_failed_teardown(
                            internal.stream.clone(),
                            "subscribe",
                            &pc,
                            &self.internal,
                        );
                    }
                    RTCPeerConnectionState::Disconnected => {
                        // ICE may recover on its own; surface the blind spot
                        // and bound the wait — the watchdog closes the peer
                        // if it never recovers.
                        warn!(
                            "[{}] [subscribe] connection disconnected; waiting for recovery or failure",
                            internal.stream
                        );
                        spawn_disconnected_watchdog(
                            internal.stream.clone(),
                            "subscribe",
                            &self.connection_state_tx,
                            &pc,
                            &self.internal,
                        );
                    }
                    RTCPeerConnectionState::Closed => {
                        let _ = internal.remove_subscribe(pc).await;
                    }
                    _ => {}
                }
            }
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let pc = self.peer.lock().await.clone().and_then(|w| w.upgrade());
        if let (Some(internal), Some(_pc)) = (self.internal.upgrade(), pc) {
            let kind = track.kind().await;
            let ssrcs = track.ssrcs().await;
            info!(
                "[{}] [subscribe] on_track: kind={}, ssrcs={:?}, id={}",
                internal.stream,
                kind,
                ssrcs,
                track.track_id().await
            );
            // Subscribe peer is sendonly — incoming tracks from the remote
            // are unexpected but logged for debugging.
        }
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        let pc = self.peer.lock().await.clone().and_then(|w| w.upgrade());
        if let (Some(internal), Some(pc)) = (self.internal.upgrade(), pc) {
            let _ = internal.subscribe_data_channel(pc, dc, true).await;
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            info!("subscribe ICE gathering complete");
            self.gather_complete.notify_one();
        }
    }
}

// RtcpEgressProbeInterceptor: counts outgoing RTCP packet types from the
// interceptor chain (TwccReceiver, RtcpReports, NackResponder).  This probe
// answers the question: "is liveion really sending TransportLayerCC feedback
// back to the WHIP publisher?"  It is registered as the outermost interceptor
// layer in the publish peer chain so it sees every RTCP packet before it hits
// the wire (ICE/DTLS/SRTP).
mod rtcp_egress_probe {
    use crate::metrics;
    use rtc::interceptor::StreamInfo;
    use rtc::interceptor::{Packet, TaggedInterceptorEvent, TaggedPacket};
    use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
    use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
    use rtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
    use rtc::rtcp::receiver_report::ReceiverReport;
    use rtc::rtcp::sender_report::SenderReport;
    use rtc::rtcp::transport_feedbacks::transport_layer_cc::TransportLayerCc;
    use rtc::rtcp::transport_feedbacks::transport_layer_nack::TransportLayerNack;
    use rtc_shared::error::Error;
    use sansio::Protocol;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicU64;

    pub(crate) struct Counters {
        pub transport_layer_cc: AtomicU64,
        pub receiver_report: AtomicU64,
        pub sender_report: AtomicU64,
        pub pli: AtomicU64,
        pub fir: AtomicU64,
        pub nack: AtomicU64,
        pub remb: AtomicU64,
        pub poll_write_calls: AtomicU64,
        pub poll_write_non_empty: AtomicU64,
        pub poll_write_rtp: AtomicU64,
        pub other: AtomicU64,
        pub last_twcc_time: std::sync::Mutex<Option<std::time::Instant>>,
    }

    impl Counters {
        pub fn new() -> Self {
            Self {
                transport_layer_cc: AtomicU64::new(0),
                receiver_report: AtomicU64::new(0),
                sender_report: AtomicU64::new(0),
                pli: AtomicU64::new(0),
                fir: AtomicU64::new(0),
                nack: AtomicU64::new(0),
                remb: AtomicU64::new(0),
                poll_write_calls: AtomicU64::new(0),
                poll_write_non_empty: AtomicU64::new(0),
                poll_write_rtp: AtomicU64::new(0),
                other: AtomicU64::new(0),
                last_twcc_time: std::sync::Mutex::new(None),
            }
        }

        fn classify(pkt: &dyn rtc::rtcp::packet::Packet) -> Option<RtcpType> {
            let any = pkt.as_any();
            if let Some(twcc) = any.downcast_ref::<TransportLayerCc>() {
                Some(RtcpType::Twcc(TwccInfo {
                    sender_ssrc: twcc.sender_ssrc,
                    media_ssrc: twcc.media_ssrc,
                    base_seq: twcc.base_sequence_number,
                    status_count: twcc.packet_status_count,
                }))
            } else if any.downcast_ref::<ReceiverReport>().is_some() {
                Some(RtcpType::ReceiverReport)
            } else if any.downcast_ref::<SenderReport>().is_some() {
                Some(RtcpType::SenderReport)
            } else if any.downcast_ref::<PictureLossIndication>().is_some() {
                Some(RtcpType::Pli)
            } else if any.downcast_ref::<FullIntraRequest>().is_some() {
                Some(RtcpType::Fir)
            } else if any.downcast_ref::<TransportLayerNack>().is_some() {
                Some(RtcpType::Nack)
            } else if any
                .downcast_ref::<ReceiverEstimatedMaximumBitrate>()
                .is_some()
            {
                Some(RtcpType::Remb)
            } else {
                None
            }
        }

        pub fn tally(&self, pkts: &[Box<dyn rtc::rtcp::packet::Packet>], stream: &str) {
            // Mirror every packet into the server-wide Prometheus counter
            // (`direction="to_publisher"`); the per-stream atomics below stay
            // for the trace-level debug snapshot.
            for pkt in pkts {
                match Self::classify(pkt.as_ref()) {
                    Some(RtcpType::Twcc(info)) => {
                        metrics::RTCP_PACKETS_TOTAL
                            .with_label_values(&["to_publisher", "twcc"])
                            .inc();
                        let cnt = self
                            .transport_layer_cc
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                            + 1;
                        *self.last_twcc_time.lock().unwrap() = Some(std::time::Instant::now());
                        tracing::trace!(
                            "[{}] [rtcp-egress-probe] outgoing TWCC feedback count={} sender_ssrc={} media_ssrc={} base_seq={} status_count={}",
                            stream,
                            cnt,
                            info.sender_ssrc,
                            info.media_ssrc,
                            info.base_seq,
                            info.status_count,
                        );
                    }
                    Some(RtcpType::ReceiverReport) => {
                        metrics::RTCP_PACKETS_TOTAL
                            .with_label_values(&["to_publisher", "rr"])
                            .inc();
                        self.receiver_report
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Some(RtcpType::SenderReport) => {
                        metrics::RTCP_PACKETS_TOTAL
                            .with_label_values(&["to_publisher", "sr"])
                            .inc();
                        self.sender_report
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Some(RtcpType::Pli) => {
                        metrics::RTCP_PACKETS_TOTAL
                            .with_label_values(&["to_publisher", "pli"])
                            .inc();
                        self.pli.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Some(RtcpType::Fir) => {
                        metrics::RTCP_PACKETS_TOTAL
                            .with_label_values(&["to_publisher", "fir"])
                            .inc();
                        self.fir.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Some(RtcpType::Nack) => {
                        metrics::RTCP_PACKETS_TOTAL
                            .with_label_values(&["to_publisher", "nack"])
                            .inc();
                        self.nack.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    Some(RtcpType::Remb) => {
                        metrics::RTCP_PACKETS_TOTAL
                            .with_label_values(&["to_publisher", "remb"])
                            .inc();
                        self.remb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    None => {
                        metrics::RTCP_PACKETS_TOTAL
                            .with_label_values(&["to_publisher", "other"])
                            .inc();
                        self.other
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }
        }

        pub fn snapshot(&self) -> EgressSnapshot {
            EgressSnapshot {
                twcc: self
                    .transport_layer_cc
                    .load(std::sync::atomic::Ordering::Relaxed),
                rr: self
                    .receiver_report
                    .load(std::sync::atomic::Ordering::Relaxed),
                sr: self
                    .sender_report
                    .load(std::sync::atomic::Ordering::Relaxed),
                pli: self.pli.load(std::sync::atomic::Ordering::Relaxed),
                fir: self.fir.load(std::sync::atomic::Ordering::Relaxed),
                nack: self.nack.load(std::sync::atomic::Ordering::Relaxed),
                remb: self.remb.load(std::sync::atomic::Ordering::Relaxed),
                poll_write_calls: self
                    .poll_write_calls
                    .load(std::sync::atomic::Ordering::Relaxed),
                poll_write_non_empty: self
                    .poll_write_non_empty
                    .load(std::sync::atomic::Ordering::Relaxed),
                poll_write_rtp: self
                    .poll_write_rtp
                    .load(std::sync::atomic::Ordering::Relaxed),
                other: self.other.load(std::sync::atomic::Ordering::Relaxed),
                last_twcc: self.last_twcc_time.lock().unwrap().map(|t| t.elapsed()),
            }
        }
    }

    pub(crate) struct EgressSnapshot {
        pub twcc: u64,
        pub rr: u64,
        pub sr: u64,
        pub pli: u64,
        pub fir: u64,
        pub nack: u64,
        pub remb: u64,
        pub poll_write_calls: u64,
        pub poll_write_non_empty: u64,
        pub poll_write_rtp: u64,
        pub other: u64,
        pub last_twcc: Option<std::time::Duration>,
    }

    enum RtcpType {
        Twcc(TwccInfo),
        ReceiverReport,
        SenderReport,
        Pli,
        Fir,
        Nack,
        Remb,
    }

    struct TwccInfo {
        sender_ssrc: u32,
        media_ssrc: u32,
        base_seq: u16,
        status_count: u16,
    }

    /// RtcpEgressProbe occupies the wire-most slot of the publish peer chain,
    /// so its poll_write sees every RTCP packet the generators (TwccReceiver,
    /// RtcpReports, the NACK chain) produced before it leaves for the network.
    ///
    /// This interceptor is implemented manually (without derive macros)
    /// because rtc-interceptor-derive's proc macros generate references to
    /// crate-internal paths (shared::error::Error, sansio::Protocol) that
    /// require sansio + rtc-interceptor as direct dependencies.  We already
    /// add those deps, but the generated code can still have path resolution
    /// issues in external crates.  The manual impl is minimal and avoids
    /// the derive dependency entirely.
    pub(crate) struct RtcpEgressProbe {
        stream: String,
        counters: std::sync::Arc<Counters>,
        native_twcc_bound: Arc<AtomicBool>,
        read_queue: std::collections::VecDeque<TaggedPacket>,
        write_queue: std::collections::VecDeque<TaggedPacket>,
    }

    impl RtcpEgressProbe {
        pub fn new(
            stream: String,
            counters: std::sync::Arc<Counters>,
            native_twcc_bound: Arc<AtomicBool>,
        ) -> Self {
            Self {
                stream,
                counters,
                native_twcc_bound,
                read_queue: std::collections::VecDeque::new(),
                write_queue: std::collections::VecDeque::new(),
            }
        }
    }

    // --- sansio::Protocol impl: pass-through queues, tallying egress RTCP ---
    impl Protocol<TaggedPacket, TaggedPacket, TaggedInterceptorEvent> for RtcpEgressProbe {
        type Rout = TaggedPacket;
        type Wout = TaggedPacket;
        type Eout = TaggedInterceptorEvent;
        type Time = std::time::Instant;
        type Error = Error;

        fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.read_queue.push_back(msg);
            Ok(())
        }
        fn poll_read(&mut self) -> Option<TaggedPacket> {
            self.read_queue.pop_front()
        }
        fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
            self.write_queue.push_back(msg);
            Ok(())
        }
        fn poll_write(&mut self) -> Option<TaggedPacket> {
            let cnt = self
                .counters
                .poll_write_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            let out = self.write_queue.pop_front();
            if let Some(tagged) = &out {
                self.counters
                    .poll_write_non_empty
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                match &tagged.message.packet {
                    Packet::Rtcp(pkts) => {
                        self.counters.tally(pkts, &self.stream);
                    }
                    Packet::Rtp(_) => {
                        self.counters
                            .poll_write_rtp
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
            // This probe is useful when debugging RTCP egress, but it is too noisy for normal
            // debug logs while streams are active.
            if cnt % 3000 == 1 {
                let snap = self.counters.snapshot();
                tracing::trace!(
                    "[{}] [rtcp-egress-probe] poll_write_calls={} non_empty={} rtp={} twcc={} rr={} sr={} pli={} fir={} nack={} remb={} other={} last_twcc={:?}",
                    self.stream,
                    snap.poll_write_calls,
                    snap.poll_write_non_empty,
                    snap.poll_write_rtp,
                    snap.twcc,
                    snap.rr,
                    snap.sr,
                    snap.pli,
                    snap.fir,
                    snap.nack,
                    snap.remb,
                    snap.other,
                    snap.last_twcc,
                );
            }
            out
        }
        fn handle_event(&mut self, _evt: TaggedInterceptorEvent) -> Result<(), Error> {
            Ok(())
        }
        fn poll_event(&mut self) -> Option<TaggedInterceptorEvent> {
            None
        }
        fn handle_timeout(&mut self, _now: std::time::Instant) -> Result<(), Error> {
            Ok(())
        }
        fn poll_timeout(&mut self) -> Option<std::time::Instant> {
            None
        }
        fn close(&mut self, _now: std::time::Instant) -> Result<(), Error> {
            self.read_queue.clear();
            self.write_queue.clear();
            Ok(())
        }
    }

    // --- Interceptor impl: stream binds are only observed ---
    impl rtc::interceptor::Interceptor for RtcpEgressProbe {
        fn bind_local_stream(&mut self, _info: &StreamInfo) {}
        fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
        fn bind_remote_stream(&mut self, info: &StreamInfo) {
            let has_twcc = info
                .rtp_header_extensions
                .iter()
                .any(|e| e.uri.contains("transport-wide-cc"));
            if has_twcc {
                self.native_twcc_bound
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            tracing::trace!(
                "[{}] [rtcp-egress-probe] bind_remote_stream ssrc={} pt={} mime={} twcc_ext={} ext_count={}",
                self.stream,
                info.ssrc,
                info.payload_type,
                info.mime_type,
                has_twcc,
                info.rtp_header_extensions.len(),
            );
        }
        fn unbind_remote_stream(&mut self, info: &StreamInfo) {
            tracing::trace!(
                "[{}] [rtcp-egress-probe] unbind_remote_stream ssrc={}",
                self.stream,
                info.ssrc,
            );
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use rtc::rtcp::goodbye::Goodbye;

        #[test]
        fn tally_counts_every_kind() {
            let counters = Counters::new();
            let pkts: Vec<Box<dyn rtc::rtcp::packet::Packet>> = vec![
                Box::new(TransportLayerCc::default()),
                Box::new(ReceiverReport::default()),
                Box::new(SenderReport::default()),
                Box::new(
                    PictureLossIndication::default()
                        .with_sender_ssrc(0)
                        .with_media_ssrc(1),
                ),
                Box::new(
                    FullIntraRequest::default()
                        .with_sender_ssrc(0)
                        .with_media_ssrc(1)
                        .with_fir(vec![]),
                ),
                Box::new(TransportLayerNack::default()),
                Box::new(ReceiverEstimatedMaximumBitrate::default()),
                // Unclassified by the probe: lands in the "other" bucket.
                Box::new(Goodbye::default()),
            ];
            counters.tally(&pkts, "test");
            let snap = counters.snapshot();
            assert_eq!(snap.twcc, 1);
            assert_eq!(snap.rr, 1);
            assert_eq!(snap.sr, 1);
            assert_eq!(snap.pli, 1);
            assert_eq!(snap.fir, 1);
            assert_eq!(snap.nack, 1);
            assert_eq!(snap.remb, 1);
            assert_eq!(snap.other, 1);
        }
    }
}

pub(crate) struct PeerForwardInternal {
    #[cfg(feature = "usage")]
    pub(crate) usage: std::sync::Mutex<Option<Arc<crate::usage::Tracker>>>,
    pub(crate) stream: String,
    create_at: i64,
    publish_leave_at: RwLock<i64>,
    subscribe_leave_at: RwLock<i64>,
    publish: RwLock<Option<PublishRTCPeerConnection>>,
    pub(crate) publish_tracks: Arc<RwLock<Vec<PublishTrackRemote>>>,
    pub(crate) publish_tracks_change: broadcast::Sender<()>,
    pub(crate) publish_rtcp_channel: broadcast::Sender<(RtcpMessage, u32)>,
    pub(crate) subscribe_group: RwLock<Vec<SubscribeRTCPeerConnection>>,
    closed_publish_sessions: RwLock<Vec<SessionInfo>>,
    closed_subscribe_sessions: RwLock<Vec<SessionInfo>>,
    /// The stream-level cable hub: datachannel buses (anonymous default pair
    /// plus one per declared cable) and the cable <-> UDP bridges. Owned by
    /// the stream (Manager), so it survives a forward reset untouched.
    pub(crate) cables: Arc<crate::stream::cable::CableHub>,
    ice: IceConfig,
    /// Manager-wide lifecycle event bus; owned by `stream::manager::Manager`
    /// and shared with every forward.
    lifecycle_sender: broadcast::Sender<Event>,
    /// Weak reference to the publish peer, set before signaling via `set_publish_peer_ref`
    publish_peer_ref: Mutex<Option<std::sync::Weak<dyn PeerConnection>>>,
    publish_peer_state_rx: Mutex<Option<watch::Receiver<RTCPeerConnectionState>>>,
    /// Negotiated transport-wide-cc RTP header extension ID (0 = unknown/missing)
    negotiated_twcc_ext_id: std::sync::atomic::AtomicU8,
    /// RTCP egress counters from the probe interceptor (None until publish peer created)
    rtcp_egress_counters: std::sync::Mutex<Option<std::sync::Arc<rtcp_egress_probe::Counters>>>,
    /// Set to `true` by the publish interceptor (`RtcpEgressProbe`) once native
    /// TWCC receiver binding is active on any remote stream. `PeerForwardInternal`
    /// never reads this field directly — the `Arc` is cloned into the interceptor
    /// and `SharedManualTwccFeedback` so they can coordinate native vs. manual TWCC
    /// across the publish interceptor chain and all per-track TWCC senders.
    native_twcc_bound: Arc<AtomicBool>,
    /// Shared manual TWCC fallback for all tracks in a publish peer.
    manual_twcc_feedback: std::sync::Mutex<Option<SharedManualTwccFeedback>>,
    /// Per-subscriber RTCP quality counters (adaptive-bitrate feedback,
    /// issue #409).  Weak refs: a subscriber's stats die with its peer, so
    /// no deregistration hook is needed — `subscribe_quality()` purges.
    #[cfg(feature = "source")]
    subscribe_quality:
        std::sync::Mutex<Vec<std::sync::Weak<subscribe_quality::SubscribeRtcpStats>>>,
    media_generation_id: RwLock<u64>,
    last_publish_profile: RwLock<Option<MediaProfile>>,
    /// Stream-level media statistics. The manager's stats tick folds each
    /// track/session sample delta into these, so the cumulative counters
    /// stay monotonic across republishes and subscriber churn.
    stats_publish: MediaStats,
    stats_subscribe: MediaStats,
    /// Media counters of direct-tap consumers (output targets, RTSP pull
    /// clients) that bypass subscribe sessions (live777#474). Stored as
    /// per-instance entries so overlapping same-URL supervisors never clobber
    /// each other's counter; detach matches by `Arc::ptr_eq` and folds the
    /// un-sampled tail exactly once. std Mutex: never held across an await.
    tap_stats: std::sync::Mutex<Vec<Arc<MediaStats>>>,
    /// Effective strategy for this stream (global strategy merged with any
    /// per-stream override).
    pub(crate) strategy: api::strategy::Strategy,
}

#[cfg(feature = "cascade")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeadSessionOutcome {
    Evicted,
    Absent,
    StillHealthy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum IceDirection {
    Server,
    #[cfg_attr(not(feature = "cascade"), allow(dead_code))]
    Outgoing,
}

impl PeerForwardInternal {
    pub(crate) fn new(
        stream: impl ToString,
        ice: IceConfig,
        cables: Arc<crate::stream::cable::CableHub>,
        strategy: api::strategy::Strategy,
        lifecycle_sender: broadcast::Sender<Event>,
    ) -> Self {
        PeerForwardInternal {
            #[cfg(feature = "usage")]
            usage: Default::default(),
            stream: stream.to_string(),
            create_at: Utc::now().timestamp_millis(),
            publish_leave_at: RwLock::new(0),
            subscribe_leave_at: RwLock::new(Utc::now().timestamp_millis()),
            publish: RwLock::new(None),
            publish_tracks: Arc::new(RwLock::new(Vec::new())),
            publish_tracks_change: new_broadcast_channel!(16),
            publish_rtcp_channel: new_broadcast_channel!(48),
            subscribe_group: RwLock::new(Vec::new()),
            closed_publish_sessions: RwLock::new(Vec::new()),
            closed_subscribe_sessions: RwLock::new(Vec::new()),
            cables,
            ice,
            lifecycle_sender,
            publish_peer_ref: Mutex::new(None),
            publish_peer_state_rx: Mutex::new(None),
            negotiated_twcc_ext_id: AtomicU8::new(0),
            rtcp_egress_counters: std::sync::Mutex::new(None),
            native_twcc_bound: Arc::new(AtomicBool::new(false)),
            manual_twcc_feedback: std::sync::Mutex::new(None),
            #[cfg(feature = "source")]
            subscribe_quality: std::sync::Mutex::new(Vec::new()),
            media_generation_id: RwLock::new(0),
            last_publish_profile: RwLock::new(None),
            stats_publish: MediaStats::new(),
            stats_subscribe: MediaStats::new(),
            tap_stats: std::sync::Mutex::new(Vec::new()),
            strategy,
        }
    }

    #[cfg(feature = "cascade")]
    pub(crate) async fn evict_dead_publish_session(&self, session_id: &str) -> DeadSessionOutcome {
        {
            let publish = self.publish.read().await;
            match publish.as_ref() {
                Some(p) if p.id == session_id => {
                    if !matches!(
                        p.connection_state(),
                        RTCPeerConnectionState::Disconnected
                            | RTCPeerConnectionState::Failed
                            | RTCPeerConnectionState::Closed
                    ) {
                        return DeadSessionOutcome::StillHealthy;
                    }
                }
                _ => return DeadSessionOutcome::Absent,
            }
        }
        // Aggregated before the `publish` write lock, mirroring
        // `replace_publish` (lock order: `publish_tracks` before `publish`).
        let stats = self.current_publish_stats().await;
        let (old_peer, session_info) = {
            let mut publish = self.publish.write().await;
            let Some(current) = publish.as_ref() else {
                return DeadSessionOutcome::Absent;
            };
            if current.id != session_id {
                return DeadSessionOutcome::Absent;
            }
            if !matches!(
                current.connection_state(),
                RTCPeerConnectionState::Disconnected
                    | RTCPeerConnectionState::Failed
                    | RTCPeerConnectionState::Closed
            ) {
                return DeadSessionOutcome::StillHealthy;
            }
            let mut session_info = current.info(stats).await;
            session_info.state = RTCPeerConnectionState::Closed;
            session_info.leave_at = Utc::now().timestamp_millis();
            let old = publish.take().unwrap();
            (old.peer.clone(), session_info)
        };
        info!(
            "[{}] [publish] {} evicted: dead session",
            self.stream, session_id
        );
        // Close before cleanup, mirroring `replace_publish`: the close
        // re-enters `remove_publish` via the state handler, which is a no-op
        // because the session is already out of `publish`.
        let _ = old_peer.close().await;
        self.do_remove_publish_cleanup(session_info, SessionStopReason::Replaced)
            .await;
        DeadSessionOutcome::Evicted
    }

    #[cfg(feature = "cascade")]
    pub(crate) async fn evict_dead_subscribe_session(
        &self,
        session_id: &str,
    ) -> DeadSessionOutcome {
        let old = {
            let mut subscribe_group = self.subscribe_group.write().await;
            let Some(i) = subscribe_group.iter().position(|s| s.id == session_id) else {
                return DeadSessionOutcome::Absent;
            };
            if !matches!(
                subscribe_group[i].connection_state(),
                RTCPeerConnectionState::Disconnected
                    | RTCPeerConnectionState::Failed
                    | RTCPeerConnectionState::Closed
            ) {
                return DeadSessionOutcome::StillHealthy;
            }
            let old = subscribe_group.remove(i);
            let is_empty = subscribe_group.is_empty();
            drop(subscribe_group);
            if is_empty {
                *self.subscribe_leave_at.write().await = Utc::now().timestamp_millis();
            }
            old
        };
        let _ = old.peer.close().await;
        self.do_remove_subscribe_cleanup(&old, SessionStopReason::Replaced)
            .await;
        DeadSessionOutcome::Evicted
    }

    fn build_setting_engine(&self, direction: IceDirection) -> SettingEngine {
        let mut builder = SettingEngineBuilder::new()
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .with_lite(self.ice.ice_lite);
        if let Some(provider) = &self.ice.crypto_provider {
            builder = builder.with_crypto_provider(provider.clone());
        }
        let (udp_enabled, tcp_enabled) = match direction {
            IceDirection::Server => (
                self.ice.udp_mux.is_some() || !self.ice.ice_udp_addrs.is_empty(),
                self.ice.tcp_mux.is_some() || !self.ice.ice_tcp_addrs.is_empty(),
            ),
            IceDirection::Outgoing => (
                !self.ice.outgoing_ice.udp.is_empty(),
                !self.ice.outgoing_ice.tcp.is_empty(),
            ),
        };
        let mut network_types = Vec::new();
        if udp_enabled {
            network_types.push(NetworkType::Udp4);
            network_types.push(NetworkType::Udp6);
        }
        if tcp_enabled {
            network_types.push(NetworkType::Tcp4);
            network_types.push(NetworkType::Tcp6);
        }
        if !network_types.is_empty() {
            builder = builder.with_network_types(network_types);
        }
        // Intentionally applies to both server-facing and outgoing cascade legs.
        if !self.ice.ice_external_ips.is_empty() {
            let candidate_type = match self.ice.ice_external_ip_type {
                api::webrtc::IceExternalIpType::Host => RTCIceCandidateType::Host,
                api::webrtc::IceExternalIpType::Srflx => RTCIceCandidateType::Srflx,
            };
            builder = builder.with_nat_1to1_ips(self.ice.ice_external_ips.clone(), candidate_type);
        }
        builder.build()
    }

    fn effective_ice_servers(&self, direction: IceDirection) -> Vec<RTCIceServer> {
        // ICE Lite and server-side UDP-muxed sessions gather host candidates
        // only. An outgoing cascade has its own sockets and can still gather
        // srflx/relay candidates when full ICE is enabled.
        if self.ice.ice_lite || (direction == IceDirection::Server && self.ice.udp_mux.is_some()) {
            Vec::new()
        } else {
            self.ice.ice_servers.clone()
        }
    }

    fn apply_ice_transports(
        &self,
        builder: PeerConnectionBuilder,
        direction: IceDirection,
    ) -> PeerConnectionBuilder {
        match direction {
            IceDirection::Server => {
                let builder = match &self.ice.udp_mux {
                    Some(mux) => builder.with_udp_mux(mux.clone()),
                    None if !self.ice.ice_udp_addrs.is_empty() => {
                        builder.with_udp_addrs(self.ice.ice_udp_addrs.clone())
                    }
                    None => builder,
                };
                match &self.ice.tcp_mux {
                    Some(mux) => builder.with_tcp_mux(mux.clone()),
                    None if !self.ice.ice_tcp_addrs.is_empty() => {
                        builder.with_tcp_addrs(self.ice.ice_tcp_addrs.clone())
                    }
                    None => builder,
                }
            }
            IceDirection::Outgoing => {
                let builder = if self.ice.outgoing_ice.udp.is_empty() {
                    builder
                } else {
                    builder.with_udp_addrs(self.ice.outgoing_ice.udp.clone())
                };
                if self.ice.outgoing_ice.tcp.is_empty() {
                    builder
                } else {
                    builder.with_tcp_addrs(self.ice.outgoing_ice.tcp.clone())
                }
            }
        }
    }

    pub(crate) async fn info(&self) -> ForwardInfo {
        let mut subscribe_session_infos = vec![];
        let subscribe_group = self.subscribe_group.read().await;

        for subscribe in subscribe_group.iter() {
            subscribe_session_infos.push(subscribe.info().await);
        }

        let publish_tracks = self.publish_tracks.read().await;

        #[cfg(feature = "source")]
        let has_virtual_publisher = publish_tracks
            .iter()
            .any(|track| matches!(track, PublishTrackRemote::Virtual(_)));

        #[cfg(not(feature = "source"))]
        let has_virtual_publisher = false;

        let publish_track_stats = Self::aggregate_publish_stats(&publish_tracks);

        let publish_session_info = match self.publish.read().await.as_ref() {
            Some(publish) => Some(publish.info(publish_track_stats.clone()).await),
            None => None,
        };

        let effective_publish_session_info =
            if publish_session_info.is_none() && has_virtual_publisher {
                Some(SessionInfo {
                    id: super::VIRTUAL_SOURCE_SESSION.to_string(),
                    create_at: self.create_at,
                    leave_at: 0,
                    state: RTCPeerConnectionState::Connected,
                    cascade: None,
                    has_data_channel: false,
                    stats: publish_track_stats,
                })
            } else {
                publish_session_info
            };

        let now = Utc::now().timestamp_millis();
        let closed_publish_sessions = self.closed_publish_sessions.read().await;
        let recent_closed_publish: Vec<SessionInfo> = closed_publish_sessions
            .iter()
            .filter(|s| now - s.leave_at < CLOSED_SESSION_TTL_MS)
            .cloned()
            .collect();
        drop(closed_publish_sessions);

        let closed_subscribe_sessions = self.closed_subscribe_sessions.read().await;
        let recent_closed_subscribe: Vec<SessionInfo> = closed_subscribe_sessions
            .iter()
            .filter(|s| now - s.leave_at < CLOSED_SESSION_TTL_MS)
            .cloned()
            .collect();
        drop(closed_subscribe_sessions);

        for closed in recent_closed_subscribe.iter() {
            if !subscribe_session_infos.iter().any(|s| s.id == closed.id) {
                subscribe_session_infos.push(closed.clone());
            }
        }

        let final_publish_session_info = effective_publish_session_info.or_else(|| {
            recent_closed_publish
                .iter()
                .max_by_key(|s| s.leave_at)
                .cloned()
        });

        ForwardInfo {
            id: self.stream.clone(),
            create_at: self.create_at,
            publish_leave_at: *self.publish_leave_at.read().await,
            subscribe_leave_at: *self.subscribe_leave_at.read().await,
            publish_session_info: final_publish_session_info,
            subscribe_session_infos,
            codecs: publish_tracks.iter().map(|track| track.codec()).collect(),
            has_virtual_publisher,
            stats: self.stream_stats(&publish_tracks, &subscribe_group),
        }
    }

    /// Stream-level totals: the folded (monotonic) counters plus each live
    /// flow's un-sampled tail, so they line up exactly with the per-session
    /// counters between stats ticks. Bitrates stay as of the last sample.
    fn stream_stats(
        &self,
        publish_tracks: &[PublishTrackRemote],
        subscribe_group: &[SubscribeRTCPeerConnection],
    ) -> api::response::StreamStats {
        let mut publish = self.stats_publish.snapshot();
        for track in publish_tracks.iter() {
            let (bytes, packets) = track.stats().unsampled();
            publish.bytes += bytes;
            publish.packets += packets;
        }
        let mut subscribe = self.stats_subscribe.snapshot();
        for session in subscribe_group.iter() {
            let (bytes, packets) = session.stats.unsampled();
            subscribe.bytes += bytes;
            subscribe.packets += packets;
        }
        for stats in self
            .tap_stats
            .lock()
            .expect("tap stats lock poisoned")
            .iter()
        {
            let (bytes, packets) = stats.unsampled();
            subscribe.bytes += bytes;
            subscribe.packets += packets;
        }
        api::response::StreamStats { publish, subscribe }
    }

    /// Publish-session media counters are the sum of its tracks: a real
    /// WHIP publisher owns all `Real` tracks, a configured source owns all
    /// `Virtual` ones, and the two never mix.
    fn aggregate_publish_stats(publish_tracks: &[PublishTrackRemote]) -> api::response::Stats {
        let mut acc = api::response::Stats::default();
        for track in publish_tracks.iter() {
            let snap = track.stats().snapshot();
            acc.bytes += snap.bytes;
            acc.packets += snap.packets;
            acc.bitrate += snap.bitrate;
        }
        acc
    }

    fn aggregate_subscribe_bitrate(subscribe_group: &[SubscribeRTCPeerConnection]) -> u64 {
        subscribe_group
            .iter()
            .map(|session| session.stats.snapshot().bitrate)
            .sum()
    }

    #[cfg(feature = "source")]
    pub(crate) fn set_publish_bitrate_from_tracks(&self, publish_tracks: &[PublishTrackRemote]) {
        self.stats_publish
            .set_bitrate(Self::aggregate_publish_stats(publish_tracks).bitrate);
    }

    /// Aggregate the current publish-track counters under a fresh read
    /// lock. Lock order note: this acquires `publish_tracks` on its own and
    /// must never be called while holding the `publish` lock (the
    /// established order is `publish_tracks` before `publish`, see
    /// [`PeerForwardInternal::info`]).
    async fn current_publish_stats(&self) -> api::response::Stats {
        let publish_tracks = self.publish_tracks.read().await;
        Self::aggregate_publish_stats(&publish_tracks)
    }

    /// Sample all per-track/per-session counters: refresh their bitrates,
    /// fold the byte/packet deltas into the stream-level totals (which stay
    /// monotonic across republishes and subscriber churn), and report the
    /// live session counts. The returned [`StreamSample`] feeds both the
    /// server-wide and the per-stream Prometheus series.
    pub(crate) async fn sample_stats(&self) -> StreamSample {
        let mut result = StreamSample::default();
        let mut in_packets = 0u64;
        let mut in_bitrate = 0u64;
        {
            let publish_tracks = self.publish_tracks.read().await;
            for track in publish_tracks.iter() {
                let sample = track.stats().sample();
                result.deltas.inbound += sample.bytes;
                in_packets += sample.packets;
                in_bitrate += sample.bitrate;
            }
            // Virtual (source) publishers own tracks but no publish peer.
            let publisher_attached =
                !publish_tracks.is_empty() || self.publish.read().await.is_some();
            result.publishers = publisher_attached as u64;
        }
        self.stats_publish
            .add_delta(result.deltas.inbound, in_packets);
        self.stats_publish.set_bitrate(in_bitrate);

        let mut out_packets = 0u64;
        let mut out_bitrate = 0u64;
        {
            let subscribe_group = self.subscribe_group.read().await;
            result.subscribers = subscribe_group.len() as u64;
            for subscribe in subscribe_group.iter() {
                let sample = subscribe.stats.sample();
                result.deltas.outbound += sample.bytes;
                out_packets += sample.packets;
                out_bitrate += sample.bitrate;
            }
        }
        // Direct-tap consumers (targets, RTSP pulls) bypass subscribe
        // sessions; their counters ride the same outbound totals.
        {
            let taps = self.tap_stats.lock().expect("tap stats lock poisoned");
            for stats in taps.iter() {
                let sample = stats.sample();
                result.deltas.outbound += sample.bytes;
                out_packets += sample.packets;
                out_bitrate += sample.bitrate;
            }
        }
        self.stats_subscribe
            .add_delta(result.deltas.outbound, out_packets);
        self.stats_subscribe.set_bitrate(out_bitrate);

        result
    }

    /// Fold the un-sampled tail of departing publish tracks into the stream
    /// total and the server-wide metric, so the cumulative counters lose
    /// nothing between the last stats tick and the removal.
    pub(crate) fn fold_publish_tracks_final(&self, tracks: &[PublishTrackRemote]) {
        let mut bytes = 0u64;
        let mut packets = 0u64;
        for track in tracks {
            let sample = track.stats().sample();
            bytes += sample.bytes;
            packets += sample.packets;
        }
        self.stats_publish.add_delta(bytes, packets);
        if bytes > 0 {
            metrics::RTP_BYTES_TOTAL
                .with_label_values(&["in"])
                .inc_by(bytes);
            metrics::STREAM_RTP_BYTES_TOTAL
                .with_label_values(&[self.stream.as_str(), "in"])
                .inc_by(bytes);
        }
    }

    async fn refresh_subscribe_bitrate(&self) {
        let subscribe_group = self.subscribe_group.read().await;
        let tap_bitrate: u64 = self
            .tap_stats
            .lock()
            .expect("tap stats lock poisoned")
            .iter()
            .map(|stats| stats.snapshot().bitrate)
            .sum();
        self.stats_subscribe
            .set_bitrate(Self::aggregate_subscribe_bitrate(&subscribe_group) + tap_bitrate);
    }

    /// Fold a departing subscriber's un-sampled tail into the stream total
    /// and the server-wide metric; see [`Self::fold_publish_tracks_final`].
    fn fold_subscribe_final(&self, subscribe: &SubscribeRTCPeerConnection) {
        let sample = subscribe.stats.sample();
        self.stats_subscribe.add_delta(sample.bytes, sample.packets);
        if sample.bytes > 0 {
            metrics::RTP_BYTES_TOTAL
                .with_label_values(&["out"])
                .inc_by(sample.bytes);
            metrics::STREAM_RTP_BYTES_TOTAL
                .with_label_values(&[self.stream.as_str(), "out"])
                .inc_by(sample.bytes);
        }
    }

    /// Register a direct-tap consumer's counter. Re-registering the same
    /// `Arc` instance is a no-op; distinct instances (e.g. overlapping
    /// same-URL supervisors) coexist without clobbering each other. The tick's
    /// `sample_stats` folds deltas into the stream's outbound totals like any
    /// subscriber's.
    #[cfg(any(feature = "target-rtp", feature = "target-rtsp"))]
    pub(crate) fn add_tap_stats(&self, stats: Arc<MediaStats>) {
        let mut taps = self.tap_stats.lock().expect("tap stats lock poisoned");
        if !taps.iter().any(|existing| Arc::ptr_eq(existing, &stats)) {
            taps.push(stats);
        }
    }

    /// Detach a direct-tap consumer matching the registered `MediaStats`
    /// instance, fold its un-sampled tail exactly once, and refresh the
    /// aggregate subscribe bitrate.
    #[cfg(any(feature = "target-rtp", feature = "target-rtsp"))]
    pub(crate) async fn remove_tap_stats(&self, expected: &Arc<MediaStats>) {
        let stats = {
            let mut taps = self.tap_stats.lock().expect("tap stats lock poisoned");
            taps.iter()
                .position(|stats| Arc::ptr_eq(stats, expected))
                .map(|pos| taps.swap_remove(pos))
        };
        if let Some(stats) = stats {
            self.fold_tap_final(&stats);
            self.refresh_subscribe_bitrate().await;
        }
    }

    /// Fold one tap counter's un-sampled tail into the stream total and the
    /// server-wide metric; see [`Self::fold_subscribe_final`].
    fn fold_tap_final(&self, stats: &MediaStats) {
        let sample = stats.sample();
        self.stats_subscribe.add_delta(sample.bytes, sample.packets);
        if sample.bytes > 0 {
            metrics::RTP_BYTES_TOTAL
                .with_label_values(&["out"])
                .inc_by(sample.bytes);
            metrics::STREAM_RTP_BYTES_TOTAL
                .with_label_values(&[self.stream.as_str(), "out"])
                .inc_by(sample.bytes);
        }
    }

    pub(crate) async fn add_ice_candidate(
        &self,
        id: String,
        ice_candidates: Vec<RTCIceCandidateInit>,
    ) -> Result<()> {
        trace!(
            "Adding {} ICE candidates for session {}",
            ice_candidates.len(),
            id
        );

        let publish = self.publish.read().await;
        if publish.is_some() && publish.as_ref().unwrap().id == id {
            let publish = publish.as_ref().unwrap();
            for ice_candidate in ice_candidates {
                publish.peer.add_ice_candidate(ice_candidate).await?;
            }
            return Ok(());
        }
        drop(publish);

        let subscribe_group = self.subscribe_group.read().await;
        for subscribe in subscribe_group.iter() {
            if subscribe.id == id {
                for ice_candidate in ice_candidates {
                    subscribe.peer.add_ice_candidate(ice_candidate).await?;
                }
                return Ok(());
            }
        }

        Ok(())
    }

    /// Millisecond timestamp of the last time the subscriber group became
    /// empty: the creation time for a fresh forward, 0 while at least one
    /// subscriber is attached.
    pub(crate) async fn subscribe_leave_at(&self) -> i64 {
        *self.subscribe_leave_at.read().await
    }

    pub(crate) async fn has_subscribers(&self) -> bool {
        !self.subscribe_group.read().await.is_empty()
    }

    /// A virtual (source) publisher keeps the stream alive even though
    /// `publish` is `None`.
    #[cfg(feature = "source")]
    pub(crate) async fn has_virtual_publisher(&self) -> bool {
        self.publish_tracks
            .read()
            .await
            .iter()
            .any(|track| matches!(track, PublishTrackRemote::Virtual(_)))
    }

    pub(crate) async fn is_session_owner(
        &self,
        id: &str,
        owner: Option<&AuthPrincipal>,
    ) -> Option<bool> {
        let publish_owner = {
            let publish = self.publish.read().await;
            publish
                .as_ref()
                .filter(|publish| publish.id == id)
                .map(|publish| publish.owner)
        };
        if let Some(session_owner) = publish_owner {
            return Some(session_owner.as_ref() == owner);
        }

        let subscribe_owner = {
            let subscribe_group = self.subscribe_group.read().await;
            subscribe_group
                .iter()
                .find(|subscribe| subscribe.id == id)
                .map(|subscribe| subscribe.owner)
        };
        subscribe_owner.map(|session_owner| session_owner.as_ref() == owner)
    }

    /// Remove a peer by session id. The returned [`RemovePeerOutcome`] tells
    /// the caller whether the whole stream should be torn down:
    /// - `PublisherRemoved`: the removed session was the publisher.
    /// - `Orphaned`: the removed session was the last remaining session of a
    ///   stream whose publisher is already gone (e.g. after an ungraceful
    ///   publisher disconnect) — without teardown the stream entry would
    ///   linger forever. This is only a hint: a virtual (source) publisher
    ///   never counts as gone, and a new publish may be mid-handshake, so
    ///   the caller must re-check with `PeerForward::confirm_orphan_teardown`
    ///   before deleting the stream.
    /// - `None`: a subscriber left a stream that still has a publisher or
    ///   other subscribers (or the session was not found) — the stream lives
    ///   on.
    pub(crate) async fn remove_peer(&self, id: String) -> Result<RemovePeerOutcome> {
        // ── Publish: atomic check-and-take under write lock ──
        {
            // Aggregated before the `publish` write lock: the lock order is
            // `publish_tracks` before `publish` (see `info`).
            let stats = self.current_publish_stats().await;
            let mut publish = self.publish.write().await;
            if let Some(ref p) = *publish
                && p.id == id
            {
                let mut session_info = p.info(stats).await;
                session_info.state = RTCPeerConnectionState::Closed;
                session_info.leave_at = Utc::now().timestamp_millis();
                let old = publish.take().unwrap();
                drop(publish);
                let _ = old.peer.close().await;
                self.do_remove_publish_cleanup(session_info, SessionStopReason::ApiDeleted)
                    .await;
                return Ok(RemovePeerOutcome::PublisherRemoved);
            }
        }

        // ── Subscribe: atomic check-and-remove under write lock ──
        {
            let mut subscribe_group = self.subscribe_group.write().await;
            let pos = subscribe_group.iter().position(|s| s.id == id);
            if let Some(i) = pos {
                let old = subscribe_group.remove(i);
                let is_empty = subscribe_group.is_empty();
                drop(subscribe_group);
                if is_empty {
                    *self.subscribe_leave_at.write().await = Utc::now().timestamp_millis();
                }
                // Close before cleanup: the write loop stops here, so the
                // final stats fold inside the cleanup is exact. The close
                // re-enters `remove_subscribe` via the state handler, which
                // is an idempotent no-op because the session is already out
                // of `subscribe_group`.
                let _ = old.peer.close().await;
                self.do_remove_subscribe_cleanup(&old, SessionStopReason::ApiDeleted)
                    .await;
                // Orphan hint: with the publisher already gone and no
                // sessions left, the stream entry would linger forever.
                // The caller re-confirms (virtual publisher, in-flight
                // publish setup, new subscribers) before tearing down.
                if is_empty && self.publish.read().await.is_none() {
                    return Ok(RemovePeerOutcome::Orphaned);
                }
                return Ok(RemovePeerOutcome::None);
            }
        }

        Ok(RemovePeerOutcome::None)
    }

    /// Close every session of this forward. Sessions go through the same
    /// cleanup path as explicit removals (lifecycle events, metrics, cascade
    /// session DELETE) instead of relying on the peer-state handler: after a
    /// stream teardown the forward is dropped, and the handler's weak
    /// reference to this internal would fail before it could clean up.
    pub(crate) async fn close(&self) -> Result<()> {
        let publish = self.publish.write().await.take();
        if let Some(publish) = publish {
            // The `publish` lock is released by the take above, so reading
            // `publish_tracks` here keeps the established lock order.
            let stats = self.current_publish_stats().await;
            let mut session_info = publish.info(stats).await;
            session_info.state = RTCPeerConnectionState::Closed;
            session_info.leave_at = Utc::now().timestamp_millis();
            let _ = publish.peer.close().await;
            self.do_remove_publish_cleanup(session_info, SessionStopReason::PeerClosed)
                .await;
        }

        let subscribe_group = std::mem::take(&mut *self.subscribe_group.write().await);
        if !subscribe_group.is_empty() {
            *self.subscribe_leave_at.write().await = Utc::now().timestamp_millis();
        }
        for subscribe in subscribe_group {
            // Close before cleanup, so the final stats fold is exact (see
            // `remove_peer` for why the re-entrant removal is harmless).
            let _ = subscribe.peer.close().await;
            self.do_remove_subscribe_cleanup(&subscribe, SessionStopReason::PeerClosed)
                .await;
        }

        // Fold any direct-tap consumers still attached (their supervisors
        // react to StreamDeleted asynchronously — the counters must not be
        // lost, nor folded twice when they finally detach).
        let taps = std::mem::take(&mut *self.tap_stats.lock().expect("tap stats lock poisoned"));
        for stats in taps {
            self.fold_tap_final(&stats);
        }

        info!("{} close", self.stream);
        Ok(())
    }

    fn data_channel_forward(
        stream: &str,
        dc: Arc<dyn DataChannel>,
        sender: broadcast::Sender<Vec<u8>>,
        receiver: broadcast::Receiver<Vec<u8>>,
        connected_gate: Option<watch::Receiver<RTCPeerConnectionState>>,
        cancel: CancellationToken,
    ) {
        let dc_rx = dc.clone();
        let dc_tx = dc.clone();

        tokio::spawn(dc_read_loop(
            stream.to_string(),
            move || {
                let dc = dc_rx.clone();
                async move { dc.poll().await }
            },
            sender,
            cancel.clone(),
        ));

        tokio::spawn(dc_write_loop(
            stream.to_string(),
            receiver,
            move |data| {
                let dc = dc_tx.clone();
                async move { dc.send(data).await }
            },
            connected_gate,
            PUBLISH_CONNECTED_TIMEOUT,
            cancel,
        ));
    }
}

/// Read loop of one data channel: forward incoming messages onto the stream
/// bus until the channel closes or the owning session is cancelled. `poll` is
/// a factory so the cancellation check wraps every await — the webrtc driver
/// stops delivering events (and never drops the event sender) once the peer
/// is closed server-side, so `OnClose`/`None` alone could never be observed
/// and the task would leak, keeping the bus — and anything keyed on its
/// closure, like the UDP channel bridge — alive forever. Every received
/// message counts into the `in` DataChannel metrics on receipt.
///
/// A bus send fails only when the bus has no active receivers (e.g. a
/// publisher messaging before any subscriber attaches): the message is
/// dropped with a warn log and the loop keeps running, so receivers that
/// attach later still get new messages.
async fn dc_read_loop<P, Fut>(
    stream: String,
    mut poll: P,
    sender: broadcast::Sender<Vec<u8>>,
    cancel: CancellationToken,
) where
    P: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<webrtc::data_channel::DataChannelEvent>>,
{
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                debug!("data channel read loop cancelled");
                return;
            }
            event = poll() => match event {
                Some(webrtc::data_channel::DataChannelEvent::OnMessage(data)) => {
                    metrics::DATACHANNEL_MESSAGES_TOTAL
                        .with_label_values(&["in"])
                        .inc();
                    metrics::DATACHANNEL_BYTES_TOTAL
                        .with_label_values(&["in"])
                        .inc_by(data.data.len() as u64);
                    metrics::STREAM_DATACHANNEL_BYTES_TOTAL
                        .with_label_values(&[stream.as_str(), "in"])
                        .inc_by(data.data.len() as u64);
                    // A bus send fails only when the bus has no active
                    // receivers: drop the message (logged) and keep the loop
                    // alive, so later receivers still get new messages.
                    if sender.send(data.data.to_vec()).is_err() {
                        warn!("[{}] data channel bus has no receivers; dropping message", stream);
                    }
                }
                Some(webrtc::data_channel::DataChannelEvent::OnOpen) => {
                    debug!("Data channel opened");
                }
                Some(webrtc::data_channel::DataChannelEvent::OnClose) | None => {
                    info!("Datachannel closed; Exit the read_loop");
                    return;
                }
                _ => {}
            },
        }
    }
}

/// Whether a channel-send failure is specific to the one message (or
/// transient) so the write loop drops it and keeps going instead of dying.
/// The default is fatal: implementations flag the exceptions.
trait SendFailure {
    fn droppable(&self) -> bool {
        false
    }
}

impl SendFailure for webrtc::error::Error {
    fn droppable(&self) -> bool {
        matches!(
            self,
            webrtc::error::Error::ErrOutboundPacketTooLarge
                | webrtc::error::Error::ErrDataChannelNotOpen
        )
    }
}

#[cfg(test)]
impl SendFailure for String {}

/// Write loop of one data channel: forward bus messages into the channel.
/// Exits when the bus closes, the channel dies, the Connected gate fails,
/// or the owning session is cancelled (including while parked on `recv()` or
/// waiting out the gate). A message the channel refuses on per-message
/// grounds — over the negotiated max message size, or arriving while the
/// channel is still connecting — is dropped with a warn log and counted
/// into `datachannel_dropped_total` rather than killing the loop: one
/// oversized bus message must not mute the channel for every later message.
/// Messages count into the `out` DataChannel metrics only after a
/// successful channel write; messages dropped on bus lag count into
/// `datachannel_dropped_total`.
async fn dc_write_loop<S, Fut, E>(
    stream: String,
    mut receiver: broadcast::Receiver<Vec<u8>>,
    send: S,
    connected_gate: Option<watch::Receiver<RTCPeerConnectionState>>,
    gate_timeout: std::time::Duration,
    cancel: CancellationToken,
) where
    S: Fn(bytes::BytesMut) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<(), E>>,
    E: std::fmt::Display + SendFailure,
{
    let mut connected = connected_gate.is_none();
    loop {
        let msg = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                debug!("data channel write loop cancelled");
                return;
            }
            msg = receiver.recv() => match msg {
                Ok(msg) => msg,
                // Data-channel messages must not silently stop
                // forwarding on a lag burst.
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    metrics::DATACHANNEL_DROPPED_TOTAL
                        .with_label_values(&["out"])
                        .inc_by(n);
                    warn!(
                        "[{}] data channel receiver lagged, dropped {} messages",
                        stream, n
                    );
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
        };
        if !connected {
            if let Some(gate) = connected_gate.clone() {
                let wait = wait_for_peer_connected(gate, gate_timeout, "data channel send");
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        debug!("data channel write loop cancelled");
                        return;
                    }
                    result = wait => {
                        if let Err(err) = result {
                            info!(
                                "data channel send stopped before Connected: {:?}",
                                err
                            );
                            return;
                        }
                    }
                }
            }
            connected = true;
        }
        if let Err(err) = send(bytes::BytesMut::from(&msg[..])).await {
            if err.droppable() {
                metrics::DATACHANNEL_DROPPED_TOTAL
                    .with_label_values(&["out"])
                    .inc();
                warn!("[{}] dropping datachannel message: {}", stream, err);
                continue;
            }
            info!("write data channel err: {}", err);
            return;
        }
        metrics::DATACHANNEL_MESSAGES_TOTAL
            .with_label_values(&["out"])
            .inc();
        metrics::DATACHANNEL_BYTES_TOTAL
            .with_label_values(&["out"])
            .inc_by(msg.len() as u64);
        metrics::STREAM_DATACHANNEL_BYTES_TOTAL
            .with_label_values(&[stream.as_str(), "out"])
            .inc_by(msg.len() as u64);
    }
}

// publish
/// Whether a new WHIP publish may displace the incumbent publisher:
/// override must be enabled for the stream and the incumbent must be a
/// plain WHIP session — a cascade pull is supervised and would fight the
/// displacer by reconnecting, so it always conflicts instead. One
/// exception: a plain WHIP incumbent that is already disconnecting or
/// failing is on its way out (the disconnected-watchdog bounds the wait), so
/// a fresh publish — overwhelmingly the same client reconnecting after a
/// network blip — may displace it even when the stream opted out of
/// override, instead of failing with a 409 until the reaper catches up.
fn override_allowed(
    strategy: &api::strategy::Strategy,
    incumbent_is_cascade: bool,
    incumbent_state: RTCPeerConnectionState,
) -> bool {
    // A cascade pull is supervised and would fight the displacer by
    // reconnecting, so it always conflicts here, whatever its state.
    if incumbent_is_cascade {
        return false;
    }
    strategy.override_publisher
        || matches!(
            incumbent_state,
            RTCPeerConnectionState::Disconnected
                | RTCPeerConnectionState::Failed
                | RTCPeerConnectionState::Closed
        )
}

impl PeerForwardInternal {
    pub(crate) async fn publish_is_some(&self) -> bool {
        let publish = self.publish.read().await;
        publish.is_some()
    }

    /// Session ID of the current publisher, empty when none is attached. A
    /// late `on_track` from a publisher that was just replaced is attributed
    /// to the *new* session (or to none) — cosmetic only, the ID is used for
    /// logging.
    async fn publish_session_id(&self) -> String {
        self.publish
            .read()
            .await
            .as_ref()
            .map(|p| p.id.clone())
            .unwrap_or_default()
    }

    pub(crate) async fn decide_publish_generation(
        &self,
        next_profile: &MediaProfile,
    ) -> MediaGenerationDecision {
        let current_generation_id = *self.media_generation_id.read().await;
        let last_profile = self.last_publish_profile.read().await;
        MediaGenerationDecision::decide(current_generation_id, last_profile.as_ref(), next_profile)
    }

    pub(crate) async fn apply_publish_generation(
        &self,
        decision: &MediaGenerationDecision,
        next_profile: MediaProfile,
    ) -> Result<()> {
        let old_generation_id = *self.media_generation_id.read().await;

        if decision.changed {
            info!(
                "[{}] publisher restarted with incompatible codec, rebuilding media generation; old profile: {:?}; new profile: {:?}; generation changed: {} -> {}",
                self.stream,
                *self.last_publish_profile.read().await,
                next_profile,
                old_generation_id,
                decision.generation_id,
            );
            self.close_subscribers_for_generation_change().await?;
        } else if self.last_publish_profile.read().await.is_some() {
            info!(
                "[{}] publisher restarted with same codec, reusing media generation {}",
                self.stream, decision.generation_id
            );
        }

        *self.media_generation_id.write().await = decision.generation_id;
        *self.last_publish_profile.write().await = Some(next_profile);
        Ok(())
    }

    async fn close_subscribers_for_generation_change(&self) -> Result<()> {
        let subscribers = {
            self.subscribe_group
                .read()
                .await
                .iter()
                .map(|subscribe| (subscribe.id.clone(), subscribe.peer.clone()))
                .collect::<Vec<_>>()
        };

        for (id, peer) in subscribers {
            info!(
                "[{}] subscriber session marked stale because codec changed: {}",
                self.stream, id
            );
            peer.close().await?;
        }

        Ok(())
    }

    /// Displace the current publisher so a new WHIP publish can take over
    /// (mediamtx-style override, `strategy.override_publisher`). Returns
    /// `Ok(None)` when no publisher is attached. A cascade-pull incumbent
    /// is never displaced, and a stream can opt out of override entirely;
    /// both surface as the same conflict a duplicate publish got before —
    /// unless the incumbent is already disconnecting/failing, in which case
    /// the fresh publish always wins (see `override_allowed`).
    pub(crate) async fn replace_publish(&self) -> Result<Option<String>> {
        // Fast path for the common first-publish case: skip the stats
        // aggregation entirely when no publisher is attached.
        if self.publish.read().await.is_none() {
            return Ok(None);
        }
        // Aggregated before the `publish` write lock: the lock order is
        // `publish_tracks` before `publish` (see `info`).
        let stats = self.current_publish_stats().await;
        let (old_peer, session_info) = {
            let mut publish = self.publish.write().await;
            let Some(current) = publish.as_ref() else {
                return Ok(None);
            };
            if !override_allowed(
                &self.strategy,
                current.cascade.is_some(),
                current.connection_state(),
            ) {
                return Err(AppError::stream_already_exists(
                    "A connection has already been established",
                ));
            }
            let mut session_info = current.info(stats).await;
            session_info.state = RTCPeerConnectionState::Closed;
            session_info.leave_at = Utc::now().timestamp_millis();
            let old = publish.take().unwrap();
            (old.peer.clone(), session_info)
        };
        let session_id = session_info.id.clone();
        info!(
            "[{}] [publish] {} displaced by a new WHIP publish (override)",
            self.stream, session_id
        );
        // Close before cleanup, mirroring `remove_peer`: the publish read
        // loops stop here, so the final stats fold inside the cleanup is
        // exact. The close re-enters `remove_publish` via the state
        // handler, which is a no-op because the session is already out of
        // `publish`.
        let _ = old_peer.close().await;
        self.do_remove_publish_cleanup(session_info, SessionStopReason::Replaced)
            .await;
        Ok(Some(session_id))
    }

    /// Register a publish session. Returns the new session ID and its
    /// cancellation token (cancelled on drop when the session is removed).
    #[allow(dead_code)]
    pub(crate) async fn set_publish(
        &self,
        peer: Arc<dyn PeerConnection>,
        cascade: Option<CascadeInfo>,
        connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
    ) -> Result<(String, CancellationToken)> {
        self.set_publish_with_owner(peer, cascade, connection_state_rx, None)
            .await
    }

    pub(crate) async fn set_publish_with_owner(
        &self,
        peer: Arc<dyn PeerConnection>,
        cascade: Option<CascadeInfo>,
        connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
        owner: Option<AuthPrincipal>,
    ) -> Result<(String, CancellationToken)> {
        let (session_id, session_cancel) = {
            let mut publish = self.publish.write().await;
            if publish.is_some() {
                return Err(AppError::stream_already_exists(
                    "A connection has already been established",
                ));
            }
            if matches!(
                *connection_state_rx.borrow(),
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
            ) {
                return Err(AppError::throw(
                    "publish peer connection already failed or closed before registration",
                ));
            }

            let publish_peer = PublishRTCPeerConnection::new(
                self.stream.clone(),
                peer.clone(),
                self.publish_rtcp_channel.subscribe(),
                cascade,
                owner,
                connection_state_rx,
            )
            .await?;

            info!("[{}] [publish] set {}", self.stream, publish_peer.id);
            let session_id = publish_peer.id.clone();
            let session_cancel = publish_peer.dc_cancel_token();
            #[cfg(feature = "usage")]
            if let Some(usage) = self.usage.lock().unwrap().as_ref() {
                usage.track(
                    &session_id,
                    &self.stream,
                    "whip",
                    &peer,
                    publish_peer.cascade.as_ref(),
                );
            }
            *publish = Some(publish_peer);
            (session_id, session_cancel)
        };

        {
            let mut publish_leave_at = self.publish_leave_at.write().await;
            *publish_leave_at = 0;
        }

        metrics::PUBLISH.inc();
        self.emit(Event::PublishStarted {
            stream: self.stream.clone(),
            session: session_id.clone(),
        });
        self.send_event();

        Ok((session_id, session_cancel))
    }

    pub(crate) async fn remove_publish(&self, peer: Arc<dyn PeerConnection>) -> Result<()> {
        // Aggregated before the `publish` write lock: the lock order is
        // `publish_tracks` before `publish` (see `info`).
        let stats = self.current_publish_stats().await;
        let closed_session = {
            let mut publish = self.publish.write().await;
            if publish.is_none() {
                // Already removed (e.g. the Closed callback fired before this
                // manual call). Treat as success so callers don't see a spurious
                // error from a benign double-remove.
                return Ok(());
            }

            if !Arc::ptr_eq(&publish.as_ref().unwrap().peer, &peer) {
                return Err(AppError::throw("publish not myself"));
            }

            let mut session_info = publish.as_ref().unwrap().info(stats).await;
            session_info.state = RTCPeerConnectionState::Closed;
            session_info.leave_at = Utc::now().timestamp_millis();
            *publish = None;
            session_info
        };

        self.do_remove_publish_cleanup(closed_session, SessionStopReason::PeerClosed)
            .await;
        Ok(())
    }

    /// Shared cleanup after a publish session has been taken out of `self.publish`.
    /// Callers must have already set `self.publish` to `None` and prepared the
    /// `SessionInfo` state and `leave_at`; this method refreshes its final
    /// cumulative stats while folding the departing tracks.
    async fn do_remove_publish_cleanup(
        &self,
        closed_session: SessionInfo,
        reason: SessionStopReason,
    ) {
        #[cfg(feature = "usage")]
        let usage = self.usage.lock().unwrap().clone();
        #[cfg(feature = "usage")]
        if let Some(usage) = usage {
            usage
                .finish(&closed_session.id, &format!("{reason:?}"))
                .await;
        }
        *self.publish_peer_state_rx.lock().await = None;
        // Drop the weak peer ref as well: while it is set, a late `on_track`
        // from the torn-down publisher would still pass the liveness check
        // in `PublishPeerHandler::on_track`.
        *self.publish_peer_ref.lock().await = None;

        let final_stats = {
            let mut publish_tracks = self.publish_tracks.write().await;
            // Fold the tail the stats tick has not seen yet, then drop the
            // tracks: stream/server totals stay monotonic across republish.
            self.fold_publish_tracks_final(&publish_tracks);
            let final_stats = Self::aggregate_publish_stats(&publish_tracks);
            publish_tracks.clear();
            self.stats_publish.set_bitrate(0);
            let _ = self.publish_tracks_change.send(());
            final_stats
        };

        {
            let mut publish_leave_at = self.publish_leave_at.write().await;
            *publish_leave_at = Utc::now().timestamp_millis();
        }

        let session_id = closed_session.id.clone();
        {
            // A closed session has no current rate; keep only its
            // cumulative counters.
            let mut closed_session = closed_session;
            closed_session.stats = final_stats;
            closed_session.stats.bitrate = 0;
            let mut closed_publish_sessions = self.closed_publish_sessions.write().await;
            closed_publish_sessions.push(closed_session);
        }

        info!("[{}] [publish] set none", self.stream);
        metrics::PUBLISH.dec();
        self.emit(Event::PublishStopped {
            stream: self.stream.clone(),
            session: session_id,
            reason,
        });

        self.send_event();
    }

    pub async fn publish_is_svc(&self) -> bool {
        let publish = self.publish.read().await;
        if publish.is_none() {
            return false;
        }
        publish.as_ref().unwrap().media_info.video_transceiver.2
    }

    /// The current publish session's negotiated send-track counts
    /// `(video, audio)` from its media info, or `None` when the publisher is
    /// virtual (source bridge / RTSP push carries no session media info).
    /// Lets media taps wait for the full track set instead of racing the
    /// first `on_track`.
    #[cfg(any(
        feature = "cascade",
        feature = "recorder",
        feature = "target-rtsp",
        feature = "target-rtp"
    ))]
    pub(crate) async fn negotiated_publish_track_counts(&self) -> Option<(usize, usize)> {
        self.publish.read().await.as_ref().map(|p| {
            (
                p.media_info.video_transceiver.0 as usize,
                p.media_info.audio_transceiver.0 as usize,
            )
        })
    }

    pub async fn publish_svc_rids(&self) -> Result<Vec<String>> {
        let publish_tracks = self.publish_tracks.read().await;
        let rids = publish_tracks
            .iter()
            .filter(|t| t.kind() == RtpCodecKind::Video)
            .map(|t| t.rid().to_string())
            .collect::<Vec<_>>();
        Ok(rids)
    }

    pub(crate) async fn publisher_codec(&self, kind: RtpCodecKind) -> Option<RTCRtpCodec> {
        {
            let publish_tracks = self.publish_tracks.read().await;
            for t in publish_tracks.iter() {
                if t.kind() == kind {
                    return Some(match t {
                        PublishTrackRemote::Real { track, .. } => {
                            let ssrcs = track.ssrcs().await;
                            let first_ssrc = ssrcs.first().copied().unwrap_or(0);
                            track.codec(first_ssrc).await.unwrap_or_default()
                        }
                        #[cfg(feature = "source")]
                        PublishTrackRemote::Virtual(v) => v.codec_params.rtp_codec.clone(),
                    });
                }
            }
        }

        let publish = self.publish.read().await;
        publish
            .as_ref()
            .and_then(|publish| publish.media_info.codec_for_kind(kind))
    }

    pub(crate) async fn new_publish_peer(
        &self,
        media_info: MediaInfo,
        internal_weak: std::sync::Weak<PeerForwardInternal>,
        direction: IceDirection,
    ) -> Result<(
        Arc<dyn PeerConnection>,
        Arc<Notify>,
        watch::Receiver<RTCPeerConnectionState>,
    )> {
        if media_info.video_transceiver.0 > 1 && media_info.audio_transceiver.0 > 1 {
            return Err(AppError::throw("sendonly is more than 1"));
        }

        let mut m = MediaEngine::default();
        m.register_default_codecs()?;

        let registry = Registry::new();
        let registry = configure_nack(registry, &mut m)?;
        let registry = configure_rtcp_reports(registry)?;
        configure_simulcast_extension_headers(&mut m)?;
        // WHIP publishers need a clear upstream BWE contract: the browser adds
        // transport-wide sequence numbers and liveion returns TWCC feedback for
        // the publisher->liveion path. Downstream WHEP TWCC/REMB/RR is not
        // bridged back because it describes a different network path.
        let registry = configure_twcc_receiver_only(registry, &mut m)?;

        // Register the RTCP egress probe at the wire-most slot: it sees every
        // RTCP packet the generators (TwccReceiver, RtcpReports, NackChain)
        // produced before the packets are written to the network.
        let stream = self.stream.clone();
        let egress_counters = std::sync::Arc::new(rtcp_egress_probe::Counters::new());
        let c = egress_counters.clone();
        let native_twcc_bound = self.native_twcc_bound.clone();
        native_twcc_bound.store(false, Ordering::Relaxed);
        *self.manual_twcc_feedback.lock().unwrap() = None;
        let registry = registry.with(
            rtc::interceptor::Slot::Wire.app_side(1),
            rtcp_egress_probe::RtcpEgressProbe::new(stream, c, native_twcc_bound),
        );
        *self.rtcp_egress_counters.lock().unwrap() = Some(egress_counters);

        let s = self.build_setting_engine(direction);
        let ice_servers = self.effective_ice_servers(direction);
        info!(
            "ICE servers for publish: count={}, urls=[{}], has_username={}, has_credential={}",
            ice_servers.len(),
            ice_servers
                .iter()
                .flat_map(|s| s.urls.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            ice_servers.iter().any(|s| !s.username.is_empty()),
            ice_servers.iter().any(|s| !s.credential.is_empty()),
        );

        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(ice_servers)
            .build();

        let gather_complete = Arc::new(Notify::new());
        let (connection_state_tx, connection_state_rx) =
            watch::channel(RTCPeerConnectionState::New);
        *self.publish_peer_state_rx.lock().await = Some(connection_state_rx.clone());
        let handler = PublishPeerHandler {
            internal: internal_weak,
            peer: Arc::new(Mutex::new(None)),
            gather_complete: gather_complete.clone(),
            connection_state_tx,
        };
        let builder = PeerConnectionBuilder::new()
            .with_media_engine(m)
            .with_interceptor_registry(registry)
            .with_setting_engine(s)
            .with_handler(Arc::new(handler.clone()))
            .with_configuration(config);
        let peer: Arc<dyn PeerConnection> = Arc::new(
            self.apply_ice_transports(builder, direction)
                .build()
                .await?,
        );
        handler.set_peer(Arc::downgrade(&peer)).await;
        // Store weak ref so the handler can find the peer during events
        *self.publish_peer_ref.lock().await = Some(Arc::downgrade(&peer));
        spawn_establish_watchdog(
            self.stream.clone(),
            "publish",
            &handler.connection_state_tx,
            &peer,
            &handler.internal,
        );

        let mut transceiver_kinds = vec![];
        if media_info.video_transceiver.0 > 0 {
            transceiver_kinds.push(RtpCodecKind::Video);
        }
        if media_info.audio_transceiver.0 > 0 {
            transceiver_kinds.push(RtpCodecKind::Audio);
        }

        for kind in transceiver_kinds {
            let _ = peer
                .add_transceiver_from_kind(
                    kind,
                    Some(
                        RTCRtpTransceiverInit::default()
                            .with_direction(RTCRtpTransceiverDirection::Recvonly)
                            .with_streams(vec![])
                            .with_send_encodings(Vec::new()),
                    ),
                )
                .await?;
        }

        Ok((peer, gather_complete, connection_state_rx))
    }

    pub(crate) fn set_twcc_ext_id(&self, ext_id: u8) {
        self.negotiated_twcc_ext_id.store(ext_id, Ordering::Relaxed);
    }

    /// Live per-subscriber RTCP quality stats (adaptive-bitrate feedback).
    /// Dead entries (dropped subscribe peers) are purged on access.
    #[cfg(feature = "source")]
    pub(crate) fn subscribe_quality(&self) -> Vec<Arc<subscribe_quality::SubscribeRtcpStats>> {
        let mut registry = self.subscribe_quality.lock().unwrap();
        let mut live = Vec::with_capacity(registry.len());
        registry.retain(|weak| match weak.upgrade() {
            Some(stats) => {
                live.push(stats);
                true
            }
            None => false,
        });
        live
    }

    pub(crate) async fn publish_track_up(&self, track: Arc<dyn TrackRemote>) -> Result<()> {
        let generation_id = *self.media_generation_id.read().await;
        let twcc_ext_id = self.negotiated_twcc_ext_id.load(Ordering::Relaxed);
        let manual_twcc_feedback = if twcc_ext_id != 0 {
            let mut shared = self.manual_twcc_feedback.lock().unwrap();
            Some(
                shared
                    .get_or_insert_with(|| {
                        SharedManualTwccFeedback::new(
                            twcc_ext_id,
                            Some(self.native_twcc_bound.clone()),
                        )
                    })
                    .clone(),
            )
        } else {
            None
        };
        let publish_track_remote = PublishTrackRemote::new(
            self.stream.clone(),
            self.publish_session_id().await,
            track,
            self.publish_peer_state_rx.lock().await.clone(),
            twcc_ext_id,
            self.native_twcc_bound.clone(),
            manual_twcc_feedback,
            generation_id,
        )
        .await;

        let mut publish_tracks = self.publish_tracks.write().await;
        publish_tracks.push(publish_track_remote);
        publish_tracks.sort_by(|a, b| a.rid().cmp(b.rid()));

        let _ = self.publish_tracks_change.send(());

        Ok(())
    }

    /// Create the stream's server-side cable channels (cables with
    /// `create = true`) on this session's peer and wire them onto the cable
    /// buses. Called on the session's first inbound channel announce: an
    /// incoming DCEP OPEN proves the SCTP association is established and the
    /// DTLS role is resolved — creating earlier (e.g. at
    /// `PeerConnectionState::Connected`) can drop the OPEN write as
    /// non-Established or pick the wrong stream-id parity (colliding with a
    /// client-created channel, which the client then silently swallows).
    async fn create_server_cables(&self, peer: &Arc<dyn PeerConnection>, publisher: bool) {
        for cfg in self.cables.server_created().cloned().collect::<Vec<_>>() {
            // Unset means the WebRTC default: ordered and reliable.
            let mut init = webrtc::data_channel::RTCDataChannelInit::default()
                .with_ordered(cfg.ordered.unwrap_or(true))
                .with_protocol(cfg.protocol.clone());
            init.max_packet_life_time = cfg.max_packet_life_time;
            init.max_retransmits = cfg.max_retransmits;
            match peer.create_data_channel(&cfg.label, Some(init)).await {
                Ok(dc) => {
                    debug!(
                        "[{}] created server cable channel '{}'",
                        self.stream, cfg.label
                    );
                    let _ = if publisher {
                        self.publish_data_channel(peer.clone(), dc, false).await
                    } else {
                        self.subscribe_data_channel(peer.clone(), dc, false).await
                    };
                }
                Err(err) => {
                    warn!(
                        "[{}] failed to create cable channel '{}': {:?}",
                        self.stream, cfg.label, err
                    );
                }
            }
        }
    }

    /// Any declared cable the server creates channels for.
    pub(crate) fn has_server_cables(&self) -> bool {
        self.cables.server_created().next().is_some()
    }

    pub(crate) async fn publish_data_channel(
        &self,
        peer: Arc<dyn PeerConnection>,
        dc: Arc<dyn DataChannel>,
        from_client: bool,
    ) -> Result<()> {
        let (gate, cancel, channels, _spawn_cables) = {
            let publish = self.publish.read().await;
            match publish.as_ref() {
                Some(p) if Arc::ptr_eq(&p.peer, &peer) => {
                    let spawn = from_client && !p.cables_spawned.swap(true, Ordering::Relaxed);
                    (
                        Some(p.connection_state_rx()),
                        p.dc_cancel_token(),
                        p.channels.clone(),
                        spawn,
                    )
                }
                _ => {
                    // A late `on_data_channel` from a publisher that was
                    // replaced or torn down must not register forwarding
                    // tasks on the stream bus.
                    warn!(
                        "[{}] [publish] ignoring data channel of a stale session",
                        self.stream
                    );
                    return Ok(());
                }
            }
        };
        if _spawn_cables {
            // Boxed: create_server_cables wires its channels through this
            // very function (with from_client=false), and an unboxed async
            // cycle is an infinitely sized future.
            Box::pin(self.create_server_cables(&peer, true)).await;
        }
        // The publisher's channel: its messages go to all subscribers
        // (to_subscribers), it receives what subscribers send (to_publisher).
        let label = dc.label().await.unwrap_or_default();
        if from_client
            && let Some(cfg) = self.cables.declared(&label)
            && cfg.create
        {
            // This cable's channel is created by the server on every
            // session; wiring the client's same-label channel too would
            // double-deliver every message. Close it: the client falls back
            // to the server-created channel it receives via ondatachannel.
            warn!(
                "[{}] [publish] closing client channel '{}': the cable is server-created",
                self.stream, label
            );
            let _ = dc.close().await;
            return Ok(());
        }
        channels
            .lock()
            .expect("channels lock poisoned")
            .insert(label.clone(), dc.clone());
        let bus = self.cables.route(&label);
        Self::data_channel_forward(
            &self.stream,
            dc,
            bus.to_subscribers.clone(),
            bus.to_publisher.subscribe(),
            gate,
            cancel,
        );
        Ok(())
    }

    #[cfg(any(
        feature = "cascade",
        feature = "recorder",
        feature = "rtsp",
        feature = "target-rtp",
        feature = "target-rtsp"
    ))]
    pub(crate) fn subscribe_publish_tracks_change(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.publish_tracks_change.subscribe()
    }

    #[cfg(feature = "recorder")]
    pub(crate) async fn first_video_track(&self) -> Option<Arc<dyn TrackRemote>> {
        let publish_tracks = self.publish_tracks.read().await;
        publish_tracks.iter().find_map(|track| match track {
            PublishTrackRemote::Real { track, kind, .. } if *kind == RtpCodecKind::Video => {
                Some(track.clone())
            }
            _ => None,
        })
    }

    #[cfg(any(feature = "recorder", feature = "target-rtp", feature = "target-rtsp"))]
    pub(crate) async fn send_rtcp_to_publish(
        &self,
        message: crate::forward::rtcp::RtcpMessage,
        ssrc: u32,
    ) -> Result<()> {
        if self.publish_rtcp_channel.send((message, ssrc)).is_err() {
            return Err(crate::error::AppError::throw("Failed to send RTCP message"));
        }
        Ok(())
    }
}

// subscribe
impl PeerForwardInternal {
    pub(crate) async fn new_subscription_peer(
        &self,
        media_info: MediaInfo,
        internal_weak: std::sync::Weak<PeerForwardInternal>,
        direction: IceDirection,
    ) -> Result<(
        Arc<dyn PeerConnection>,
        Arc<Notify>,
        watch::Receiver<RTCPeerConnectionState>,
        String,
    )> {
        if media_info.video_transceiver.1 > 1 && media_info.audio_transceiver.1 > 1 {
            return Err(AppError::throw("recvonly is more than 1"));
        }

        let mut m = MediaEngine::default();
        m.register_default_codecs()?;

        let registry = Registry::new();
        let registry = configure_nack(registry, &mut m)?;
        let registry = configure_rtcp_reports(registry)?;
        configure_simulcast_extension_headers(&mut m)?;
        let registry = configure_twcc_sender_only(registry, &mut m)?;

        // Wire-most slot: tap inbound subscriber feedback (NACK / RR /
        // TWCC / PLI) into per-subscriber quality counters for the
        // adaptive-bitrate controller (issue #409), also mirrored into the
        // server-wide `from_subscriber` RTCP Prometheus counters.  Pure
        // observer — the packets continue down the chain untouched.  Only
        // built with the `source` feature, so that counter direction is
        // absent in builds without it.
        #[cfg(feature = "source")]
        let registry = {
            let stats = subscribe_quality::SubscribeRtcpStats::new();
            self.subscribe_quality
                .lock()
                .unwrap()
                .push(std::sync::Arc::downgrade(&stats));
            registry.with(
                rtc::interceptor::Slot::Wire.app_side(1),
                SubscribeQualityInterceptor::new(stats),
            )
        };

        // Application-most slot: let every interceptor (quality tap, NACK,
        // TWCC, RR, jitter buffer) inspect the full compound RTCP packet
        // before narrowing it to PLI/FIR and marking it for delivery to the
        // subscriber's TrackLocal poller.
        let registry = registry.with(
            rtc::interceptor::Slot::App.wire_side(1),
            SubscribeFeedbackInterceptor::new(),
        );

        let s = self.build_setting_engine(direction);
        let ice_servers = self.effective_ice_servers(direction);
        info!(
            "ICE servers for subscribe: count={}, urls=[{}], has_username={}, has_credential={}",
            ice_servers.len(),
            ice_servers
                .iter()
                .flat_map(|s| s.urls.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            ice_servers.iter().any(|s| !s.username.is_empty()),
            ice_servers.iter().any(|s| !s.credential.is_empty()),
        );

        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(ice_servers)
            .build();

        let gather_complete = Arc::new(Notify::new());
        let (connection_state_tx, connection_state_rx) =
            watch::channel(RTCPeerConnectionState::New);
        let handler =
            SubscribePeerHandler::new(internal_weak, gather_complete.clone(), connection_state_tx);
        let builder = PeerConnectionBuilder::new()
            .with_media_engine(m)
            .with_interceptor_registry(registry)
            .with_setting_engine(s)
            .with_handler(Arc::new(handler.clone()))
            .with_configuration(config);
        let peer: Arc<dyn PeerConnection> = Arc::new(
            self.apply_ice_transports(builder, direction)
                .build()
                .await?,
        );
        handler.set_peer(Arc::downgrade(&peer)).await;
        spawn_establish_watchdog(
            self.stream.clone(),
            "subscribe",
            &handler.connection_state_tx,
            &peer,
            &handler.internal,
        );

        // The session ID is allocated up front (not in `add_subscribe`) so
        // the sender-setup logs below can already be attributed to it.
        let session_id = uuid::Uuid::new_v4().to_string();

        // Use the publisher's negotiated codec for the subscriber's sender encoding.
        // This ensures the encoding codec matches what the publisher is actually sending,
        // so the rtc-layer write_rtp uses the correct payload type.
        let video_codec = self.publisher_codec(RtpCodecKind::Video).await;
        let audio_codec = self.publisher_codec(RtpCodecKind::Audio).await;

        Self::new_sender(
            &self.stream,
            &session_id,
            &peer,
            RtpCodecKind::Video,
            media_info.video_transceiver.1,
            video_codec,
        )
        .await?;
        Self::new_sender(
            &self.stream,
            &session_id,
            &peer,
            RtpCodecKind::Audio,
            media_info.audio_transceiver.1,
            audio_codec,
        )
        .await?;

        Ok((peer, gather_complete, connection_state_rx, session_id))
    }

    async fn new_sender(
        stream: &str,
        session: &str,
        peer: &Arc<dyn PeerConnection>,
        kind: RtpCodecKind,
        recv_sender: u8,
        publisher_codec: Option<RTCRtpCodec>,
    ) -> Result<Option<Arc<dyn RtpSender>>> {
        Ok(if recv_sender > 0 {
            let default_codec = if kind == RtpCodecKind::Video {
                RTCRtpCodec::default()
                    .with_mime_type(MIME_TYPE_VP8.to_owned())
                    .with_clock_rate(90000)
                    .with_channels(0)
                    .with_sdp_fmtp_line("".to_owned())
                    .with_rtcp_feedback(video_rtcp_feedback())
            } else {
                RTCRtpCodec::default()
                    .with_mime_type(MIME_TYPE_OPUS.to_owned())
                    .with_clock_rate(48000)
                    .with_channels(2)
                    .with_sdp_fmtp_line("minptime=10;useinbandfec=1".to_owned())
                    .with_rtcp_feedback(vec![])
            };
            // Use the publisher's negotiated codec if available, otherwise fall back to default.
            // This ensures the subscriber's sender encoding codec matches the publisher's codec,
            // so the rtc-layer write_rtp uses the correct payload type.
            let mut codec = publisher_codec.unwrap_or(default_codec);

            // Clean up the publisher codec to match WHIP behaviour:
            // 1. Zero the H264 profile-level-id constraint byte so it
            //    matches Chrome's offer (e.g. "42C01F" → "42001f").
            // 2. Strip H264 sprop-parameter-sets because webrtc-rs will
            //    include them in the SDP answer from the sender's track
            //    codec, and when they differ from the MediaEngine defaults
            //    Chrome may reject the codec.  sprop is re-injected into
            //    the answer SDP by inject_publisher_sprop.
            // 3. H265 sprop-vps/sps/pps are kept — webrtc-rs needs them
            //    for sender codec matching.
            //    Chrome receives SPS/PPS/VPS in-band from the repayloader.
            if is_h264_codec(&codec) || is_h265_codec(&codec) || is_av1_codec(&codec) {
                let sprop_keys: &[&str] = if is_h264_codec(&codec) {
                    &["sprop-parameter-sets"]
                } else {
                    // H265: keep sprop-vps/sps/pps — they are required
                    // for webrtc-rs sender codec matching.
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
                        if let Some((k, _)) = trimmed.split_once('=') {
                            let key = k.trim();
                            // Strip sprop keys.
                            if sprop_keys.iter().any(|sk| key.eq_ignore_ascii_case(sk)) {
                                return None;
                            }
                            // Normalize H264 profile-level-id.
                            if let Some(plk) = plid_key
                                && key.eq_ignore_ascii_case(plk)
                                && trimmed.len() >= plk.len() + 7
                            {
                                let val = &trimmed[plk.len() + 1..];
                                if val.len() == 6 {
                                    let normalized = format!("{}00{}", &val[0..2], &val[4..6])
                                        .to_ascii_lowercase();
                                    return Some(format!("{}={}", key, normalized));
                                }
                            }
                        }
                        Some(trimmed.to_owned())
                    })
                    .collect::<Vec<_>>()
                    .join(";");
            }

            if kind == RtpCodecKind::Video {
                ensure_video_rtcp_feedback(&mut codec);
            }

            // Log the codec that will be used to create the transceiver.
            info!(
                "[{}] [{}] creating sender transceiver with codec: {}",
                stream,
                session,
                format_codec_for_log(&codec)
            );

            // Use a single SSRC for both the encoding and the track.
            // The rtc-layer write_rtp validates that packet.ssrc matches sender.track().await.ssrcs(),
            // so the track's SSRC must match the encoding's SSRC.
            let ssrc = rand::random::<u32>();

            let transceiver = peer
                .add_transceiver_from_kind(
                    kind,
                    Some(
                        RTCRtpTransceiverInit::default()
                            .with_direction(RTCRtpTransceiverDirection::Sendonly)
                            .with_streams(vec![])
                            .with_send_encodings(vec![
                                RTCRtpEncodingParameters::default()
                                    .with_rtp_coding_parameters(
                                        RTCRtpCodingParameters::default().with_ssrc(ssrc),
                                    )
                                    .with_codec(codec.clone()),
                            ]),
                    ),
                )
                .await?;

            let sender = transceiver
                .sender()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to get sender: {}", e))?
                .ok_or_else(|| anyhow::anyhow!("No sender found"))?;

            let params = sender
                .get_parameters()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to get parameters: {}", e))?;
            let sender_track = sender.track().await;
            let track_codec = sender_track.codec(ssrc).await;
            info!(
                "[{}] [{}] new sender, kind={}, ssrc={}, requested_codec={}, track_codec={}",
                stream,
                session,
                kind,
                params
                    .encodings
                    .first()
                    .map(|e| e.rtp_coding_parameters.ssrc.unwrap_or(0))
                    .unwrap_or(0),
                format_codec_for_log(&codec),
                track_codec
                    .as_ref()
                    .map(format_codec_for_log)
                    .unwrap_or_else(|| "<none>".to_string()),
            );

            Some(sender)
        } else {
            None
        })
    }

    /// Register a subscribe session. `session_id` is allocated by
    /// [`Self::new_subscription_peer`] and returned on success along with its
    /// cancellation token (cancelled on drop when the session is removed).
    #[allow(dead_code)]
    pub async fn add_subscribe(
        &self,
        peer: Arc<dyn PeerConnection>,
        cascade: Option<CascadeInfo>,
        media_info: MediaInfo,
        connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
        session_id: String,
    ) -> Result<(String, CancellationToken)> {
        self.add_subscribe_with_owner(
            peer,
            cascade,
            media_info,
            connection_state_rx,
            session_id,
            None,
        )
        .await
    }

    pub async fn add_subscribe_with_owner(
        &self,
        peer: Arc<dyn PeerConnection>,
        cascade: Option<CascadeInfo>,
        media_info: MediaInfo,
        connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
        session_id: String,
        owner: Option<AuthPrincipal>,
    ) -> Result<(String, CancellationToken)> {
        if matches!(
            *connection_state_rx.borrow(),
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            return Err(AppError::throw(
                "subscribe peer connection already failed or closed before registration",
            ));
        }
        let pre_reg_state_rx = connection_state_rx.clone();

        let transceivers = peer.get_transceivers().await;

        let mut video_sender = None;
        let mut audio_sender = None;

        for transceiver in transceivers {
            let sender = transceiver
                .sender()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to get sender: {}", e))?;
            let _kind = transceiver
                .current_direction()
                .await
                .map_err(|e| anyhow::anyhow!("Failed to get direction: {}", e))?;
            // Determine kind from the sender's track
            if let Some(ref s) = sender {
                let track_kind = s.track().await.kind().await;
                match track_kind {
                    RtpCodecKind::Video => video_sender = sender,
                    RtpCodecKind::Audio => audio_sender = sender,
                    _ => {}
                }
            }
        }

        let session_cancel = {
            let s = SubscribeRTCPeerConnection::new(
                cascade.clone(),
                (self.stream.clone(), session_id.clone()),
                (peer.clone(), media_info),
                self.publish_rtcp_channel.clone(),
                (
                    self.publish_tracks.clone(),
                    self.publish_tracks_change.clone(),
                ),
                (video_sender, audio_sender),
                super::subscribe::SubscribeRuntime {
                    connection_state_rx,
                    generation_id: *self.media_generation_id.read().await,
                    owner,
                },
            )
            .await;
            let session_cancel = s.dc_cancel_token();

            let mut subscribe_group = self.subscribe_group.write().await;
            if matches!(
                *pre_reg_state_rx.borrow(),
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
            ) {
                return Err(AppError::throw(
                    "subscribe peer connection already failed or closed before registration",
                ));
            }
            #[cfg(feature = "usage")]
            if let Some(usage) = self.usage.lock().unwrap().as_ref() {
                usage.track(&session_id, &self.stream, "whep", &peer, cascade.as_ref());
            }
            subscribe_group.push(s);
            drop(subscribe_group);
            *self.subscribe_leave_at.write().await = 0;
            session_cancel
        };

        metrics::SUBSCRIBE.inc();
        self.emit(Event::SubscribeStarted {
            stream: self.stream.clone(),
            session: session_id.clone(),
        });
        self.send_event();

        if cascade.is_some() {
            metrics::REFORWARD.inc();
        }

        Ok((session_id, session_cancel))
    }

    pub async fn remove_subscribe(&self, peer: Arc<dyn PeerConnection>) -> Result<()> {
        let old = {
            let mut subscribe_peers = self.subscribe_group.write().await;
            let Some(i) = subscribe_peers
                .iter()
                .position(|s| Arc::ptr_eq(&s.peer, &peer))
            else {
                // Already removed — idempotent no-op (see remove_publish).
                return Ok(());
            };
            let old = subscribe_peers.remove(i);
            let is_empty = subscribe_peers.is_empty();
            drop(subscribe_peers);
            if is_empty {
                *self.subscribe_leave_at.write().await = Utc::now().timestamp_millis();
            }
            old
        };

        self.do_remove_subscribe_cleanup(&old, SessionStopReason::PeerClosed)
            .await;
        Ok(())
    }

    /// Shared cleanup after a subscribe session has been removed from
    /// `self.subscribe_group`.  The caller must have already removed the entry
    /// from the vec (so the write lock is released before this runs),
    /// finalized `subscribe_leave_at`, and closed the peer (so the write
    /// loop has stopped and the final stats fold below is exact), since
    /// this emits the `SubscribeStopped` event and the paired
    /// `ForwardChanged` ping itself.
    async fn do_remove_subscribe_cleanup(
        &self,
        subscribe: &SubscribeRTCPeerConnection,
        reason: SessionStopReason,
    ) {
        // Fold the tail the stats tick has not seen yet, so stream/server
        // totals stay monotonic across subscriber churn.
        #[cfg(feature = "usage")]
        let usage = self.usage.lock().unwrap().clone();
        #[cfg(feature = "usage")]
        if let Some(usage) = usage {
            usage.finish(&subscribe.id, &format!("{reason:?}")).await;
        }
        self.fold_subscribe_final(subscribe);
        self.refresh_subscribe_bitrate().await;

        if subscribe.cascade.is_some() {
            metrics::REFORWARD.dec();
        }

        let mut session_info = subscribe.info().await;
        session_info.state = RTCPeerConnectionState::Closed;
        session_info.leave_at = Utc::now().timestamp_millis();
        // A closed session has no current rate; keep only its cumulative
        // counters.
        session_info.stats.bitrate = 0;
        let session_id = session_info.id.clone();

        {
            let mut closed_subscribe_sessions = self.closed_subscribe_sessions.write().await;
            closed_subscribe_sessions.push(session_info);
        }

        metrics::SUBSCRIBE.dec();
        self.emit(Event::SubscribeStopped {
            stream: self.stream.clone(),
            session: session_id,
            reason,
        });

        self.send_event();
    }

    pub(crate) async fn cleanup_closed_sessions(&self) {
        let now = Utc::now().timestamp_millis();
        let mut removed = false;
        {
            let mut closed_publish_sessions = self.closed_publish_sessions.write().await;
            let before = closed_publish_sessions.len();
            closed_publish_sessions.retain(|s| now - s.leave_at < CLOSED_SESSION_TTL_MS);
            if closed_publish_sessions.len() != before {
                removed = true;
            }
        }
        {
            let mut closed_subscribe_sessions = self.closed_subscribe_sessions.write().await;
            let before = closed_subscribe_sessions.len();
            closed_subscribe_sessions.retain(|s| now - s.leave_at < CLOSED_SESSION_TTL_MS);
            if closed_subscribe_sessions.len() != before {
                removed = true;
            }
        }
        // Purging an expired closed session changes the snapshot, so push an
        // event so SSE clients drop it instead of showing a stale ghost row.
        if removed {
            self.send_event();
        }
    }

    pub async fn select_kind_rid(&self, id: String, kind: RtpCodecKind, rid: String) -> Result<()> {
        let subscribe_group = self.subscribe_group.read().await;
        for subscribe in subscribe_group.iter() {
            if subscribe.id == id {
                subscribe.select_kind_rid(kind, rid)?;
                break;
            }
        }
        Ok(())
    }

    pub(crate) async fn subscribe_data_channel(
        &self,
        peer: Arc<dyn PeerConnection>,
        dc: Arc<dyn DataChannel>,
        from_client: bool,
    ) -> Result<()> {
        let (gate, cancel, channels, _spawn_cables) = {
            let subscribe_group = self.subscribe_group.read().await;
            match subscribe_group.iter().find(|s| Arc::ptr_eq(&s.peer, &peer)) {
                Some(s) => {
                    let spawn = from_client && !s.cables_spawned.swap(true, Ordering::Relaxed);
                    (
                        Some(s.connection_state_rx()),
                        s.dc_cancel_token(),
                        s.channels.clone(),
                        spawn,
                    )
                }
                None => {
                    // A late `on_data_channel` from a session that was already
                    // removed must not register forwarding tasks on the
                    // stream bus.
                    warn!(
                        "[{}] [subscribe] ignoring data channel of a stale session",
                        self.stream
                    );
                    return Ok(());
                }
            }
        };
        if _spawn_cables {
            // Boxed: see publish_data_channel.
            Box::pin(self.create_server_cables(&peer, false)).await;
        }
        // A subscriber's channel: its messages go to the publisher
        // (to_publisher), it receives what the publisher sends
        // (to_subscribers).
        let label = dc.label().await.unwrap_or_default();
        if from_client
            && let Some(cfg) = self.cables.declared(&label)
            && cfg.create
        {
            // See publish_data_channel: server-created cable channels win;
            // the client's same-label duplicate is closed.
            warn!(
                "[{}] [subscribe] closing client channel '{}': the cable is server-created",
                self.stream, label
            );
            let _ = dc.close().await;
            return Ok(());
        }
        channels
            .lock()
            .expect("channels lock poisoned")
            .insert(label.clone(), dc.clone());
        let bus = self.cables.route(&label);
        Self::data_channel_forward(
            &self.stream,
            dc,
            bus.to_publisher.clone(),
            bus.to_subscribers.subscribe(),
            gate,
            cancel,
        );
        Ok(())
    }

    /// Look up the open datachannel with `label` on the given session:
    /// the publish peer first, then the subscribers. Channels register when
    /// they are bridged onto a cable bus; a channel that closed mid-session
    /// leaves a stale entry, evicted on send failure (see
    /// [`Self::evict_cable_channel`]).
    pub(crate) async fn cable_channel(
        &self,
        session: &str,
        label: &str,
    ) -> Option<Arc<dyn DataChannel>> {
        {
            let publish = self.publish.read().await;
            if let Some(p) = publish.as_ref()
                && p.id == session
            {
                return p
                    .channels
                    .lock()
                    .expect("channels lock poisoned")
                    .get(label)
                    .cloned();
            }
        }
        let subscribe_group = self.subscribe_group.read().await;
        for subscribe in subscribe_group.iter() {
            if subscribe.id == session {
                return subscribe
                    .channels
                    .lock()
                    .expect("channels lock poisoned")
                    .get(label)
                    .cloned();
            }
        }
        None
    }

    /// Drop the stale registry entry for `dc` after a failed direct send —
    /// but only if the registry still holds that very channel (a rebuilt
    /// channel may have replaced it in the meantime).
    pub(crate) async fn evict_cable_channel(
        &self,
        session: &str,
        label: &str,
        dc: &Arc<dyn DataChannel>,
    ) {
        let channels = {
            let publish = self.publish.read().await;
            if let Some(p) = publish.as_ref()
                && p.id == session
            {
                Some(p.channels.clone())
            } else {
                None
            }
        };
        let channels = match channels {
            Some(channels) => Some(channels),
            None => {
                let subscribe_group = self.subscribe_group.read().await;
                subscribe_group
                    .iter()
                    .find(|s| s.id == session)
                    .map(|s| s.channels.clone())
            }
        };
        if let Some(channels) = channels {
            let mut channels = channels.lock().expect("channels lock poisoned");
            if channels.get(label).is_some_and(|c| Arc::ptr_eq(c, dc)) {
                channels.remove(label);
            }
        }
    }

    /// Emit the content-free change ping consumed by snapshot-based
    /// subscribers (SSE, net4mqtt).
    fn send_event(&self) {
        trace!("[{}] send forward event", self.stream);
        self.emit(Event::ForwardChanged {
            stream: self.stream.clone(),
        });
    }

    /// Emit a typed lifecycle event onto the manager-wide bus.
    fn emit(&self, event: Event) {
        let _ = self.lifecycle_sender.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::watch;

    #[tokio::test]
    async fn publish_connected_gate_blocks_until_connected() {
        let (tx, rx) = watch::channel(RTCPeerConnectionState::New);

        let task = tokio::spawn(wait_for_peer_connected(
            rx,
            std::time::Duration::from_secs(1),
            "publish rtcp",
        ));

        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(!task.is_finished());

        tx.send(RTCPeerConnectionState::Connected).unwrap();

        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn publish_connected_gate_fails_on_terminal_state() {
        for state in [
            RTCPeerConnectionState::Failed,
            RTCPeerConnectionState::Closed,
            RTCPeerConnectionState::Disconnected,
        ] {
            let (tx, rx) = watch::channel(RTCPeerConnectionState::New);
            tx.send(state).unwrap();

            let error =
                wait_for_peer_connected(rx, std::time::Duration::from_secs(1), "publish rtcp")
                    .await
                    .unwrap_err();
            let error = format!("{error:?}");

            assert!(error.contains("publish rtcp"));
            assert!(error.contains("before Connected"));
        }
    }

    #[tokio::test]
    async fn publish_connected_gate_times_out_with_context() {
        let (_tx, rx) = watch::channel(RTCPeerConnectionState::New);

        let error =
            wait_for_peer_connected(rx, std::time::Duration::from_millis(10), "manual twcc")
                .await
                .unwrap_err();
        let error = format!("{error:?}");

        assert!(error.contains("manual twcc"));
        assert!(error.contains("timed out"));
    }
}

#[cfg(test)]
mod dc_tests {
    use std::collections::VecDeque;
    use std::time::Duration;

    use rtc::peer_connection::event::{RTCError, RTCErrorDetailType};
    use tokio::sync::{broadcast, mpsc, watch};
    use webrtc::data_channel::{DataChannelEvent, RTCDataChannelMessage};

    use super::*;

    fn on_message(data: &[u8]) -> Option<DataChannelEvent> {
        Some(DataChannelEvent::OnMessage(
            RTCDataChannelMessage::default()
                .with_is_string(false)
                .with_data(bytes::BytesMut::from(data)),
        ))
    }

    /// Canned event source: yields the queued events, then pends forever —
    /// mirroring a data channel whose peer died without `OnClose` (the
    /// webrtc driver is aborted on close, so `poll()` never returns again).
    fn canned_poll(
        mut events: VecDeque<Option<DataChannelEvent>>,
    ) -> impl FnMut() -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<DataChannelEvent>> + Send>,
    > {
        move || {
            let event = events.pop_front();
            Box::pin(async move {
                match event {
                    Some(event) => event,
                    None => std::future::pending().await,
                }
            })
        }
    }

    /// Sink for the write loop: collects everything `send` is asked to send.
    type TestSend =
        Box<dyn Fn(bytes::BytesMut) -> std::future::Ready<std::result::Result<(), String>> + Send>;
    fn collect_sends() -> (mpsc::UnboundedReceiver<Vec<u8>>, TestSend) {
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let send = Box::new(move |data: bytes::BytesMut| {
            std::future::ready(tx.send(data.to_vec()).map_err(|e| e.to_string()))
        });
        (rx, send)
    }

    // ── read loop ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn read_loop_forwards_messages_until_close() {
        let events = VecDeque::from([
            on_message(b"a"),
            on_message(b"b"),
            Some(DataChannelEvent::OnClose),
        ]);
        let (tx, mut rx) = broadcast::channel::<Vec<u8>>(4);
        let task = tokio::spawn(dc_read_loop(
            "test".to_string(),
            canned_poll(events),
            tx,
            CancellationToken::new(),
        ));

        assert_eq!(rx.recv().await.unwrap(), b"a");
        assert_eq!(rx.recv().await.unwrap(), b"b");
        task.await.unwrap();
        // The bus sender left with the task.
        assert!(rx.recv().await.is_err());
    }

    #[tokio::test]
    async fn read_loop_ignores_non_message_events() {
        let events = VecDeque::from([
            Some(DataChannelEvent::OnOpen),
            Some(DataChannelEvent::OnError(RTCError::new(
                RTCErrorDetailType::DataChannelFailure,
                "test error",
            ))),
            Some(DataChannelEvent::OnClosing),
            Some(DataChannelEvent::OnBufferedAmountLow),
            Some(DataChannelEvent::OnBufferedAmountHigh),
            on_message(b"x"),
            Some(DataChannelEvent::OnClose),
        ]);
        let (tx, mut rx) = broadcast::channel::<Vec<u8>>(4);
        let task = tokio::spawn(dc_read_loop(
            "test".to_string(),
            canned_poll(events),
            tx,
            CancellationToken::new(),
        ));

        assert_eq!(rx.recv().await.unwrap(), b"x");
        task.await.unwrap();
        assert!(rx.recv().await.is_err());
    }

    #[tokio::test]
    async fn read_loop_exits_on_poll_none() {
        let events = VecDeque::from([on_message(b"a"), None]);
        let (tx, mut rx) = broadcast::channel::<Vec<u8>>(4);
        let task = tokio::spawn(dc_read_loop(
            "test".to_string(),
            canned_poll(events),
            tx,
            CancellationToken::new(),
        ));

        assert_eq!(rx.recv().await.unwrap(), b"a");
        task.await.unwrap();
    }

    /// A bus send fails when the bus has no active receivers. The read loop
    /// must drop the message and survive: receivers that attach later still
    /// get new messages, and the loop only ends with the session's cancel.
    #[tokio::test]
    async fn read_loop_survives_bus_without_receivers() {
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(4);
        drop(bus_rx);
        let cancel = CancellationToken::new();

        // A live event source (the canned poll exhausts; this one stays
        // open, so a message can still be delivered after a receiver
        // attaches).
        let (events_tx, events_rx) = mpsc::unbounded_channel::<DataChannelEvent>();
        let events_rx = std::sync::Arc::new(tokio::sync::Mutex::new(events_rx));
        let poll = move || {
            let events_rx = events_rx.clone();
            async move { events_rx.lock().await.recv().await }
        };
        let task = tokio::spawn(dc_read_loop(
            "test".to_string(),
            poll,
            bus_tx.clone(),
            cancel.clone(),
        ));

        // Dropped (no receivers), but the loop must survive.
        events_tx.send(on_message(b"a").unwrap()).unwrap();
        events_tx.send(on_message(b"b").unwrap()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!task.is_finished());

        // A receiver attaching later still gets new messages.
        let mut bus_rx = bus_tx.subscribe();
        events_tx.send(on_message(b"c").unwrap()).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(1), bus_rx.recv())
            .await
            .expect("read loop died after send without receivers")
            .unwrap();
        assert_eq!(got, b"c");

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("read loop leaked")
            .unwrap();
    }

    /// Regression: a dead peer never yields `OnClose`, so a poll that pends
    /// forever must still be interruptible by session teardown.
    #[tokio::test]
    async fn read_loop_cancel_breaks_pending_poll() {
        let (tx, _rx) = broadcast::channel::<Vec<u8>>(1);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(dc_read_loop(
            "test".to_string(),
            canned_poll(VecDeque::new()),
            tx,
            cancel.clone(),
        ));

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!task.is_finished());
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("read loop leaked on a pending poll")
            .unwrap();
    }

    // ── write loop ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn write_loop_delivers_messages() {
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(4);
        let (mut sent, send) = collect_sends();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            None,
            Duration::from_millis(50),
            cancel.clone(),
        ));

        bus_tx.send(b"m1".to_vec()).unwrap();
        bus_tx.send(b"m2".to_vec()).unwrap();
        assert_eq!(sent.recv().await.unwrap(), b"m1");
        assert_eq!(sent.recv().await.unwrap(), b"m2");

        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn write_loop_continues_after_lag() {
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(1);
        // Overflow the ring before the loop starts: the first recv lags.
        bus_tx.send(b"old".to_vec()).unwrap();
        bus_tx.send(b"new".to_vec()).unwrap();

        let (mut sent, send) = collect_sends();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            None,
            Duration::from_millis(50),
            cancel.clone(),
        ));

        assert_eq!(sent.recv().await.unwrap(), b"new");

        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn write_loop_exits_when_bus_closes() {
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(1);
        let (_sent, send) = collect_sends();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            None,
            Duration::from_millis(50),
            CancellationToken::new(),
        ));

        drop(bus_tx);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("write loop stuck after bus closed")
            .unwrap();
    }

    #[tokio::test]
    async fn write_loop_exits_on_send_error() {
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(1);
        let send = |_| async { Err::<(), _>("boom".to_string()) };
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            None,
            Duration::from_millis(50),
            CancellationToken::new(),
        ));

        bus_tx.send(b"m".to_vec()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("write loop stuck after send error")
            .unwrap();
    }

    /// A per-message send failure (oversized payload, or the channel still
    /// connecting) drops only that message: the loop stays alive and later
    /// messages are still delivered.
    #[tokio::test]
    async fn write_loop_drops_per_message_failures_and_survives() {
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(4);
        let (sent_tx, mut sent_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let send = move |data: bytes::BytesMut| {
            let sent_tx = sent_tx.clone();
            async move {
                if data.len() > 64 {
                    return Err(webrtc::error::Error::ErrOutboundPacketTooLarge);
                }
                if data.as_ref() == b"early" {
                    return Err(webrtc::error::Error::ErrDataChannelNotOpen);
                }
                sent_tx
                    .send(data.to_vec())
                    .map_err(|_| webrtc::error::Error::ErrDataChannelClosed)
            }
        };
        let cancel = CancellationToken::new();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            None,
            Duration::from_millis(50),
            cancel.clone(),
        ));

        bus_tx.send(vec![0u8; 300]).unwrap();
        bus_tx.send(b"early".to_vec()).unwrap();
        bus_tx.send(b"small".to_vec()).unwrap();
        assert_eq!(sent_rx.recv().await.unwrap(), b"small");
        assert!(!task.is_finished(), "write loop died on a droppable error");

        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn write_loop_gate_waits_for_connected() {
        let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(4);
        let (mut sent, send) = collect_sends();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            Some(state_rx),
            Duration::from_secs(5),
            cancel.clone(),
        ));

        bus_tx.send(b"m".to_vec()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            sent.try_recv().is_err(),
            "message sent before the peer Connected"
        );

        state_tx.send(RTCPeerConnectionState::Connected).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), sent.recv())
                .await
                .unwrap()
                .unwrap(),
            b"m"
        );

        // After the gate opens once, later messages flow without waiting.
        bus_tx.send(b"m2".to_vec()).unwrap();
        assert_eq!(sent.recv().await.unwrap(), b"m2");

        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn write_loop_gate_timeout_exits() {
        let (_state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(4);
        let (mut sent, send) = collect_sends();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            Some(state_rx),
            Duration::from_millis(20),
            CancellationToken::new(),
        ));

        bus_tx.send(b"m".to_vec()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("write loop stuck after gate timeout")
            .unwrap();
        assert!(sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn write_loop_gate_terminal_state_exits() {
        for state in [
            RTCPeerConnectionState::Failed,
            RTCPeerConnectionState::Closed,
            RTCPeerConnectionState::Disconnected,
        ] {
            let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
            state_tx.send(state).unwrap();
            let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(4);
            let (mut sent, send) = collect_sends();
            let task = tokio::spawn(dc_write_loop(
                "test".to_string(),
                bus_rx,
                send,
                Some(state_rx),
                Duration::from_secs(5),
                CancellationToken::new(),
            ));

            bus_tx.send(b"m".to_vec()).unwrap();
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .expect("write loop stuck on terminal gate state")
                .unwrap();
            assert!(sent.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn write_loop_gate_dropped_state_channel_exits() {
        let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
        drop(state_tx);
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(4);
        let (_sent, send) = collect_sends();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            Some(state_rx),
            Duration::from_secs(5),
            CancellationToken::new(),
        ));

        bus_tx.send(b"m".to_vec()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("write loop stuck after state channel closed")
            .unwrap();
    }

    #[tokio::test]
    async fn write_loop_cancel_during_gate_wait() {
        let (_state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(4);
        let (_sent, send) = collect_sends();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            Some(state_rx),
            Duration::from_secs(60),
            cancel.clone(),
        ));

        bus_tx.send(b"m".to_vec()).unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("write loop stuck in gate wait after cancel")
            .unwrap();
    }

    #[tokio::test]
    async fn write_loop_cancel_while_parked() {
        let (_bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(1);
        let (_sent, send) = collect_sends();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(dc_write_loop(
            "test".to_string(),
            bus_rx,
            send,
            None,
            Duration::from_millis(50),
            cancel.clone(),
        ));

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!task.is_finished());
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("write loop leaked on a parked recv")
            .unwrap();
    }

    // ── DataChannel metrics ───────────────────────────────────────────────

    /// The read loop counts every received message into the `in` series
    /// (server-wide and per-stream), the write loop counts a message only
    /// after it is actually written (`out`), and a lagged bus receiver lands
    /// in the dropped counter. Per-stream assertions use dedicated stream
    /// names so parallel tests cannot interfere; the server-wide dropped
    /// counter is asserted as a delta.
    #[tokio::test]
    async fn dc_loops_count_prometheus_metrics() {
        // Read side: two received messages, 2 + 3 payload bytes.
        let events = VecDeque::from([
            on_message(b"ab"),
            on_message(b"cde"),
            Some(DataChannelEvent::OnClose),
        ]);
        let (tx, _rx) = broadcast::channel::<Vec<u8>>(4);
        tokio::spawn(dc_read_loop(
            "dc-metrics-read".to_string(),
            canned_poll(events),
            tx,
            CancellationToken::new(),
        ))
        .await
        .unwrap();

        assert_eq!(
            metrics::STREAM_DATACHANNEL_BYTES_TOTAL
                .with_label_values(&["dc-metrics-read", "in"])
                .get(),
            5
        );
        assert!(
            metrics::DATACHANNEL_MESSAGES_TOTAL
                .with_label_values(&["in"])
                .get()
                >= 2
        );

        // Write side: the ring holds one message, so the first recv lags by
        // one and only the newer message is written and counted.
        let (bus_tx, bus_rx) = broadcast::channel::<Vec<u8>>(1);
        bus_tx.send(b"old".to_vec()).unwrap();
        bus_tx.send(b"new3".to_vec()).unwrap();
        let dropped_before = metrics::DATACHANNEL_DROPPED_TOTAL
            .with_label_values(&["out"])
            .get();

        let (mut sent, send) = collect_sends();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(dc_write_loop(
            "dc-metrics-write".to_string(),
            bus_rx,
            send,
            None,
            Duration::from_millis(50),
            cancel.clone(),
        ));

        assert_eq!(sent.recv().await.unwrap(), b"new3");
        cancel.cancel();
        task.await.unwrap();

        assert_eq!(
            metrics::STREAM_DATACHANNEL_BYTES_TOTAL
                .with_label_values(&["dc-metrics-write", "out"])
                .get(),
            4,
            "only the written message counts"
        );
        assert!(
            metrics::DATACHANNEL_MESSAGES_TOTAL
                .with_label_values(&["out"])
                .get()
                >= 1
        );
        assert!(
            metrics::DATACHANNEL_DROPPED_TOTAL
                .with_label_values(&["out"])
                .get()
                > dropped_before,
            "the lagged message lands in the dropped counter"
        );
    }

    // ── publish override decisions ────────────────────────────────────────

    #[test]
    fn override_allowed_decisions() {
        use RTCPeerConnectionState as S;
        let permissive = api::strategy::Strategy {
            override_publisher: true,
            ..Default::default()
        };
        let strict = api::strategy::Strategy {
            override_publisher: false,
            ..Default::default()
        };

        // Override on: a plain-WHIP incumbent always yields.
        assert!(override_allowed(&permissive, false, S::Connected));
        assert!(override_allowed(&permissive, false, S::New));

        // A cascade-pull incumbent never yields, whatever the strategy or
        // its state — its supervisor would reconnect and fight the
        // displacer.
        for state in [S::Connected, S::Disconnected, S::Failed, S::Closed] {
            assert!(!override_allowed(&permissive, true, state));
            assert!(!override_allowed(&strict, true, state));
        }

        // Override off + healthy incumbent: hard conflict (409).
        for state in [S::New, S::Connecting, S::Connected] {
            assert!(!override_allowed(&strict, false, state));
        }
        // Override off + dying plain-WHIP incumbent: replaceable, so a fast
        // reconnect does not bounce off the zombie with a 409.
        for state in [S::Disconnected, S::Failed, S::Closed] {
            assert!(override_allowed(&strict, false, state));
        }
    }

    // ── cable bridge lifecycle (stream-level hub) ─────────────────────────

    /// Cable UDP bridges are owned by the stream-level cable hub, not by the
    /// forward: dropping the hub (stream deleted) cancels a bridge and
    /// releases its listen port; a forward reset leaves the hub — and the
    /// port — untouched.
    #[cfg(feature = "source")]
    #[tokio::test]
    async fn cable_bridge_dies_with_hub_not_forward() {
        let probe = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let listen = probe.local_addr().unwrap();
        drop(probe);

        let entry = crate::config::StreamEntry {
            cables: vec![crate::config::CableConfig::new("control")],
            sources: vec![crate::config::SourceConfig {
                url: None,
                cables: vec![crate::config::CableEndpoint {
                    label: "control".to_string(),
                    url: format!("udp://0.0.0.0:{}?host=127.0.0.1&port=9", listen.port()),
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let hub = Arc::new(crate::stream::cable::CableHub::from_configs(&entry.cables));
        hub.attach_static_endpoints("test", &entry).await;
        // Probe with a wildcard bind: the bridge holds 0.0.0.0:P, and
        // wildcard-after-wildcard collides on every platform. Probing
        // 127.0.0.1:P instead only works on Linux — Windows lets a specific
        // bind succeed over a held wildcard one (no SO_EXCLUSIVEADDRUSE), so
        // the held port is not observable that way there (live777#504).
        let wildcard = std::net::SocketAddr::from(([0, 0, 0, 0], listen.port()));
        assert!(
            tokio::net::UdpSocket::bind(wildcard).await.is_err(),
            "bridge must hold its configured port"
        );

        // A forward reset swaps the forward but the hub is untouched.
        let (lifecycle_tx, _rx) = broadcast::channel(1);
        let forward = PeerForwardInternal::new(
            "test",
            IceConfig::unmuxed(vec![], vec![], false),
            hub.clone(),
            api::strategy::Strategy::default(),
            lifecycle_tx,
        );
        forward.close().await.unwrap();
        drop(forward);
        assert!(
            tokio::net::UdpSocket::bind(wildcard).await.is_err(),
            "forward close must not release the stream-level bridge's port"
        );

        // Deleting the stream drops the hub, which cancels the bridge.
        drop(hub);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while tokio::net::UdpSocket::bind(wildcard).await.is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "bridge port still held after the hub was dropped"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // ── pre-registration terminal state guards (live777#499) ──────────────

    struct NoopPeerHandler;

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for NoopPeerHandler {}

    #[tokio::test]
    async fn pre_registration_failed_or_closed_peer_is_rejected() {
        for terminal in [
            RTCPeerConnectionState::Failed,
            RTCPeerConnectionState::Closed,
        ] {
            let (lifecycle_tx, _rx) = broadcast::channel(4);
            let internal = PeerForwardInternal::new(
                "test-pre-reg",
                IceConfig::unmuxed(vec![], vec![], true),
                Arc::new(crate::stream::cable::CableHub::bare()),
                api::strategy::Strategy::default(),
                lifecycle_tx,
            );
            let peer: Arc<dyn PeerConnection> = Arc::new(
                PeerConnectionBuilder::new()
                    .with_handler(Arc::new(NoopPeerHandler))
                    .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                    .build()
                    .await
                    .unwrap(),
            );
            let (state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
            state_tx.send(terminal).unwrap();

            assert!(
                internal
                    .set_publish(peer.clone(), None, state_rx.clone())
                    .await
                    .is_err(),
                "set_publish must reject a peer already in {terminal}"
            );
            assert!(!internal.publish_is_some().await);

            let media_info = super::super::media::MediaInfo {
                _codec: vec![],
                video_transceiver: (0, 0, false),
                audio_transceiver: (0, 0),
                has_data_channel: false,
            };
            assert!(
                internal
                    .add_subscribe(
                        peer.clone(),
                        None,
                        media_info,
                        state_rx,
                        "sess-pre-reg".to_string(),
                    )
                    .await
                    .is_err(),
                "add_subscribe must reject a peer already in {terminal}"
            );
            assert!(!internal.has_subscribers().await);

            let _ = peer.close().await;
        }
    }
}
