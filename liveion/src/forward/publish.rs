use std::io::Cursor;
use std::sync::{Arc, Weak};

use anyhow::{Result, anyhow};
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
use crate::forward::rtcp::RtcpMessage;

use super::media::MediaInfo;
use super::message::CascadeInfo;

pub(crate) struct PublishRTCPeerConnection {
    pub(crate) id: String,
    pub(crate) peer: Arc<dyn PeerConnection>,
    pub(crate) media_info: MediaInfo,
    pub(crate) create_at: i64,
    pub(crate) cascade: Option<CascadeInfo>,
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
                    match track
                        .write_rtcp(vec![rtcp_message.to_rtcp_packet(media_ssrc)])
                        .await
                    {
                        Ok(()) => debug!(
                            "[{}] [{}] wrote RTCP {:?} for ssrc {}",
                            path, id, rtcp_message, media_ssrc
                        ),
                        Err(err) => debug!(
                            "[{}] [{}] Failed to write RTCP for ssrc {}: {}",
                            path, id, media_ssrc, err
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
