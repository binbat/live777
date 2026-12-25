use std::future::Future;
use std::io::Cursor;
use std::sync::{Arc, Weak};
use std::time::Instant;

use anyhow::{Result, anyhow};
use auth::AuthPrincipal;
use chrono::Utc;
use rtc::sdp::SessionDescription;
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use webrtc::data_channel::DataChannel;
use webrtc::peer_connection::PeerConnection;
use webrtc::peer_connection::RTCPeerConnectionState;

use crate::forward::internal::{PUBLISH_CONNECTED_TIMEOUT, wait_for_peer_connected};
use crate::forward::message::SessionInfo;
use crate::forward::rtcp::{
    FirSequenceTracker, PUBLISHER_KEYFRAME_EGRESS_INTERVAL, PublisherKeyframeThrottle, RtcpMessage,
};

use super::media::MediaInfo;
use super::message::CascadeInfo;

/// Apply per-SSRC keyframe throttling and RFC 5104 FIR sequence assignment
/// around an outbound publisher RTCP write.
///
/// The cooldown window is only armed after `write_packet` succeeds, and
/// throttled FIR requests do not consume sequence numbers.
async fn write_rtcp_with_controls<F, Fut, E>(
    rtcp_message: RtcpMessage,
    media_ssrc: u32,
    now: Instant,
    keyframe_throttle: &mut PublisherKeyframeThrottle,
    fir_seq: &mut FirSequenceTracker,
    write_packet: F,
) -> Option<std::result::Result<(), E>>
where
    F: FnOnce(Box<dyn rtc::rtcp::packet::Packet + Send + Sync>) -> Fut,
    Fut: Future<Output = std::result::Result<(), E>>,
{
    let is_keyframe_request = matches!(
        rtcp_message,
        RtcpMessage::PictureLossIndication | RtcpMessage::FullIntraRequest
    );
    if is_keyframe_request
        && !keyframe_throttle.should_allow(media_ssrc, now, PUBLISHER_KEYFRAME_EGRESS_INTERVAL)
    {
        return None;
    }

    let seq = if matches!(rtcp_message, RtcpMessage::FullIntraRequest) {
        fir_seq.next(media_ssrc)
    } else {
        0
    };
    let packet = rtcp_message.to_rtcp_packet_with_fir_seq(media_ssrc, seq);
    let result = write_packet(packet).await;
    if is_keyframe_request && result.is_ok() {
        keyframe_throttle.record_sent(media_ssrc, now);
    }
    Some(result)
}

pub(crate) struct PublishRTCPeerConnection {
    pub(crate) id: String,
    pub(crate) peer: Arc<dyn PeerConnection>,
    pub(crate) media_info: MediaInfo,
    pub(crate) create_at: i64,
    pub(crate) cascade: Option<CascadeInfo>,
    pub(crate) owner: Option<AuthPrincipal>,
    connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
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
    pub(crate) channels:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<dyn DataChannel>>>>,
}

impl PublishRTCPeerConnection {
    pub(crate) async fn new(
        path: String,
        peer: Arc<dyn PeerConnection>,
        rtcp_recv: broadcast::Receiver<(RtcpMessage, u32)>,
        cascade: Option<CascadeInfo>,
        owner: Option<AuthPrincipal>,
        connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
    ) -> Result<Self> {
        let id = uuid::Uuid::new_v4().to_string();
        let peer_weak = Arc::downgrade(&peer);
        let remote_desc = peer
            .remote_description()
            .await
            .ok_or(anyhow!("not set remote_description"))?;
        let mut reader = Cursor::new(remote_desc.sdp.as_bytes());
        let sdp = SessionDescription::unmarshal(&mut reader)?;
        let media_info = MediaInfo::try_from(sdp)?;
        tokio::spawn(Self::peer_send_rtcp(
            path,
            id.clone(),
            peer_weak,
            rtcp_recv,
            connection_state_rx.clone(),
        ));
        Ok(Self {
            id,
            peer,
            media_info,
            create_at: Utc::now().timestamp_millis(),
            cascade,
            owner,
            connection_state_rx,
            dc_cancel: CancellationToken::new(),
            cables_spawned: std::sync::atomic::AtomicBool::new(false),
            channels: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        })
    }

    /// Current peer connection state, mirrored from the driver's state
    /// channel.
    pub(crate) fn connection_state(&self) -> RTCPeerConnectionState {
        *self.connection_state_rx.borrow()
    }

    /// This session's own connection-state channel, used to gate data-channel
    /// sends until the peer is Connected.
    pub(crate) fn connection_state_rx(&self) -> watch::Receiver<RTCPeerConnectionState> {
        self.connection_state_rx.clone()
    }

    /// Token that stops this session's data-channel forwarding tasks.
    pub(crate) fn dc_cancel_token(&self) -> CancellationToken {
        self.dc_cancel.clone()
    }

    /// `stats` carries this publisher's aggregated inbound counters. The
    /// peer does not own its tracks, so callers aggregate them from
    /// `publish_tracks` (see
    /// `PeerForwardInternal::aggregate_publish_stats`) and pass the result
    /// in — a publish `SessionInfo` never carries placeholder counters.
    pub(crate) async fn info(&self, stats: api::response::Stats) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            create_at: self.create_at,
            leave_at: 0,
            state: *self.connection_state_rx.borrow(),
            cascade: self.cascade.clone(),
            has_data_channel: self.media_info.has_data_channel,
            stats,
        }
    }

    async fn peer_send_rtcp(
        path: String,
        id: String,
        peer: Weak<dyn PeerConnection>,
        mut recv: broadcast::Receiver<(RtcpMessage, u32)>,
        connection_state_rx: watch::Receiver<RTCPeerConnectionState>,
    ) {
        let mut connected = false;
        let mut keyframe_throttle = PublisherKeyframeThrottle::default();
        let mut fir_seq = FirSequenceTracker::default();
        loop {
            let (rtcp_message, media_ssrc) = match recv.recv().await {
                Ok(msg) => msg,
                // RTCP feedback is periodic — a dropped burst is recoverable,
                // a silently dead sender is not.
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    debug!(
                        "[{}] [{}] RTCP receiver lagged, dropped {} messages",
                        path, id, n
                    );
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let Some(pc) = peer.upgrade() else {
                break;
            };
            if !connected {
                if let Err(err) = wait_for_peer_connected(
                    connection_state_rx.clone(),
                    PUBLISH_CONNECTED_TIMEOUT,
                    "publish RTCP send",
                )
                .await
                {
                    debug!(
                        "[{}] [{}] stop RTCP sender before Connected: {:?}",
                        path, id, err
                    );
                    break;
                }
                connected = true;
            }
            debug!(
                "[{}] [{}] ssrc : {} ,send rtcp : {:?}",
                path, id, media_ssrc, rtcp_message
            );
            // In v0.20, write_rtcp is on TrackLocal/TrackRemote, not PeerConnection.
            // Find the receiver track matching the SSRC and send RTCP via it.
            let receivers = pc.get_receivers().await;
            if receivers.is_empty() {
                continue;
            }
            let mut found = false;
            for receiver in &receivers {
                let track = receiver.track().await;
                let ssrcs = track.ssrcs().await;
                if ssrcs.contains(&media_ssrc) {
                    found = true;
                    let now = Instant::now();
                    match write_rtcp_with_controls(
                        rtcp_message,
                        media_ssrc,
                        now,
                        &mut keyframe_throttle,
                        &mut fir_seq,
                        |packet| track.write_rtcp(vec![packet]),
                    )
                    .await
                    {
                        Some(Ok(())) => debug!(
                            "[{}] [{}] wrote RTCP {:?} for ssrc {}",
                            path, id, rtcp_message, media_ssrc
                        ),
                        Some(Err(err)) => debug!(
                            "[{}] [{}] Failed to write RTCP for ssrc {}: {}",
                            path, id, media_ssrc, err
                        ),
                        None => debug!(
                            "[{}] [{}] Throttled RTCP {:?} for ssrc {}",
                            path, id, rtcp_message, media_ssrc
                        ),
                    }
                    break;
                }
            }
            if !found {
                debug!(
                    "[{}] [{}] No receiver found for ssrc {}",
                    path, id, media_ssrc
                );
            }
        }
    }
}

impl Drop for PublishRTCPeerConnection {
    fn drop(&mut self) {
        self.dc_cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::rtcp::payload_feedbacks::full_intra_request::{FirEntry, FullIntraRequest};
    use std::time::Duration;

    #[tokio::test]
    async fn publisher_rtcp_controls_throttle_and_sequence_fir() {
        let mut throttle = PublisherKeyframeThrottle::default();
        let mut fir_seq = FirSequenceTracker::default();
        let ssrc = 0x1234_5678;
        let t0 = Instant::now();

        // A failed write must not arm the cooldown or burn the next sequence on retry.
        let mut seen_seq = Vec::new();
        let res = write_rtcp_with_controls(
            RtcpMessage::FullIntraRequest,
            ssrc,
            t0,
            &mut throttle,
            &mut fir_seq,
            |pkt| {
                let fir = pkt.as_any().downcast_ref::<FullIntraRequest>().unwrap();
                seen_seq.push(fir.fir[0].sequence_number);
                async { Err::<(), &str>("boom") }
            },
        )
        .await;
        assert!(matches!(res, Some(Err("boom"))));
        assert_eq!(seen_seq, vec![1]);

        // Immediate retry is still allowed because the previous write failed.
        let res = write_rtcp_with_controls(
            RtcpMessage::FullIntraRequest,
            ssrc,
            t0 + Duration::from_millis(10),
            &mut throttle,
            &mut fir_seq,
            |pkt| {
                let fir = pkt.as_any().downcast_ref::<FullIntraRequest>().unwrap();
                assert_eq!(fir.media_ssrc, 0);
                assert_eq!(
                    fir.fir,
                    vec![FirEntry::default().with_ssrc(ssrc).with_sequence_number(2)]
                );
                seen_seq.push(fir.fir[0].sequence_number);
                async { Ok::<(), &str>(()) }
            },
        )
        .await;
        assert!(matches!(res, Some(Ok(()))));

        // PLI and FIR share the 500ms per-SSRC cooldown and throttled FIRs do not advance seq.
        let throttled_pli = write_rtcp_with_controls(
            RtcpMessage::PictureLossIndication,
            ssrc,
            t0 + Duration::from_millis(200),
            &mut throttle,
            &mut fir_seq,
            |_| async { Ok::<(), &str>(()) },
        )
        .await;
        assert!(throttled_pli.is_none());

        let throttled_fir = write_rtcp_with_controls(
            RtcpMessage::FullIntraRequest,
            ssrc,
            t0 + Duration::from_millis(400),
            &mut throttle,
            &mut fir_seq,
            |_| async { Ok::<(), &str>(()) },
        )
        .await;
        assert!(throttled_fir.is_none());

        // After 500ms the next FIR uses sequence 3 (not 4).
        let res = write_rtcp_with_controls(
            RtcpMessage::FullIntraRequest,
            ssrc,
            t0 + Duration::from_millis(510),
            &mut throttle,
            &mut fir_seq,
            |pkt| {
                let fir = pkt.as_any().downcast_ref::<FullIntraRequest>().unwrap();
                seen_seq.push(fir.fir[0].sequence_number);
                async { Ok::<(), &str>(()) }
            },
        )
        .await;
        assert!(matches!(res, Some(Ok(()))));
        assert_eq!(seen_seq, vec![1, 2, 3]);
    }
}
