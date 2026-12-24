use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use tokio::sync::{Mutex, Notify, broadcast, watch};
#[cfg(feature = "source")]
use tracing::debug;
#[cfg(any(
    feature = "cascade",
    feature = "source-rtsp",
    feature = "source-sdp",
    feature = "source-whep",
    feature = "native-source",
    feature = "source-wayland",
    feature = "rtsp"
))]
use tracing::error;
#[cfg(any(
    feature = "source-rtsp",
    feature = "source-sdp",
    feature = "source-whep",
    feature = "rtsp"
))]
use tracing::trace;
#[cfg(any(
    feature = "source-rtsp",
    feature = "source-sdp",
    feature = "source-whep",
    feature = "native-source",
    feature = "source-wayland",
    feature = "rtsp"
))]
use tracing::warn;
use webrtc::peer_connection::crypto::RTCCryptoProvider;
use webrtc::peer_connection::transport::tcp_mux::TcpMux;
use webrtc::peer_connection::transport::udp_mux::UdpMux;
use webrtc::peer_connection::{
    PeerConnection, RTCIceCandidateInit, RTCIceServer, RTCPeerConnectionState,
    RTCSessionDescription,
};

#[cfg(feature = "cascade")]
use libwish::Client;

use crate::forward::internal::PeerForwardInternal;
use crate::forward::message::{ForwardInfo, Layer};
use crate::result::Result;
use crate::{AppError, constant};
#[cfg(feature = "source")]
pub use bridge::SourceBridge;
#[cfg(any(
    feature = "source-rtsp",
    feature = "source-sdp",
    feature = "source-whep",
    feature = "native-source",
    feature = "source-wayland",
    feature = "rtsp"
))]
use rtc::rtp::packet::Packet;
#[cfg(any(
    feature = "source-rtsp",
    feature = "source-sdp",
    feature = "source-whep",
    feature = "rtsp"
))]
use rtc::shared::marshal::Unmarshal;

use self::codec_compat::{fmtp_param_case_preserving, is_h265_codec, remove_fmtp_key};
use self::media::MediaInfo;
#[cfg(feature = "cascade")]
use self::message::CascadeInfo;
use crate::event::Event;

#[cfg(any(
    feature = "source-rtsp",
    feature = "source-sdp",
    feature = "source-whep",
    feature = "recorder"
))]
pub(crate) mod av1_assembler;
#[cfg(any(
    feature = "source-rtsp",
    feature = "source-sdp",
    feature = "source-whep"
))]
pub(crate) mod av1_repacketizer;
#[cfg(any(feature = "source", feature = "target"))]
pub(crate) mod channel;
pub(crate) mod codec_compat;
mod internal;
mod media;
pub mod message;
mod publish;
pub mod rtcp;
pub(crate) mod stats;
mod subscribe;
pub(crate) mod subscribe_feedback;
#[cfg(feature = "source")]
pub(crate) mod subscribe_quality;

pub(crate) mod track;

const ANSWER_ICE_CANDIDATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Session id reported for the synthesized publisher of a configured source
/// (RTSP pull / SDP file / native capture). Used both when synthesizing the
/// publish session in `PeerForward::info` and when emitting the source's
/// `PublishStarted`/`PublishStopped` lifecycle events in the manager.
pub(crate) const VIRTUAL_SOURCE_SESSION: &str = "virtual-source";

#[cfg(feature = "source")]
pub mod bridge;

/// Normalize an optional cascade credential into an `Authorization: Bearer <token>`
/// header map.
///
/// Accepts either a raw Bearer token (from `parse_whip_url`, `liveman`, or
/// `POST /api/cascade/{stream}`) or a legacy pre-prefixed `"Bearer <token>"`
/// value without doubling the scheme. An omitted or empty string (`""`)
/// produces `Ok(None)` so unauthenticated callers send no `Authorization`
/// header and do not clobber userinfo tokens in `whep(s)://` / `whip(s)://` URLs.
#[cfg(feature = "cascade")]
pub(crate) fn cascade_bearer_headers(
    token: Option<&str>,
) -> anyhow::Result<Option<http::HeaderMap>> {
    let Some(raw) = token.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let bearer_token = if raw
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer"))
        && raw.as_bytes().get(6).is_some_and(u8::is_ascii_whitespace)
    {
        let rest = raw[6..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        if rest.is_empty() {
            anyhow::bail!("empty Bearer token");
        }
        rest
    } else {
        raw
    };
    Client::get_auth_header_map(Some(bearer_token.to_owned()))
}

#[derive(Clone)]
pub struct PeerForward {
    pub(crate) stream: String,
    publish_lock: Arc<Mutex<()>>,
    pub(crate) internal: Arc<PeerForwardInternal>,
}

/// Outcome of [`PeerForward::remove_peer`], telling the caller how the
/// removal affects stream-level teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemovePeerOutcome {
    /// The removed session was the publisher.
    PublisherRemoved,
    /// The removed session was the last subscriber and no publisher is
    /// attached. Preliminary hint only — re-check with
    /// [`PeerForward::confirm_orphan_teardown`] before tearing down: a new
    /// publish setup may be in flight, and a virtual (source) publisher
    /// keeps the stream alive even though `publish` is `None`.
    Orphaned,
    /// The stream lives on (a publisher or other subscribers remain, or the
    /// session was not found).
    None,
}

/// Pure decision behind [`PeerForward::confirm_orphan_teardown`], extracted
/// so every branch can be unit-tested without real RTC peers.
fn orphan_teardown_safe(
    setup_in_progress: bool,
    has_publisher: bool,
    has_subscribers: bool,
    has_virtual_publisher: bool,
) -> bool {
    !setup_in_progress && !has_publisher && !has_subscribers && !has_virtual_publisher
}

#[cfg(feature = "recorder")]
#[derive(Clone, Debug)]
pub struct AudioTrackInfo {
    pub clock_rate: u32,
    pub channels: u16,
    pub codec_mime: String,
    pub fmtp: String,
}

#[cfg(feature = "recorder")]
#[derive(Clone, Debug)]
pub struct VideoTrackInfo {
    pub codec_mime: String,
    pub fmtp: String,
    pub payload_type: Option<u8>,
    pub ssrc: Option<u32>,
}

/// ICE and transport configuration for server-side peers and outgoing cascade peers.
#[derive(Clone)]
pub(crate) struct IceConfig {
    pub ice_servers: Vec<RTCIceServer>,
    pub ice_udp_addrs: Vec<SocketAddr>,
    /// Per-connection binds for outgoing cascade peers. These never reuse a
    /// server mux port, so multiple hops between the same two nodes remain
    /// independent.
    pub outgoing_ice: api::webrtc::IceClientAddrs,
    /// Single shared UDP socket every server-side session multiplexes over
    /// (fixed `udp://` port in `[webrtc] ice_addrs`); overrides `ice_udp_addrs`
    /// when set.
    pub udp_mux: Option<Arc<dyn UdpMux>>,
    /// Per-connection ICE-TCP bind addresses (ephemeral `tcp://` port in
    /// `[webrtc] ice_addrs`).
    pub ice_tcp_addrs: Vec<SocketAddr>,
    /// Single shared ICE-TCP listener every server-side session accepts on
    /// (fixed `tcp://` port in `[webrtc] ice_addrs`); adds passive TCP host
    /// candidates when set.
    pub tcp_mux: Option<Arc<dyn TcpMux>>,
    /// Shared crypto provider (reused with `UdpMuxDefault` when UDP muxed).
    pub crypto_provider: Option<Arc<dyn RTCCryptoProvider>>,
    /// Server-side sessions run as an ICE Lite agent (RFC 8445 section 2.7):
    /// answer with `a=ice-lite`, respond to connectivity checks but never
    /// initiate them, so trickled client candidates the server cannot use
    /// (browser mDNS `*.local`) no longer break session setup.
    pub ice_lite: bool,
}

impl IceConfig {
    #[cfg(test)]
    pub(crate) fn unmuxed(
        ice_servers: Vec<RTCIceServer>,
        ice_udp_addrs: Vec<SocketAddr>,
        ice_lite: bool,
    ) -> Self {
        Self {
            ice_servers,
            outgoing_ice: api::webrtc::IceClientAddrs {
                udp: ice_udp_addrs.clone(),
                tcp: Vec::new(),
            },
            ice_udp_addrs,
            udp_mux: None,
            ice_tcp_addrs: Vec::new(),
            tcp_mux: None,
            crypto_provider: None,
            ice_lite,
        }
    }
}

impl PeerForward {
    pub(crate) fn new(
        stream: impl ToString,
        ice: IceConfig,
        cables: Arc<crate::stream::cable::CableHub>,
        strategy: api::strategy::Strategy,
        lifecycle_sender: broadcast::Sender<Event>,
    ) -> Self {
        PeerForward {
            stream: stream.to_string(),
            publish_lock: Arc::new(Mutex::new(())),
            internal: Arc::new(PeerForwardInternal::new(
                stream,
                ice,
                cables,
                strategy,
                lifecycle_sender,
            )),
        }
    }

    /// This stream's cable hub (buses, declared cables, UDP bridges).
    pub(crate) fn cables(&self) -> Arc<crate::stream::cable::CableHub> {
        self.internal.cables.clone()
    }

    /// The open datachannel with `label` on the given session (publish peer
    /// first, then subscribers); see [`PeerForwardInternal::cable_channel`].
    pub(crate) async fn cable_channel(
        &self,
        session: &str,
        label: &str,
    ) -> Option<Arc<dyn webrtc::data_channel::DataChannel>> {
        self.internal.cable_channel(session, label).await
    }

    /// Evict a stale channel registry entry after a failed direct send; see
    /// [`PeerForwardInternal::evict_cable_channel`].
    pub(crate) async fn evict_cable_channel(
        &self,
        session: &str,
        label: &str,
        dc: &Arc<dyn webrtc::data_channel::DataChannel>,
    ) {
        self.internal.evict_cable_channel(session, label, dc).await
    }

    pub async fn add_ice_candidate(&self, session: String, ice_candidates: String) -> Result<()> {
        let ice_candidates = parse_ice_candidate(ice_candidates)?;
        if ice_candidates.is_empty() {
            return Ok(());
        }
        self.internal
            .add_ice_candidate(session, ice_candidates)
            .await
    }

    pub(crate) async fn remove_peer(&self, session: String) -> Result<RemovePeerOutcome> {
        self.internal.remove_peer(session).await
    }

    /// `true` while a new publisher is mid-handshake in `set_publish`, which
    /// holds `publish_lock` for the whole SDP/ICE setup (potentially
    /// seconds).
    pub(crate) fn publish_setup_in_progress(&self) -> bool {
        self.publish_lock.try_lock().is_err()
    }

    /// Millisecond timestamp of the last time the subscriber group became
    /// empty (0 while at least one subscriber is attached).
    pub(crate) async fn subscribe_leave_at(&self) -> i64 {
        self.internal.subscribe_leave_at().await
    }

    /// Re-check under the forward's locks whether this forward is a true
    /// orphan that is safe to tear down. Confirms the
    /// [`RemovePeerOutcome::Orphaned`] hint, closing the race between the
    /// hint and the actual stream removal: an in-flight publish handshake,
    /// a freshly attached publisher or subscriber, or a virtual (source)
    /// publisher all keep the stream alive.
    pub(crate) async fn confirm_orphan_teardown(&self) -> bool {
        let setup_in_progress = self.publish_setup_in_progress();
        let has_publisher = self.internal.publish_is_some().await;
        let has_subscribers = self.internal.has_subscribers().await;
        #[cfg(feature = "source")]
        let has_virtual_publisher = self.internal.has_virtual_publisher().await;
        #[cfg(not(feature = "source"))]
        let has_virtual_publisher = false;
        orphan_teardown_safe(
            setup_in_progress,
            has_publisher,
            has_subscribers,
            has_virtual_publisher,
        )
    }

    pub async fn close(&self) -> Result<()> {
        self.internal.close().await?;
        Ok(())
    }

    pub async fn info(&self) -> ForwardInfo {
        self.internal.info().await
    }

    /// Sample this stream's media counters; see
    /// [`PeerForwardInternal::sample_stats`]. Returns the byte deltas since
    /// the previous sample plus the live session counts.
    pub(crate) async fn sample_stats(&self) -> stats::StreamSample {
        self.internal.sample_stats().await
    }

    /// Register a direct-tap consumer's media counter (its virtual
    /// subscriber id); see [`PeerForwardInternal::add_tap_stats`].
    #[cfg_attr(
        not(any(feature = "target-rtp", feature = "target-rtsp")),
        allow(dead_code)
    )]
    pub(crate) fn add_tap_stats(&self, id: String, stats: Arc<stats::MediaStats>) {
        self.internal.add_tap_stats(id, stats);
    }

    /// Detach a direct-tap consumer, folding its un-sampled tail; see
    /// [`PeerForwardInternal::remove_tap_stats`].
    #[cfg_attr(
        not(any(
            feature = "rtsp",
            feature = "recorder",
            feature = "target-rtp",
            feature = "target-rtsp"
        )),
        allow(dead_code)
    )]
    pub(crate) async fn remove_tap_stats(&self, id: &str) {
        self.internal.remove_tap_stats(id).await;
    }

    pub(crate) fn strategy(&self) -> &api::strategy::Strategy {
        &self.internal.strategy
    }

    pub(crate) async fn cleanup_closed_sessions(&self) {
        self.internal.cleanup_closed_sessions().await;
    }

    /// No active subscriber sessions. Used by the on-demand supervisor to
    /// decide when a stream's sources can be stopped.
    #[cfg(feature = "source")]
    pub(crate) async fn has_no_subscribers(&self) -> bool {
        !self.internal.has_subscribers().await
    }

    /// No live WHIP/cascade publisher (virtual source tracks don't count).
    #[cfg(feature = "source")]
    pub(crate) async fn has_no_live_publisher(&self) -> bool {
        !self.internal.publish_is_some().await
    }

    #[cfg(feature = "source")]
    pub async fn get_subscribe_peer(&self, session_id: &str) -> Option<Arc<dyn PeerConnection>> {
        let subscribe_group = self.internal.subscribe_group.read().await;
        for subscribe in subscribe_group.iter() {
            if subscribe.id == session_id {
                return Some(subscribe.peer.clone());
            }
        }

        None
    }
}

/// Parse the transport-wide-cc RTP header extension ID from an SDP.
/// Returns 0 if not found.
const TWCC_URI: &str = "http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01";

fn parse_twcc_ext_id_from_sdp(sdp: &str) -> u8 {
    for line in sdp.lines() {
        let line = line.trim();
        if line.starts_with("a=extmap:") && line.contains(TWCC_URI) {
            // Format: a=extmap:<id> <URI>
            if let Some(id_part) = line.strip_prefix("a=extmap:")
                && let Some(id_str) = id_part.split_whitespace().next()
                && let Ok(id) = id_str.parse::<u8>()
            {
                return id;
            }
        }
    }
    0
}

// publish
impl PeerForward {
    pub async fn set_publish(
        &self,
        mut offer: RTCSessionDescription,
    ) -> Result<(RTCSessionDescription, String)> {
        // Held for the whole displace-and-handshake: serializes publishes
        // against each other and keeps `publish_setup_in_progress` true, so
        // stream teardown is vetoed while a new publisher is mid-flight.
        // (This must bind: `let _ =` would drop the guard immediately.)
        let _publish_guard = self.publish_lock.lock().await;

        // mediamtx-style override: the new publish displaces the incumbent
        // (`strategy.override_publisher`), unless the incumbent is a cascade
        // pull — that always conflicts. An incumbent that is already
        // disconnecting/failing is displaced even when the stream opted out,
        // so a fast reconnect does not bounce off the zombie with a 409.
        self.internal.replace_publish().await?;

        offer.sdp = strip_unusable_remote_ice_candidates(&offer.sdp);
        let media_info = MediaInfo::try_from(unmarshal_sdp(&offer.sdp)?)?;
        let media_profile = media_info.profile();
        let generation_decision = self
            .internal
            .decide_publish_generation(&media_profile)
            .await;

        // Parse negotiated TWCC extmap ID from the publisher's SDP offer.
        // This ID is used by the inbound RTP probe to correctly identify the
        // transport-wide-cc header extension (instead of guessing).
        let twcc_ext_id = parse_twcc_ext_id_from_sdp(&offer.sdp);
        self.internal.set_twcc_ext_id(twcc_ext_id);

        let (peer, gather_complete, connection_state_rx) =
            self.new_publish_peer(media_info.clone()).await?;

        // From here on the peer is not yet registered as a session, so any
        // failure must close it explicitly — nothing else will clean it up.
        let result = async {
            let description = peer_complete(offer, peer.clone(), gather_complete).await?;

            self.internal
                .apply_publish_generation(&generation_decision, media_profile)
                .await?;

            let session = self
                .internal
                .set_publish(peer.clone(), None, connection_state_rx)
                .await?;

            // Server-side cable channels are created on the session's first
            // inbound channel (see create_server_cables). A peer without an
            // m=application section can never carry them — surface that.
            if !media_info.has_data_channel && self.internal.has_server_cables() {
                tracing::warn!(
                    "[{}] cables are declared but the peer offered no datachannel section; \
                     server-created cables skipped",
                    self.stream
                );
            }

            Ok((description, session))
        }
        .await;
        if result.is_err() {
            let _ = peer.close().await;
        }
        result
    }

    /// Ensure the publish slot is free for a cascade pull: a dead
    /// cascade-pull incumbent (its hop lost the network) is replaced instead
    /// of fought — liveman's supervisor re-issues the pull, and replacing
    /// keeps subscribers attached via the media-generation machinery. A live
    /// incumbent is supervised and would fight its way back, so anything
    /// else publishing is a hard conflict.
    #[cfg(feature = "cascade")]
    async fn ensure_publish_slot_for_pull(&self) -> Result<()> {
        self.internal.replace_dead_cascade_pull_incumbent().await?;
        if self.internal.publish_is_some().await {
            return Err(AppError::stream_already_exists(
                "A connection has already been established",
            ));
        }
        Ok(())
    }

    #[cfg(feature = "cascade")]
    pub async fn publish_pull(&self, src: String, token: Option<String>) -> Result<()> {
        // Fast path before taking the lock.
        self.ensure_publish_slot_for_pull().await?;

        // Held for the whole handshake, as in `set_publish`. The only
        // displacement a cascade pull performs is replacing a *dead*
        // cascade-pull incumbent (see above); anything else publishing is a
        // hard conflict.
        let _publish_guard = self.publish_lock.lock().await;

        self.ensure_publish_slot_for_pull().await?;

        let media_info = MediaInfo {
            _codec: vec![],
            video_transceiver: (1, 0, false),
            audio_transceiver: (1, 0),
            has_data_channel: false,
        };
        let media_profile = media_info.profile();
        let generation_decision = self
            .internal
            .decide_publish_generation(&media_profile)
            .await;

        let (peer, gather_complete, connection_state_rx) = self
            .internal
            .new_publish_peer(
                media_info,
                Arc::downgrade(&self.internal),
                internal::IceDirection::Outgoing,
            )
            .await?;

        // From here on the peer is not yet registered as a session, so any
        // failure must close it explicitly — nothing else will clean it up.
        let result = async {
            let offer = peer.create_offer(None).await?;
            peer.set_local_description(offer).await?;
            gather_complete.notified().await;

            let description = peer
                .pending_local_description()
                .await
                .ok_or(AppError::throw("pending_local_description error"))?;

            let auth_headers = cascade_bearer_headers(token.as_deref())?;
            let mut client = Client::new(src.clone(), auth_headers);
            let resolved_token = client.authorization_header();

            let (target_sdp, _) = client
                .wish(description.sdp.clone())
                .await
                .map_err(AppError::InternalServerError)?;
            let _ = peer.set_remote_description(target_sdp).await;
            self.internal
                .apply_publish_generation(&generation_decision, media_profile)
                .await?;
            self.internal
                .set_publish(
                    peer.clone(),
                    Some(CascadeInfo {
                        source_url: Some(libwish::redact_url(&src)),
                        target_url: None,
                        token: resolved_token,
                        session_url: client.session_url,
                    }),
                    connection_state_rx,
                )
                .await?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = peer.close().await;
        }
        result
    }

    async fn new_publish_peer(
        &self,
        media_info: MediaInfo,
    ) -> Result<(
        Arc<dyn PeerConnection>,
        Arc<Notify>,
        watch::Receiver<RTCPeerConnectionState>,
    )> {
        self.internal
            .new_publish_peer(
                media_info,
                Arc::downgrade(&self.internal),
                internal::IceDirection::Server,
            )
            .await
    }

    pub async fn layers(&self) -> Result<Vec<Layer>> {
        if self.internal.publish_is_svc().await {
            let mut layers = vec![];
            for rid in self.internal.publish_svc_rids().await? {
                layers.push(Layer {
                    encoding_id: rid.to_owned(),
                });
            }
            Ok(layers)
        } else {
            Err(AppError::throw("not layers"))
        }
    }

    #[cfg(feature = "recorder")]
    pub async fn first_audio_track_info(&self) -> Option<AudioTrackInfo> {
        let tracks = self.internal.publish_tracks.read().await;
        for track in tracks.iter() {
            match track {
                track::PublishTrackRemote::Real { track, .. } => {
                    let kind = track.kind().await;
                    if kind == RtpCodecKind::Audio {
                        let ssrcs = track.ssrcs().await;
                        let first_ssrc = ssrcs.first().copied().unwrap_or(0);
                        if let Some(params) = track.codec(first_ssrc).await {
                            return Some(AudioTrackInfo {
                                clock_rate: params.clock_rate,
                                channels: params.channels,
                                codec_mime: params.mime_type.clone(),
                                fmtp: params.sdp_fmtp_line.clone(),
                            });
                        }
                    }
                }
                #[cfg(feature = "source")]
                track::PublishTrackRemote::Virtual(track) => {
                    if track.kind == RtpCodecKind::Audio {
                        return Some(AudioTrackInfo {
                            clock_rate: track.codec_params.rtp_codec.clock_rate,
                            channels: track.codec_params.rtp_codec.channels,
                            codec_mime: track.codec_params.rtp_codec.mime_type.clone(),
                            fmtp: track.codec_params.rtp_codec.sdp_fmtp_line.clone(),
                        });
                    }
                }
            }
        }
        None
    }

    #[cfg(feature = "recorder")]
    pub async fn first_video_track_info(&self) -> Option<VideoTrackInfo> {
        let tracks = self.internal.publish_tracks.read().await;
        for track in tracks.iter() {
            match track {
                track::PublishTrackRemote::Real { track, .. } => {
                    let kind = track.kind().await;
                    if kind == RtpCodecKind::Video {
                        let ssrcs = track.ssrcs().await;
                        let first_ssrc = ssrcs.first().copied().unwrap_or(0);
                        if let Some(params) = track.codec(first_ssrc).await {
                            return Some(VideoTrackInfo {
                                codec_mime: params.mime_type.clone(),
                                fmtp: params.sdp_fmtp_line.clone(),
                                payload_type: None,
                                ssrc: ssrcs.first().copied(),
                            });
                        }
                    }
                }
                #[cfg(feature = "source")]
                track::PublishTrackRemote::Virtual(track) => {
                    if track.kind == RtpCodecKind::Video {
                        return Some(VideoTrackInfo {
                            codec_mime: track.codec_params.rtp_codec.mime_type.clone(),
                            fmtp: track.codec_params.rtp_codec.sdp_fmtp_line.clone(),
                            payload_type: Some(track.codec_params.payload_type),
                            ssrc: None,
                        });
                    }
                }
            }
        }
        None
    }

    #[cfg(any(
        feature = "recorder",
        feature = "rtsp",
        feature = "target-rtp",
        feature = "target-rtsp"
    ))]
    pub fn subscribe_tracks_change(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.internal.subscribe_publish_tracks_change()
    }

    /// Snapshot of the current publish tracks (clone), for media taps that
    /// need per-track codec/subscribe handles (e.g. the RTP multicast
    /// target).
    #[cfg(any(feature = "target-rtp", feature = "target-rtsp"))]
    pub(crate) async fn publish_tracks(&self) -> Vec<track::PublishTrackRemote> {
        self.internal.publish_tracks.read().await.clone()
    }

    /// Wait until the forward has every publish track the current publisher
    /// negotiated, then return the full set. `PublishStarted` fires when the
    /// session is negotiated; the tracks arrive afterwards, one `on_track`
    /// each, so snapshotting the first non-empty set would race an AV
    /// publisher into a partial send (video-only when the video track lands
    /// first). The expected counts come from the publish session's
    /// negotiated media info. Virtual publishers (source bridges, RTSP
    /// pushes) carry no session media info — their tracks are added before
    /// a media tap can observe them — so a non-empty snapshot is accepted
    /// for them.
    ///
    /// The change notification is subscribed before the first snapshot so a
    /// track added in between is still observed. The bus does not replay:
    /// media that became available before the caller started is only
    /// visible through the snapshot.
    #[cfg(any(feature = "target-rtp", feature = "target-rtsp"))]
    pub(crate) async fn wait_for_publish_tracks(
        &self,
    ) -> anyhow::Result<Vec<track::PublishTrackRemote>> {
        let mut rx = self.subscribe_tracks_change();

        loop {
            let (expected_video, expected_audio) = self
                .internal
                .negotiated_publish_track_counts()
                .await
                .unwrap_or((0, 0));

            let tracks = self.publish_tracks().await;
            let video = tracks
                .iter()
                .filter(|t| t.kind() == RtpCodecKind::Video)
                .count();
            let audio = tracks
                .iter()
                .filter(|t| t.kind() == RtpCodecKind::Audio)
                .count();
            if !tracks.is_empty() && video >= expected_video && audio >= expected_audio {
                return Ok(tracks);
            }

            tokio::select! {
                _ = rx.recv() => continue,
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    anyhow::bail!("Timeout waiting for publish tracks");
                }
            }
        }
    }

    #[cfg(feature = "recorder")]
    pub(crate) async fn negotiated_publish_track_counts(&self) -> Option<(usize, usize)> {
        self.internal.negotiated_publish_track_counts().await
    }

    #[cfg(feature = "recorder")]
    pub async fn first_video_track(
        &self,
    ) -> Option<Arc<dyn webrtc::media_stream::track_remote::TrackRemote>> {
        self.internal.first_video_track().await
    }

    #[cfg(any(feature = "recorder", feature = "target-rtp", feature = "target-rtsp"))]
    pub async fn send_rtcp_to_publish(&self, message: rtcp::RtcpMessage, ssrc: u32) -> Result<()> {
        self.internal.send_rtcp_to_publish(message, ssrc).await
    }

    #[cfg(feature = "recorder")]
    pub async fn subscribe_audio_rtp(
        &self,
    ) -> Option<tokio::sync::broadcast::Receiver<track::ForwardData>> {
        let tracks = self.internal.publish_tracks.read().await;
        for t in tracks.iter() {
            if t.kind() == RtpCodecKind::Audio {
                return Some(t.subscribe());
            }
        }
        None
    }
}

// subscribe
impl PeerForward {
    /// Inject the publisher's H264/H265 codec parameters into the WHEP answer
    /// SDP.  Chrome creates a decoder only for the *first* codec of each type
    /// listed in the m=video line.  We update every H264 fmtp to match the
    /// publisher's actual packetization-mode and add sprop so Chrome
    /// initializes its decoder correctly regardless of which PT it picks.
    async fn inject_publisher_sprop(&self, sdp: &str) -> String {
        let video_codec = self.internal.publisher_codec(RtpCodecKind::Video).await;
        let Some(ref codec) = video_codec else {
            tracing::debug!("inject_publisher_sprop: no publisher codec, returning SDP unchanged");
            return sdp.to_owned();
        };

        let mut lines: Vec<String> = sdp.lines().map(|l| l.to_owned()).collect();

        // H264: the sender was already created with the normalized codec
        // (packetization-mode, profile-level-id) in internal.rs.
        //
        // We previously patched these parameters into the answer SDP here,
        // but replace_fmtp_key would reorder the fmtp params.  RTSP test
        // failures revealed that livetwo and rsmpeg compare fmtp strings
        // exactly, so the reordering broke codec matching for non-browser
        // subscribers.  Chrome receives SPS/PPS in-band — the STAP-A NRI
        // fix in subscribe.rs ensures correct handling — so removing this
        // patch has no impact on browser clients.
        //
        // H265: the sender kept sprop-vps/sps/pps.  We replace them with the
        // publisher's actual values so the answer correctly describes the
        // stream being forwarded.

        if is_h265_codec(codec) {
            for key in ["sprop-vps", "sprop-sps", "sprop-pps"] {
                if let Some(value) = fmtp_param_case_preserving(&codec.sdp_fmtp_line, key) {
                    for line in lines.iter_mut() {
                        // H265 fmtp lines are identified by level-id.
                        // Only replace sprop if the line already has it,
                        // for the same reason as H264 above.
                        if line.starts_with("a=fmtp:")
                            && line.contains("level-id")
                            && line.contains(key)
                        {
                            *line = remove_fmtp_key(line, key);
                            *line = format!("{};{}={}", line.trim_end_matches(';'), key, value);
                        }
                    }
                }
            }
        }

        lines.join("\r\n") + "\r\n"
    }

    pub async fn add_subscribe(
        &self,
        mut offer: RTCSessionDescription,
    ) -> Result<(RTCSessionDescription, String)> {
        offer.sdp = strip_unusable_remote_ice_candidates(&offer.sdp);
        let media_info = MediaInfo::try_from(unmarshal_sdp(&offer.sdp)?)?;
        let (peer, gather_complete, connection_state_rx, session_id) =
            self.new_subscription_peer(media_info.clone()).await?;

        // From here on the peer is not yet registered as a session, so any
        // failure must close it explicitly — nothing else will clean it up.
        let result = async {
            let sdp = peer_complete(offer, peer.clone(), gather_complete).await?;

            // Inject the publisher's H264/H265 codec parameters into the answer
            // so browsers can initialize their decoders without waiting for
            // in-band parameter sets.  Only *replaces* sprop keys that are
            // already present in the answer — never adds new keys, which would
            // cause codec mismatch for non-browser clients (livetwo, rsmpeg).
            let mut sdp = sdp;
            sdp.sdp = self.inject_publisher_sprop(&sdp.sdp).await;

            let has_data_channel = media_info.has_data_channel;
            let session = self
                .internal
                .add_subscribe(
                    peer.clone(),
                    None,
                    media_info,
                    connection_state_rx,
                    session_id,
                )
                .await?;

            // Server-side cable channels are created on the session's first
            // inbound channel (see create_server_cables). A peer without an
            // m=application section can never carry them — surface that.
            if !has_data_channel && self.internal.has_server_cables() {
                tracing::warn!(
                    "[{}] cables are declared but the peer offered no datachannel section; \
                     server-created cables skipped",
                    self.stream
                );
            }

            Ok((sdp, session))
        }
        .await;
        if result.is_err() {
            let _ = peer.close().await;
        }
        result
    }

    #[cfg(feature = "cascade")]
    pub async fn subscribe_push(&self, dst: String, token: Option<String>) -> Result<String> {
        let media_info = MediaInfo {
            _codec: vec![],
            video_transceiver: (0, 1, false),
            audio_transceiver: (0, 1),
            has_data_channel: false,
        };

        let (peer, gather_complete, connection_state_rx, session_id) = self
            .internal
            .new_subscription_peer(
                media_info.clone(),
                Arc::downgrade(&self.internal),
                internal::IceDirection::Outgoing,
            )
            .await?;

        // From here on the peer is not yet registered as a session, so any
        // failure must close it explicitly — nothing else will clean it up.
        let result = async {
            let offer: RTCSessionDescription = peer.create_offer(None).await?;
            peer.set_local_description(offer).await?;
            gather_complete.notified().await;

            let description = peer
                .pending_local_description()
                .await
                .ok_or(AppError::throw("pending_local_description error"))?;

            let auth_headers = cascade_bearer_headers(token.as_deref())?;
            let mut client = Client::new(dst.clone(), auth_headers);
            let resolved_token = client.authorization_header();

            let (target_sdp, _) = client.wish(description.sdp.clone()).await.map_err(|err| {
                error!(
                    "cascade push dst: {}, err: {}",
                    libwish::redact_url(&dst),
                    err
                );
                AppError::InternalServerError(err)
            })?;
            self.internal
                .add_subscribe(
                    peer.clone(),
                    Some(CascadeInfo {
                        source_url: None,
                        target_url: Some(libwish::redact_url(&dst)),
                        token: resolved_token,
                        session_url: client.session_url,
                    }),
                    media_info,
                    connection_state_rx,
                    session_id.clone(),
                )
                .await?;
            // Propagate a bad answer instead of reporting an established
            // session that cannot carry media: the error path closes the
            // peer and removes the registered session directly.
            peer.set_remote_description(target_sdp).await?;
            Ok(session_id)
        }
        .await;
        if result.is_err() {
            let _ = peer.close().await;
            // close() does not reliably surface the Closed event (the driver
            // task is aborted first), so a session registered above would
            // linger as a New-state zombie, leaking REFORWARD capacity and
            // pinning the stream. Remove it directly; idempotent when
            // registration never happened or cleanup already ran.
            let _ = self.internal.remove_subscribe(peer.clone()).await;
        }
        result
    }

    async fn new_subscription_peer(
        &self,
        media_info: MediaInfo,
    ) -> Result<(
        Arc<dyn PeerConnection>,
        Arc<Notify>,
        watch::Receiver<RTCPeerConnectionState>,
        String,
    )> {
        self.internal
            .new_subscription_peer(
                media_info,
                Arc::downgrade(&self.internal),
                internal::IceDirection::Server,
            )
            .await
    }

    pub async fn select_layer(&self, session: String, layer: Option<Layer>) -> Result<()> {
        let rid = if let Some(layer) = layer {
            layer.encoding_id
        } else {
            self.internal.publish_svc_rids().await?[0].clone()
        };

        self.internal
            .select_kind_rid(session, RtpCodecKind::Video, rid)
            .await
    }

    pub async fn change_resource(
        &self,
        session: String,
        (kind, enabled): (String, bool),
    ) -> Result<()> {
        let codec_type = RtpCodecKind::from(kind.as_str());
        if codec_type == RtpCodecKind::Unspecified {
            return Err(AppError::throw("kind unspecified"));
        }

        let rid = if enabled {
            constant::RID_ENABLE.to_string()
        } else {
            constant::RID_DISABLE.to_string()
        };

        self.internal
            .select_kind_rid(session, codec_type, rid)
            .await
    }

    #[cfg(feature = "recorder")]
    pub async fn subscribe_video_rtp(
        &self,
    ) -> Option<tokio::sync::broadcast::Receiver<track::ForwardData>> {
        let tracks = self.internal.publish_tracks.read().await;
        for t in tracks.iter() {
            if t.kind() == RtpCodecKind::Video {
                return Some(t.subscribe());
            }
        }
        None
    }
}

async fn peer_complete(
    offer: RTCSessionDescription,
    peer: Arc<dyn PeerConnection>,
    gather_complete: Arc<Notify>,
) -> Result<RTCSessionDescription> {
    peer.set_remote_description(offer).await?;
    let answer = peer.create_answer(None).await?;
    peer.set_local_description(answer).await?;

    // Wait for ICE gathering to complete so the answer carries srflx/relay
    // candidates, not just the host candidates that win the race to appear
    // first (live777#499).  Host-only gathering (ICE lite, no ICE servers)
    // completes immediately, so the deadline only bites when a STUN/TURN
    // server is unreachable — gathering can then stall indefinitely, and the
    // partial description is the best available answer.
    let deadline = tokio::time::sleep(ANSWER_ICE_CANDIDATE_TIMEOUT);
    tokio::pin!(deadline);

    tokio::select! {
        _ = gather_complete.notified() => {}
        _ = &mut deadline => {
            tracing::warn!(
                "ICE candidate gathering timed out after {}ms, using partial description",
                ANSWER_ICE_CANDIDATE_TIMEOUT.as_millis()
            );
        }
    }

    let description = peer
        .local_description()
        .await
        .ok_or(anyhow::anyhow!("failed to get local description"))?;

    Ok(description)
}

#[cfg(test)]
fn sdp_has_ice_candidate(sdp: &str) -> bool {
    sdp.lines().any(|line| line.starts_with("a=candidate:"))
}

fn unmarshal_sdp(sdp_str: &str) -> Result<rtc::sdp::SessionDescription> {
    let mut reader = Cursor::new(sdp_str);
    Ok(rtc::sdp::SessionDescription::unmarshal(&mut reader)?)
}

fn strip_unusable_remote_ice_candidates(sdp: &str) -> String {
    sdp.lines()
        .filter(|line| {
            let unusable = is_unusable_remote_ice_candidate_line(line);
            if unusable {
                tracing::warn!("Skipping unusable remote ICE candidate in SDP offer: {line}");
            }
            !unusable
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_unusable_remote_ice_candidate_line(line: &str) -> bool {
    let Some(candidate) = line
        .trim()
        .strip_prefix("a=candidate:")
        .or_else(|| line.trim().strip_prefix("candidate:"))
    else {
        return false;
    };

    let Some(addr) = candidate.split_whitespace().nth(4) else {
        return false;
    };

    addr.parse::<IpAddr>()
        .map(is_unusable_remote_candidate_ip)
        .unwrap_or(false)
}

fn is_unusable_remote_candidate_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_benchmarking_ipv4(ip),
        IpAddr::V6(_) => false,
    }
}

fn is_benchmarking_ipv4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)
}

fn parse_ice_candidate(content: String) -> Result<Vec<RTCIceCandidateInit>> {
    let content = format!("v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n{content}");
    let mut reader = Cursor::new(content);
    let session_desc = rtc::sdp::SessionDescription::unmarshal(&mut reader)?;

    let mut ice_candidates = Vec::new();

    for media_descriptions in session_desc.media_descriptions {
        let attributes = media_descriptions.attributes;

        let mid = attributes
            .iter()
            .filter(|attr| attr.key == "mid")
            .map(|attr| attr.value.clone())
            .next_back();

        let mid = mid
            .ok_or_else(|| anyhow::anyhow!("no mid"))?
            .ok_or_else(|| anyhow::anyhow!("no mid"))?;

        let mline_index = mid.parse::<u16>()?;

        for attr in attributes {
            if attr.is_ice_candidate()
                && let Some(value) = attr.value
            {
                if is_unusable_remote_ice_candidate_line(&format!("candidate:{value}")) {
                    tracing::warn!("Skipping unusable remote ICE candidate: {value}");
                    continue;
                }
                ice_candidates.push(
                    RTCIceCandidateInit::default()
                        .with_candidate(value)
                        .with_sdp_mid(mid.clone())
                        .with_sdp_mline_index(mline_index),
                );
            }
        }
    }

    Ok(ice_candidates)
}

// Source feature extensions
impl PeerForward {
    #[cfg(feature = "source")]
    pub async fn add_virtual_track(
        &self,
        kind: RtpCodecKind,
        codec_params: rtc::rtp_transceiver::rtp_sender::RTCRtpCodecParameters,
    ) -> Result<()> {
        use crate::forward::track::{PublishTrackRemote, VirtualPublishTrack};

        let track = Arc::new(VirtualPublishTrack::new(
            self.stream.clone(),
            kind,
            codec_params,
        ));

        let mut publish_tracks = self.internal.publish_tracks.write().await;
        publish_tracks.push(PublishTrackRemote::Virtual(track));

        let _ = self.internal.publish_tracks_change.send(());

        debug!("[{}] Added virtual {:?} track", self.stream, kind);

        Ok(())
    }

    /// Remove all virtual (source-provided) publish tracks. Called when a
    /// configured source stops so the stream returns to standby instead of
    /// showing a stale virtual publisher.
    #[cfg(feature = "source")]
    pub async fn remove_virtual_tracks(&self) {
        use crate::forward::track::PublishTrackRemote;

        let removed_count = {
            let mut publish_tracks = self.internal.publish_tracks.write().await;
            let (virtual_tracks, real_tracks): (Vec<_>, Vec<_>) = publish_tracks
                .drain(..)
                .partition(|t| matches!(t, PublishTrackRemote::Virtual(_)));
            // Fold the tail the stats tick has not seen yet into the
            // stream/server totals, still under the write lock so `info()`
            // never observes a gap between the tracks and their counters.
            self.internal.fold_publish_tracks_final(&virtual_tracks);
            *publish_tracks = real_tracks;
            self.internal
                .set_publish_bitrate_from_tracks(&publish_tracks);
            virtual_tracks.len()
        };

        if removed_count > 0 {
            let _ = self.internal.publish_tracks_change.send(());
            debug!("[{}] Removed {} virtual tracks", self.stream, removed_count);
        }
    }
    #[cfg(any(
        feature = "source-rtsp",
        feature = "source-sdp",
        feature = "source-whep",
        feature = "rtsp"
    ))]
    pub async fn inject_video_rtp(&self, mut data: &[u8]) -> Result<()> {
        let packet = match Packet::unmarshal(&mut data) {
            Ok(p) => p,
            Err(e) => {
                error!(
                    "[{}] Failed to unmarshal video RTP packet: {}",
                    self.stream, e
                );
                return Err(anyhow::anyhow!("Unmarshal error: {}", e).into());
            }
        };

        trace!(
            "[{}] Injecting video RTP: SSRC={}, seq={}, ts={}, size={}",
            self.stream,
            packet.header.ssrc,
            packet.header.sequence_number,
            packet.header.timestamp,
            packet.payload.len()
        );

        let tracks = self.internal.publish_tracks.read().await;

        let video_track = tracks.iter().find(|t| t.kind() == RtpCodecKind::Video);

        match video_track {
            Some(track) => match track.inject_rtp(Arc::new(packet)) {
                Ok(_) => {
                    trace!("[{}] Video RTP injected successfully", self.stream);
                    Ok(())
                }
                Err(e) => {
                    error!("[{}] Failed to inject video RTP: {}", self.stream, e);
                    Err(anyhow::anyhow!("Inject failed: {}", e).into())
                }
            },
            None => {
                warn!("[{}] No video track found for injection", self.stream);
                Err(anyhow::anyhow!("No video track").into())
            }
        }
    }

    #[cfg(any(
        feature = "source-rtsp",
        feature = "source-sdp",
        feature = "source-whep",
        feature = "native-source",
        feature = "source-wayland"
    ))]
    pub async fn inject_video_rtp_packet(&self, packet: Arc<Packet>) -> Result<()> {
        let tracks = self.internal.publish_tracks.read().await;
        let video_track = tracks.iter().find(|t| t.kind() == RtpCodecKind::Video);
        match video_track {
            Some(track) => match track.inject_rtp(packet) {
                Ok(_) => Ok(()),
                Err(e) => {
                    error!("[{}] Failed to inject video RTP packet: {}", self.stream, e);
                    Err(anyhow::anyhow!("Inject failed: {}", e).into())
                }
            },
            None => {
                warn!("[{}] No video track found for injection", self.stream);

                Err(anyhow::anyhow!("No video track").into())
            }
        }
    }

    /// Pre-packetized audio counterpart of [`Self::inject_video_rtp_packet`]
    /// (a native source's or the wayland source's Opus pipeline hands over
    /// ready-made packets).
    #[cfg(any(
        feature = "encoder-opus",
        all(feature = "source-wayland", target_os = "linux")
    ))]
    pub async fn inject_audio_rtp_packet(&self, packet: Arc<Packet>) -> Result<()> {
        let tracks = self.internal.publish_tracks.read().await;
        let audio_track = tracks.iter().find(|t| t.kind() == RtpCodecKind::Audio);
        match audio_track {
            Some(track) => match track.inject_rtp(packet) {
                Ok(_) => Ok(()),
                Err(e) => {
                    error!("[{}] Failed to inject audio RTP packet: {}", self.stream, e);
                    Err(anyhow::anyhow!("Inject failed: {}", e).into())
                }
            },
            None => {
                warn!("[{}] No audio track found for injection", self.stream);
                Err(anyhow::anyhow!("No audio track").into())
            }
        }
    }

    #[cfg(any(
        feature = "source-rtsp",
        feature = "source-sdp",
        feature = "source-whep",
        feature = "rtsp"
    ))]
    pub async fn inject_audio_rtp(&self, mut data: &[u8]) -> Result<()> {
        let packet = match Packet::unmarshal(&mut data) {
            Ok(p) => p,
            Err(e) => {
                error!(
                    "[{}] Failed to unmarshal audio RTP packet: {}",
                    self.stream, e
                );
                return Err(anyhow::anyhow!("Unmarshal error: {}", e).into());
            }
        };

        trace!(
            "[{}] Injecting audio RTP: SSRC={}, seq={}, ts={}, size={}",
            self.stream,
            packet.header.ssrc,
            packet.header.sequence_number,
            packet.header.timestamp,
            packet.payload.len()
        );

        let tracks = self.internal.publish_tracks.read().await;

        let audio_track = tracks.iter().find(|t| t.kind() == RtpCodecKind::Audio);

        match audio_track {
            Some(track) => match track.inject_rtp(Arc::new(packet)) {
                Ok(_) => {
                    trace!("[{}] Audio RTP injected successfully", self.stream);
                    Ok(())
                }
                Err(e) => {
                    error!("[{}] Failed to inject audio RTP: {}", self.stream, e);
                    Err(anyhow::anyhow!("Inject failed: {}", e).into())
                }
            },
            None => {
                warn!("[{}] No audio track found for injection", self.stream);
                Err(anyhow::anyhow!("No audio track").into())
            }
        }
    }
}

#[cfg(test)]
mod test {
    use crate::forward::PeerForward;
    use crate::forward::parse_ice_candidate;
    use crate::forward::{sdp_has_ice_candidate, strip_unusable_remote_ice_candidates};
    use rtc::ice::mdns::MulticastDnsMode;
    use rtc::media_stream::MediaStreamTrack;
    use rtc::peer_connection::configuration::interceptor_registry::{
        configure_nack, configure_rtcp_reports, configure_simulcast_extension_headers,
        configure_twcc_sender_only,
    };
    use rtc::peer_connection::configuration::media_engine::MIME_TYPE_VP8;
    use rtc::rtp_transceiver::rtp_sender::{
        RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
    };
    use rtc::sdp::extmap::TRANSPORT_CC_URI;
    use rtc::stun::message::{BINDING_SUCCESS, Message as StunMessage, Setter as StunSetter};
    use rtc::stun::xoraddr::XorMappedAddress;
    use std::sync::Arc;
    use webrtc::data_channel::DataChannel;
    use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
    use webrtc::peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
        RTCConfigurationBuilder, RTCIceServer, Registry, SettingEngineBuilder,
    };

    #[derive(Clone)]
    struct TestPeerHandler;

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for TestPeerHandler {}

    /// Mirrors the production handlers: notifies when ICE gathering completes.
    #[derive(Clone)]
    struct GatherCompleteHandler(Arc<tokio::sync::Notify>);

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for GatherCompleteHandler {
        async fn on_ice_gathering_state_change(
            &self,
            state: webrtc::peer_connection::RTCIceGatheringState,
        ) {
            if state == webrtc::peer_connection::RTCIceGatheringState::Complete {
                self.0.notify_one();
            }
        }
    }

    /// Captures inbound (server-created) data channels.
    #[derive(Clone)]
    struct ChannelCapturingHandler {
        tx: tokio::sync::mpsc::UnboundedSender<Arc<dyn DataChannel>>,
    }

    #[async_trait::async_trait]
    impl PeerConnectionEventHandler for ChannelCapturingHandler {
        async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
            let _ = self.tx.send(dc);
        }
    }

    #[test]
    fn test_parse_ice_candidate() -> crate::result::Result<()> {
        let body = "a=ice-ufrag:EsAw
a=ice-pwd:P2uYro0UCOQ4zxjKXaWCBui1
m=audio 9 RTP/AVP 0
a=mid:0
a=candidate:1387637174 1 udp 2122260223 192.0.2.1 61764 typ host generation 0 ufrag EsAw network-id 1
a=candidate:3471623853 1 udp 2122194687 198.51.100.1 61765 typ host generation 0 ufrag EsAw network-id 2
a=candidate:473322822 1 tcp 1518280447 192.0.2.1 9 typ host tcptype active generation 0 ufrag EsAw network-id 1
a=candidate:2154773085 1 tcp 1518214911 198.51.100.2 9 typ host tcptype active generation 0 ufrag EsAw network-id 2
a=end-of-candidates";

        parse_ice_candidate(body.to_owned())?;
        Ok(())
    }

    #[test]
    fn parse_ice_candidate_skips_benchmarking_fake_ip_candidates() -> crate::result::Result<()> {
        let body = "a=ice-ufrag:EsAw
a=ice-pwd:P2uYro0UCOQ4zxjKXaWCBui1
m=audio 9 RTP/AVP 0
a=mid:0
a=candidate:1 1 udp 2122260223 198.18.0.1 55964 typ host generation 0 ufrag EsAw network-id 1
a=candidate:2 1 udp 2122260223 192.0.2.1 61764 typ host generation 0 ufrag EsAw network-id 1
a=end-of-candidates";

        let candidates = parse_ice_candidate(body.to_owned())?;

        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].candidate.contains("192.0.2.1"));
        Ok(())
    }

    #[test]
    fn sdp_sanitizer_removes_benchmarking_fake_ip_candidates() {
        let sdp = "v=0
o=- 0 0 IN IP4 127.0.0.1
s=-
t=0 0
m=video 9 UDP/TLS/RTP/SAVPF 96
a=mid:0
a=candidate:1 1 udp 2122260223 198.18.0.1 55964 typ host generation 0 ufrag abc network-id 1
a=candidate:2 1 udp 2122260223 192.0.2.1 61764 typ host generation 0 ufrag abc network-id 1
a=end-of-candidates";

        let sanitized = strip_unusable_remote_ice_candidates(sdp);

        assert!(!sanitized.contains("198.18.0.1"));
        assert!(sanitized.contains("192.0.2.1"));
        assert!(sanitized.contains("a=end-of-candidates"));
    }

    #[test]
    fn sdp_candidate_detector_requires_real_candidate_lines() {
        assert!(sdp_has_ice_candidate(
            "v=0\na=candidate:1 1 udp 2122260223 127.0.0.1 5000 typ host\n"
        ));
        assert!(!sdp_has_ice_candidate("v=0\na=end-of-candidates\n"));
    }

    /// A declared cable with `create = true` makes the server create the
    /// channel on the session's peer with the configured parameters: the
    /// client receives it via `ondatachannel` and reads the parameters off
    /// it. The client's own (carrier) channel negotiates the m=application
    /// section, and its OPEN is what triggers the server-side creation.
    #[tokio::test]
    async fn server_created_cable_uses_configured_params() -> crate::result::Result<()> {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("rtc=debug,webrtc=debug,liveion=debug")
            .with_test_writer()
            .try_init();
        let (dc_tx, mut dc_rx) = tokio::sync::mpsc::unbounded_channel();
        let offer_peer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(MediaEngine::default())
                .with_handler(Arc::new(ChannelCapturingHandler { tx: dc_tx }))
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .build()
                .await?,
        );
        // The carrier channel: puts m=application into the offer, and its
        // OPEN triggers the server-side cable creation. Keep it bound: a
        // dropped channel's closed event slot gets re-announced to the
        // handler on open (rtc facade quirk), polluting the capture below.
        let _carrier = offer_peer.create_data_channel("carrier", None).await?;
        let offer = offer_peer.create_offer(None).await?;
        offer_peer.set_local_description(offer.clone()).await?;

        let cable = crate::config::CableConfig {
            ordered: Some(false),
            max_retransmits: Some(0),
            ..crate::config::CableConfig::new("control")
        };
        let forward = PeerForward::new(
            "server-cable-test",
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            ),
            std::sync::Arc::new(crate::stream::cable::CableHub::from_configs(&[cable])),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );
        let (answer, session) = forward.set_publish(offer).await?;
        offer_peer.set_remote_description(answer).await?;

        // Skip anything that is not the server-created cable (e.g. a
        // re-announced local channel).
        let dc = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let dc = dc_rx.recv().await.expect("channel capture closed");
                if dc.label().await.unwrap_or_default() == "control" {
                    break dc;
                }
            }
        })
        .await
        .expect("timed out waiting for the server-created cable channel");
        assert!(
            !dc.ordered().await.unwrap(),
            "configured ordered=false lost"
        );
        assert_eq!(
            dc.max_retransmits().await.unwrap(),
            Some(0),
            "configured max_retransmits=0 lost"
        );

        forward.remove_peer(session).await?;
        offer_peer.close().await?;
        Ok(())
    }

    /// The client's self-created channel whose label matches a server-created
    /// cable is closed (the server-created channel wins; the client falls
    /// back to it), while undeclared labels keep flowing on the default pair.
    #[tokio::test]
    async fn client_channel_matching_a_server_cable_is_closed() -> crate::result::Result<()> {
        let (_dc_tx, mut dc_rx) = tokio::sync::mpsc::unbounded_channel::<Arc<dyn DataChannel>>();
        let offer_peer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(MediaEngine::default())
                .with_handler(Arc::new(ChannelCapturingHandler { tx: _dc_tx }))
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .build()
                .await?,
        );
        // Same label as the declared server-created cable.
        let client_dc = offer_peer.create_data_channel("control", None).await?;
        let offer = offer_peer.create_offer(None).await?;
        offer_peer.set_local_description(offer.clone()).await?;

        let forward = PeerForward::new(
            "cable-dedupe-test",
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            ),
            std::sync::Arc::new(crate::stream::cable::CableHub::from_configs(&[
                crate::config::CableConfig::new("control"),
            ])),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );
        let (answer, session) = forward.set_publish(offer).await?;
        offer_peer.set_remote_description(answer).await?;
        let server_dc = tokio::time::timeout(std::time::Duration::from_secs(10), dc_rx.recv())
            .await
            .expect("timed out waiting for the server-created cable channel")
            .expect("channel capture closed");
        assert_eq!(server_dc.label().await.unwrap(), "control");

        // ...and the client's own "control" channel gets closed by the server.
        let closed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                match client_dc.poll().await {
                    Some(webrtc::data_channel::DataChannelEvent::OnClose) | None => break,
                    _ => continue,
                }
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "client's duplicate cable channel was not closed"
        );

        forward.remove_peer(session).await?;
        offer_peer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn whip_publish_answer_advertises_bwe_feedback_contract() -> crate::result::Result<()> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        let registry = Registry::new();
        let registry = configure_nack(registry, &mut media_engine)?;
        let registry = configure_rtcp_reports(registry)?;
        configure_simulcast_extension_headers(&mut media_engine)?;
        let registry = configure_twcc_sender_only(registry, &mut media_engine)?;

        let offer_peer: std::sync::Arc<dyn PeerConnection> = std::sync::Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_interceptor_registry(registry)
                .with_handler(std::sync::Arc::new(TestPeerHandler))
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .build()
                .await?,
        );
        let media_track = MediaStreamTrack::new(
            "bwe-contract-test".to_owned(),
            "video".to_owned(),
            "video".to_owned(),
            RtpCodecKind::Video,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(1))
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type(MIME_TYPE_VP8.to_owned())
                            .with_clock_rate(90000)
                            .with_channels(0)
                            .with_sdp_fmtp_line("".to_owned())
                            .with_rtcp_feedback(vec![]),
                    ),
            ],
        );
        offer_peer
            .add_track(std::sync::Arc::new(TrackLocalStaticRTP::new(media_track)))
            .await?;

        let offer = offer_peer.create_offer(None).await?;
        let forward = PeerForward::new(
            "bwe-contract-test",
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            ),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );
        let (answer, session) = forward.set_publish(offer).await?;

        let has_transport_cc_feedback = answer
            .sdp
            .lines()
            .any(|line| line.starts_with("a=rtcp-fb:") && line.contains(" transport-cc"));
        let has_transport_cc_extmap = answer
            .sdp
            .lines()
            .any(|line| line.starts_with("a=extmap:") && line.contains(TRANSPORT_CC_URI));
        let has_remb_fallback = answer.sdp.contains(" goog-remb");

        assert!(
            answer.sdp.contains(" 127.0.0.1 "),
            "expected loopback ICE candidate in liveion answer SDP:\n{}",
            answer.sdp
        );
        assert!(
            !answer.sdp.contains(" 0.0.0.0 "),
            "unspecified ICE candidate leaked into liveion answer SDP:\n{}",
            answer.sdp
        );
        assert!(
            (has_transport_cc_feedback && has_transport_cc_extmap) || has_remb_fallback,
            "WHIP answer must advertise transport-cc with TWCC extmap, or goog-remb fallback:\n{}",
            answer.sdp
        );

        forward.remove_peer(session).await?;
        offer_peer.close().await?;
        Ok(())
    }

    /// The lifecycle bus must carry PublishStarted and PublishStopped with the session
    /// ID returned by the API, and a session-API delete must surface as
    /// `SessionStopReason::ApiDeleted`.
    #[tokio::test]
    async fn publish_lifecycle_emits_typed_events() -> crate::result::Result<()> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;

        let offer_peer: std::sync::Arc<dyn PeerConnection> = std::sync::Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_handler(std::sync::Arc::new(TestPeerHandler))
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .build()
                .await?,
        );
        let media_track = MediaStreamTrack::new(
            "lifecycle-test".to_owned(),
            "video".to_owned(),
            "video".to_owned(),
            RtpCodecKind::Video,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(1))
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type(MIME_TYPE_VP8.to_owned())
                            .with_clock_rate(90000)
                            .with_channels(0)
                            .with_sdp_fmtp_line("".to_owned())
                            .with_rtcp_feedback(vec![]),
                    ),
            ],
        );
        offer_peer
            .add_track(std::sync::Arc::new(TrackLocalStaticRTP::new(media_track)))
            .await?;

        let offer = offer_peer.create_offer(None).await?;
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(16);
        let forward = PeerForward::new(
            "lifecycle-test",
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            ),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            event_tx,
        );
        let (_answer, session) = forward.set_publish(offer).await?;

        // Connection-state pings may interleave; skip until the typed
        // PublishStarted for this session shows up.
        let up = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                match event_rx.recv().await {
                    Ok(crate::event::Event::PublishStarted { stream, session }) => {
                        break (stream, session);
                    }
                    Ok(_) => continue,
                    Err(err) => panic!("event bus error before PublishStarted: {err}"),
                }
            }
        })
        .await
        .expect("timed out waiting for PublishStarted");
        assert_eq!(up, ("lifecycle-test".to_owned(), session.clone()));

        forward.remove_peer(session.clone()).await?;

        let down = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                match event_rx.recv().await {
                    Ok(crate::event::Event::PublishStopped {
                        stream,
                        session,
                        reason,
                    }) => break (stream, session, reason),
                    Ok(_) => continue,
                    Err(err) => panic!("event bus error before PublishStopped: {err}"),
                }
            }
        })
        .await
        .expect("timed out waiting for PublishStopped");
        assert_eq!(down.0, "lifecycle-test");
        assert_eq!(down.1, session);
        assert_eq!(down.2, crate::event::SessionStopReason::ApiDeleted);

        offer_peer.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn peer_complete_returns_once_ice_gathering_completes() -> crate::result::Result<()> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;

        let offer_peer: std::sync::Arc<dyn PeerConnection> = std::sync::Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_handler(std::sync::Arc::new(TestPeerHandler))
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .build()
                .await?,
        );
        let media_track = MediaStreamTrack::new(
            "answer-candidate-test".to_owned(),
            "video".to_owned(),
            "video".to_owned(),
            RtpCodecKind::Video,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(1))
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type(MIME_TYPE_VP8.to_owned())
                            .with_clock_rate(90000)
                            .with_channels(0)
                            .with_sdp_fmtp_line("".to_owned())
                            .with_rtcp_feedback(vec![]),
                    ),
            ],
        );
        offer_peer
            .add_track(std::sync::Arc::new(TrackLocalStaticRTP::new(media_track)))
            .await?;
        let offer = offer_peer.create_offer(None).await?;
        offer_peer.set_local_description(offer).await?;

        let mut answer_media_engine = MediaEngine::default();
        answer_media_engine.register_default_codecs()?;
        let gather_complete = std::sync::Arc::new(tokio::sync::Notify::new());
        let answer_peer: std::sync::Arc<dyn PeerConnection> = std::sync::Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(answer_media_engine)
                .with_handler(std::sync::Arc::new(GatherCompleteHandler(
                    gather_complete.clone(),
                )))
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .build()
                .await?,
        );

        let started = std::time::Instant::now();
        let answer = super::peer_complete(
            offer_peer.local_description().await.unwrap(),
            answer_peer.clone(),
            gather_complete,
        )
        .await?;

        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "host-only ICE gathering should complete near-instantly, peer_complete took {:?}:\n{}",
            started.elapsed(),
            answer.sdp
        );
        assert!(
            sdp_has_ice_candidate(&answer.sdp),
            "expected answer SDP to contain ICE candidate:\n{}",
            answer.sdp
        );

        answer_peer.close().await?;
        offer_peer.close().await?;
        Ok(())
    }

    #[test]
    fn orphan_teardown_safe_decision_matrix() {
        // All clear — safe to tear down.
        assert!(super::orphan_teardown_safe(false, false, false, false));
        // Each single blocker vetoes the teardown on its own.
        assert!(!super::orphan_teardown_safe(true, false, false, false));
        assert!(!super::orphan_teardown_safe(false, true, false, false));
        assert!(!super::orphan_teardown_safe(false, false, true, false));
        assert!(!super::orphan_teardown_safe(false, false, false, true));
    }

    #[tokio::test]
    async fn confirm_orphan_teardown_empty_forward_is_orphan() {
        let forward = PeerForward::new(
            "orphan-empty",
            super::IceConfig::unmuxed(vec![], vec![], true),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );

        assert!(!forward.publish_setup_in_progress());
        assert!(forward.confirm_orphan_teardown().await);
    }

    /// A source stream's publisher is a virtual track, so `publish` stays
    /// `None` — the orphan check must not mistake it for a dead stream.
    #[cfg(feature = "source")]
    #[tokio::test]
    async fn confirm_orphan_teardown_virtual_publisher_keeps_stream() {
        let forward = PeerForward::new(
            "orphan-virtual",
            super::IceConfig::unmuxed(vec![], vec![], true),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );
        forward
            .add_virtual_track(
                RtpCodecKind::Video,
                rtc::rtp_transceiver::rtp_sender::RTCRtpCodecParameters::default()
                    .with_rtp_codec(
                        RTCRtpCodec::default()
                            .with_mime_type("video/H264".to_string())
                            .with_clock_rate(90000)
                            .with_channels(0)
                            .with_sdp_fmtp_line(String::new())
                            .with_rtcp_feedback(vec![]),
                    )
                    .with_payload_type(102),
            )
            .await
            .unwrap();

        assert!(!forward.confirm_orphan_teardown().await);
    }

    /// Build a loopback offer peer with a single VP8 video track and return
    /// the peer plus its SDP offer (the shared setup of the publish tests).
    async fn new_offer_peer(
        tag: &str,
    ) -> crate::result::Result<(
        std::sync::Arc<dyn PeerConnection>,
        webrtc::peer_connection::RTCSessionDescription,
    )> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        let offer_peer: std::sync::Arc<dyn PeerConnection> = std::sync::Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_handler(std::sync::Arc::new(TestPeerHandler))
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .build()
                .await?,
        );
        let media_track = MediaStreamTrack::new(
            tag.to_owned(),
            "video".to_owned(),
            "video".to_owned(),
            RtpCodecKind::Video,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(1))
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type(MIME_TYPE_VP8.to_owned())
                            .with_clock_rate(90000)
                            .with_channels(0)
                            .with_sdp_fmtp_line("".to_owned())
                            .with_rtcp_feedback(vec![]),
                    ),
            ],
        );
        offer_peer
            .add_track(std::sync::Arc::new(TrackLocalStaticRTP::new(media_track)))
            .await?;
        let offer = offer_peer.create_offer(None).await?;
        Ok((offer_peer, offer))
    }

    /// mediamtx-style override: a second WHIP publish displaces the
    /// incumbent, emitting `PublishStopped` with `SessionStopReason::Replaced`
    /// before the successor's `PublishStarted`.
    #[tokio::test]
    async fn publish_replace_displaces_incumbent() -> crate::result::Result<()> {
        let (event_tx, mut event_rx) = tokio::sync::broadcast::channel(16);
        let forward = PeerForward::new(
            "replace-test",
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            ),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            event_tx,
        );

        let (peer_a, offer_a) = new_offer_peer("replace-a").await?;
        let (_answer_a, session_a) = forward.set_publish(offer_a).await?;

        let (peer_b, offer_b) = new_offer_peer("replace-b").await?;
        let (_answer_b, session_b) = forward.set_publish(offer_b).await?;
        assert_ne!(session_a, session_b);

        // The displacement event precedes the successor's PublishStarted:
        // `replace_publish` runs before the new session registers.
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                match event_rx.recv().await {
                    Ok(crate::event::Event::PublishStopped {
                        stream,
                        session,
                        reason,
                    }) => break (stream, session, reason),
                    Ok(_) => continue,
                    Err(err) => panic!("event bus error before PublishStopped: {err}"),
                }
            }
        })
        .await
        .expect("timed out waiting for PublishStopped");
        assert_eq!(stopped.0, "replace-test");
        assert_eq!(stopped.1, session_a);
        assert_eq!(stopped.2, crate::event::SessionStopReason::Replaced);

        let started = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                match event_rx.recv().await {
                    Ok(crate::event::Event::PublishStarted { stream, session }) => {
                        break (stream, session);
                    }
                    Ok(_) => continue,
                    Err(err) => panic!("event bus error before PublishStarted: {err}"),
                }
            }
        })
        .await
        .expect("timed out waiting for successor PublishStarted");
        assert_eq!(started, ("replace-test".to_owned(), session_b.clone()));

        // The displaced session is gone for good (removing it is a no-op);
        // the successor is the registered publisher.
        assert!(matches!(
            forward.remove_peer(session_a).await?,
            super::RemovePeerOutcome::None
        ));
        assert!(matches!(
            forward.remove_peer(session_b).await?,
            super::RemovePeerOutcome::PublisherRemoved
        ));

        peer_a.close().await?;
        peer_b.close().await?;
        Ok(())
    }

    /// With `strategy.override_publisher = false` a duplicate WHIP publish
    /// keeps the pre-override behavior: conflict, incumbent untouched.
    #[tokio::test]
    async fn publish_replace_rejected_when_stream_opts_out() -> crate::result::Result<()> {
        let strategy = api::strategy::Strategy {
            override_publisher: false,
            ..Default::default()
        };
        let forward = PeerForward::new(
            "no-override-test",
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            ),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            strategy,
            tokio::sync::broadcast::channel(4).0,
        );

        let (peer_a, offer_a) = new_offer_peer("no-override-a").await?;
        let (_answer, session_a) = forward.set_publish(offer_a).await?;

        let (peer_b, offer_b) = new_offer_peer("no-override-b").await?;
        let err = forward.set_publish(offer_b).await;
        let is_conflict = matches!(&err, Err(crate::AppError::StreamAlreadyExists(_)));
        assert!(
            is_conflict,
            "duplicate publish must conflict when override is disabled: {err:?}"
        );

        // The incumbent is still the registered publisher.
        assert!(matches!(
            forward.remove_peer(session_a).await?,
            super::RemovePeerOutcome::PublisherRemoved
        ));

        peer_a.close().await?;
        peer_b.close().await?;
        Ok(())
    }

    /// A cascade-pull incumbent is supervised (it reconnects on its own), so
    /// a WHIP publish never displaces it — that conflict stays a 409.
    #[cfg(feature = "cascade")]
    #[tokio::test]
    async fn cascade_pull_incumbent_is_not_displaced() -> crate::result::Result<()> {
        let forward = PeerForward::new(
            "cascade-incumbent-test",
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            ),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );

        // Register the incumbent by hand as a cascade pull.
        let (peer_a, offer_a) = new_offer_peer("cascade-incumbent").await?;
        let media_info = super::media::MediaInfo::try_from(super::unmarshal_sdp(&offer_a.sdp)?)?;
        let (peer, gather_complete, connection_state_rx) =
            forward.new_publish_peer(media_info).await?;
        let _description = super::peer_complete(offer_a, peer.clone(), gather_complete).await?;
        let session_a = forward
            .internal
            .set_publish(
                peer.clone(),
                Some(super::message::CascadeInfo {
                    source_url: None,
                    target_url: None,
                    token: None,
                    session_url: None,
                }),
                connection_state_rx,
            )
            .await?;

        let (peer_b, offer_b) = new_offer_peer("whip-challenger").await?;
        let err = forward.set_publish(offer_b).await;
        let is_conflict = matches!(&err, Err(crate::AppError::StreamAlreadyExists(_)));
        assert!(
            is_conflict,
            "WHIP publish must not displace a cascade-pull incumbent: {err:?}"
        );

        assert!(matches!(
            forward.remove_peer(session_a).await?,
            super::RemovePeerOutcome::PublisherRemoved
        ));

        peer_a.close().await?;
        peer_b.close().await?;
        Ok(())
    }

    /// Incumbents that are still establishing (New/Connecting) are never
    /// replaced by a re-issued cascade pull — only Disconnected/Failed
    /// cascade-pull incumbents are (the hop-death path is covered end-to-end
    /// by tests/cascade_cluster.rs, where real peers reach Disconnected).
    #[cfg(feature = "cascade")]
    #[tokio::test]
    async fn connecting_incumbents_are_not_replaced() -> crate::result::Result<()> {
        let forward = PeerForward::new(
            "cascade-connecting-incumbent-test",
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            ),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );

        async fn register_incumbent(
            forward: &PeerForward,
            name: &str,
            cascade: bool,
        ) -> crate::result::Result<String> {
            let (peer_a, offer_a) = new_offer_peer(name).await?;
            let media_info =
                super::media::MediaInfo::try_from(super::unmarshal_sdp(&offer_a.sdp)?)?;
            let (peer, gather_complete, connection_state_rx) =
                forward.new_publish_peer(media_info).await?;
            let _description = super::peer_complete(offer_a, peer.clone(), gather_complete).await?;
            let session = forward
                .internal
                .set_publish(
                    peer.clone(),
                    cascade.then_some(super::message::CascadeInfo {
                        source_url: None,
                        target_url: None,
                        token: None,
                        session_url: None,
                    }),
                    connection_state_rx,
                )
                .await;
            peer_a.close().await?;
            session
        }

        // The hand-registered pairs never get past establishing, so the
        // incumbent is in New/Connecting — not a dead hop.
        let _session_a = register_incumbent(&forward, "cascade-pull", true).await?;
        assert!(
            forward
                .internal
                .replace_dead_cascade_pull_incumbent()
                .await?
                .is_none()
        );
        assert!(forward.internal.publish_is_some().await);
        Ok(())
    }

    fn build_stun_binding_response(
        req_bytes: &[u8],
        peer: std::net::SocketAddr,
    ) -> Option<Vec<u8>> {
        let mut req = StunMessage::new();
        req.raw = req_bytes.to_vec();
        req.decode().ok()?;
        let mut resp = StunMessage::new();
        let setters: Vec<Box<dyn StunSetter>> = vec![
            Box::new(req.transaction_id),
            Box::new(BINDING_SUCCESS),
            Box::new(
                XorMappedAddress::default()
                    .with_ip(peer.ip())
                    .with_port(peer.port()),
            ),
        ];
        resp.build(&setters).ok()?;
        Some(resp.raw)
    }

    async fn spawn_mock_stun_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((len, peer)) = socket.recv_from(&mut buf).await {
                if let Some(raw) = build_stun_binding_response(&buf[..len], peer) {
                    let _ = socket.send_to(&raw, peer).await;
                }
            }
        });
        (addr, handle)
    }

    /// Regression for live777#499: a full-ICE answerer with an IPv6 host
    /// address and credentials on a `stun:` entry must still complete
    /// gathering quickly and include both `host` and `srflx` candidates in the
    /// answer SDP.
    #[tokio::test]
    async fn peer_complete_gathers_srflx_with_ipv6_socket_and_credentials()
    -> crate::result::Result<()> {
        let (stun_addr, stun_task) = spawn_mock_stun_server().await;
        let (offer_peer, offer) = new_offer_peer("ice-499-srflx").await?;

        let mut udp_addrs: Vec<std::net::SocketAddr> =
            vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()];
        if std::net::UdpSocket::bind("[::1]:0").is_ok() {
            udp_addrs.push("[::1]:0".parse().unwrap());
        }

        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(vec![
                RTCIceServer::default()
                    .with_urls(vec![format!("stun:{stun_addr}")])
                    .with_username("u".to_owned())
                    .with_credential("p".to_owned()),
            ])
            .build();

        let setting_engine = SettingEngineBuilder::new()
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .with_lite(false)
            .build();

        let mut answer_media_engine = MediaEngine::default();
        answer_media_engine.register_default_codecs()?;
        let gather_complete = std::sync::Arc::new(tokio::sync::Notify::new());
        let answer_peer: std::sync::Arc<dyn PeerConnection> = std::sync::Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(answer_media_engine)
                .with_setting_engine(setting_engine)
                .with_handler(std::sync::Arc::new(GatherCompleteHandler(
                    gather_complete.clone(),
                )))
                .with_configuration(config)
                .with_udp_addrs(udp_addrs)
                .build()
                .await?,
        );

        let started = std::time::Instant::now();
        let answer = super::peer_complete(offer, answer_peer.clone(), gather_complete).await?;

        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "gathering should complete before the 3s fallback deadline, took {:?}:\n{}",
            started.elapsed(),
            answer.sdp
        );
        assert!(
            answer.sdp.contains("typ host") && answer.sdp.contains("typ srflx"),
            "expected answer SDP to include both host and srflx candidates:\n{}",
            answer.sdp
        );

        answer_peer.close().await?;
        offer_peer.close().await?;
        stun_task.abort();
        Ok(())
    }

    /// Regression for live777#499: a silent/black-holed TURN server must not
    /// suppress `srflx` candidates gathered from a reachable STUN server.
    #[tokio::test]
    async fn peer_complete_preserves_srflx_when_another_server_is_silent()
    -> crate::result::Result<()> {
        let (stun_addr, stun_task) = spawn_mock_stun_server().await;
        let silent_socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent_socket.local_addr().unwrap();
        let silent_task = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while silent_socket.recv_from(&mut buf).await.is_ok() {}
        });

        let (offer_peer, offer) = new_offer_peer("ice-499-silent-turn").await?;

        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(vec![
                RTCIceServer::default()
                    .with_urls(vec![format!("stun:{stun_addr}")])
                    .with_username(String::new())
                    .with_credential(String::new()),
                RTCIceServer::default()
                    .with_urls(vec![format!("turn:{silent_addr}?transport=udp")])
                    .with_username("u".to_owned())
                    .with_credential("p".to_owned()),
            ])
            .build();

        let setting_engine = SettingEngineBuilder::new()
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .with_lite(false)
            .build();

        let mut answer_media_engine = MediaEngine::default();
        answer_media_engine.register_default_codecs()?;
        let gather_complete = std::sync::Arc::new(tokio::sync::Notify::new());
        let answer_peer: std::sync::Arc<dyn PeerConnection> = std::sync::Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(answer_media_engine)
                .with_setting_engine(setting_engine)
                .with_handler(std::sync::Arc::new(GatherCompleteHandler(
                    gather_complete.clone(),
                )))
                .with_configuration(config)
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .build()
                .await?,
        );

        let started = std::time::Instant::now();
        let answer = super::peer_complete(offer, answer_peer.clone(), gather_complete).await?;

        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "peer_complete should be bounded by the 3s fallback deadline, took {:?}:\n{}",
            started.elapsed(),
            answer.sdp
        );
        assert!(
            answer.sdp.contains("typ host") && answer.sdp.contains("typ srflx"),
            "expected answer SDP to preserve host and srflx candidates despite silent TURN:\n{}",
            answer.sdp
        );

        answer_peer.close().await?;
        offer_peer.close().await?;
        stun_task.abort();
        silent_task.abort();
        Ok(())
    }

    #[cfg(feature = "cascade")]
    async fn read_http_request(
        stream: &mut tokio::net::TcpStream,
    ) -> (String, Option<String>, String) {
        use tokio::io::AsyncReadExt;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut tmp).await.expect("read request headers");
            assert!(n > 0, "unexpected EOF reading HTTP request");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().unwrap_or_default().to_string();
        let mut auth = None;
        let mut content_len = 0usize;
        for line in lines {
            if let Some((name, val)) = line.split_once(':') {
                let name = name.trim();
                let val = val.trim();
                if name.eq_ignore_ascii_case("authorization") {
                    auth = Some(val.to_string());
                } else if name.eq_ignore_ascii_case("content-length") {
                    content_len = val.parse().unwrap_or(0);
                }
            }
        }
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut tmp).await.expect("read request body");
            assert!(n > 0, "unexpected EOF reading HTTP body");
            buf.extend_from_slice(&tmp[..n]);
        }
        let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned();
        (request_line, auth, body)
    }

    #[cfg(feature = "cascade")]
    #[test]
    fn cascade_bearer_headers_normalizes_raw_prefixed_empty_and_invalid_tokens() {
        assert!(super::cascade_bearer_headers(None).unwrap().is_none());
        assert!(super::cascade_bearer_headers(Some("")).unwrap().is_none());

        for (input, expected) in [
            ("s3cret", "Bearer s3cret"),
            ("bearer", "Bearer bearer"),
            ("Bearer s3cret", "Bearer s3cret"),
            ("bearer   s3cret", "Bearer s3cret"),
            ("BEARER\ts3cret", "Bearer s3cret"),
        ] {
            let headers = super::cascade_bearer_headers(Some(input))
                .unwrap_or_else(|e| panic!("unexpected error for {input:?}: {e}"))
                .unwrap_or_else(|| panic!("expected headers for {input:?}"));
            assert_eq!(
                headers
                    .get(http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok()),
                Some(expected),
                "input={input:?}"
            );
        }

        for empty in ["Bearer ", "bearer \t"] {
            let err = super::cascade_bearer_headers(Some(empty)).unwrap_err();
            assert!(
                err.to_string().contains("empty Bearer token"),
                "unexpected error for {empty:?}: {err}"
            );
        }

        for invalid in ["s3cret\ninjected", "Bearer s3cret\ninjected"] {
            let err = super::cascade_bearer_headers(Some(invalid)).unwrap_err();
            let msg = err.to_string();
            assert!(
                !msg.contains("s3cret"),
                "error leaked secret for {invalid:?}: {msg}"
            );
        }
    }

    #[cfg(feature = "cascade")]
    #[tokio::test]
    async fn subscribe_push_userinfo_token_redacts_api_and_authenticates_delete()
    -> crate::result::Result<()> {
        use tokio::io::AsyncWriteExt;

        let ice_cfg = || {
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            )
        };
        let upstream = PeerForward::new(
            "cascade-push-auth-up",
            ice_cfg(),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );
        let downstream = PeerForward::new(
            "cascade-push-auth-down",
            ice_cfg(),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock WHIP server");
        let addr = listener.local_addr().expect("local addr");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let down_clone = downstream.clone();
        let server = tokio::spawn(async move {
            // Request 1: WHIP POST
            let (mut sock, _) = listener.accept().await.expect("accept POST");
            let (post_line, post_auth, offer_sdp) = read_http_request(&mut sock).await;
            assert!(
                post_line.starts_with("POST /whip/down "),
                "unexpected POST line: {post_line}"
            );
            let offer = webrtc::peer_connection::RTCSessionDescription::offer(offer_sdp)
                .expect("parse offer");
            let (answer, _) = down_clone
                .set_publish(offer)
                .await
                .expect("downstream set_publish");
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/down/1\r\n\
                 Content-Type: application/sdp\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                answer.sdp.len(),
                answer.sdp
            );
            sock.write_all(resp.as_bytes()).await.expect("write 201");
            drop(sock);

            // Request 2: WHIP DELETE
            let (mut sock, _) = listener.accept().await.expect("accept DELETE");
            let (delete_line, delete_auth, _) = read_http_request(&mut sock).await;
            sock.write_all(
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write 204");
            drop(sock);

            let _ = tx.send((post_auth, delete_line, delete_auth));
        });

        let session_id = upstream
            .subscribe_push(format!("whip://s3cret@{addr}/whip/down"), None)
            .await?;

        let info = upstream.info().await;
        let sub_session = info
            .subscribe_session_infos
            .into_iter()
            .find(|s| s.id == session_id)
            .expect("subscribe session present");
        let api_session = api::response::Session::from(sub_session);
        let cascade = api_session.cascade.expect("cascade info present");
        assert_eq!(
            cascade.target_url.as_deref(),
            Some(format!("whip://{addr}/whip/down").as_str())
        );
        assert_eq!(
            cascade.session_url.as_deref(),
            Some(format!("http://{addr}/session/down/1").as_str())
        );

        upstream.remove_peer(session_id).await?;
        let (post_auth, delete_line, delete_auth) =
            tokio::time::timeout(std::time::Duration::from_secs(5), rx)
                .await
                .expect("timed out waiting for DELETE")
                .expect("mock server channel closed");
        let _ = server.await;

        assert_eq!(post_auth.as_deref(), Some("Bearer s3cret"));
        assert!(
            delete_line.starts_with("DELETE /session/down/1 "),
            "unexpected DELETE line: {delete_line}"
        );
        assert_eq!(delete_auth.as_deref(), Some("Bearer s3cret"));

        upstream.close().await?;
        downstream.close().await?;
        Ok(())
    }

    #[cfg(feature = "cascade")]
    #[tokio::test]
    async fn subscribe_push_raw_and_empty_tokens_send_bearer_auth_and_cleanup()
    -> crate::result::Result<()> {
        use tokio::io::AsyncWriteExt;

        let ice_cfg = || {
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            )
        };

        for (case, use_userinfo, token_arg) in [
            ("raw", false, Some("s3cret".to_string())),
            ("empty-with-userinfo", true, Some(String::new())),
        ] {
            let upstream = PeerForward::new(
                format!("cascade-push-{case}-up"),
                ice_cfg(),
                std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
                api::strategy::Strategy::default(),
                tokio::sync::broadcast::channel(4).0,
            );
            let downstream = PeerForward::new(
                format!("cascade-push-{case}-down"),
                ice_cfg(),
                std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
                api::strategy::Strategy::default(),
                tokio::sync::broadcast::channel(4).0,
            );

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock WHIP server");
            let addr = listener.local_addr().expect("local addr");
            let (tx, rx) = tokio::sync::oneshot::channel();
            let down_clone = downstream.clone();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept POST");
                let (post_line, post_auth, offer_sdp) = read_http_request(&mut sock).await;
                assert!(
                    post_line.starts_with("POST /whip/down "),
                    "unexpected POST line: {post_line}"
                );
                let offer = webrtc::peer_connection::RTCSessionDescription::offer(offer_sdp)
                    .expect("parse offer");
                let (answer, _) = down_clone
                    .set_publish(offer)
                    .await
                    .expect("downstream set_publish");
                let resp = format!(
                    "HTTP/1.1 201 Created\r\nLocation: /session/down/1\r\n\
                     Content-Type: application/sdp\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{}",
                    answer.sdp.len(),
                    answer.sdp
                );
                sock.write_all(resp.as_bytes()).await.expect("write 201");
                drop(sock);

                let (mut sock, _) = listener.accept().await.expect("accept DELETE");
                let (delete_line, delete_auth, _) = read_http_request(&mut sock).await;
                sock.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .expect("write 204");
                drop(sock);

                let _ = tx.send((post_auth, delete_line, delete_auth));
            });

            let dst = if use_userinfo {
                format!("whip://s3cret@{addr}/whip/down")
            } else {
                format!("http://{addr}/whip/down")
            };
            let session_id = upstream.subscribe_push(dst, token_arg).await?;
            upstream.remove_peer(session_id).await?;
            let (post_auth, delete_line, delete_auth) =
                tokio::time::timeout(std::time::Duration::from_secs(5), rx)
                    .await
                    .expect("timed out waiting for DELETE")
                    .expect("mock server channel closed");
            let _ = server.await;

            assert_eq!(post_auth.as_deref(), Some("Bearer s3cret"), "case={case}");
            assert!(
                delete_line.starts_with("DELETE /session/down/1 "),
                "case={case}, unexpected DELETE line: {delete_line}"
            );
            assert_eq!(delete_auth.as_deref(), Some("Bearer s3cret"), "case={case}");

            upstream.close().await?;
            downstream.close().await?;
        }
        Ok(())
    }

    #[cfg(feature = "cascade")]
    #[tokio::test]
    async fn publish_pull_raw_token_sends_bearer_auth() -> crate::result::Result<()> {
        use tokio::io::AsyncWriteExt;

        let ice_cfg = || {
            super::IceConfig::unmuxed(
                vec![],
                vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()],
                true,
            )
        };
        let upstream = PeerForward::new(
            "cascade-pull-auth-up",
            ice_cfg(),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );
        let downstream = PeerForward::new(
            "cascade-pull-auth-down",
            ice_cfg(),
            std::sync::Arc::new(crate::stream::cable::CableHub::bare()),
            api::strategy::Strategy::default(),
            tokio::sync::broadcast::channel(4).0,
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock WHEP server");
        let addr = listener.local_addr().expect("local addr");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let up_clone = upstream.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept POST");
            let (post_line, post_auth, offer_sdp) = read_http_request(&mut sock).await;
            assert!(
                post_line.starts_with("POST /whep/up "),
                "unexpected POST line: {post_line}"
            );
            let offer = webrtc::peer_connection::RTCSessionDescription::offer(offer_sdp)
                .expect("parse offer");
            let (answer, _) = up_clone
                .add_subscribe(offer)
                .await
                .expect("upstream add_subscribe");
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/up/1\r\n\
                 Content-Type: application/sdp\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                answer.sdp.len(),
                answer.sdp
            );
            sock.write_all(resp.as_bytes()).await.expect("write 201");
            drop(sock);
            let _ = tx.send(post_auth);
        });

        downstream
            .publish_pull(
                format!("http://{addr}/whep/up"),
                Some("pull-s3cret".to_string()),
            )
            .await?;

        let post_auth = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .expect("timed out waiting for POST")
            .expect("mock server channel closed");
        let _ = server.await;
        assert_eq!(post_auth.as_deref(), Some("Bearer pull-s3cret"));

        downstream.close().await?;
        upstream.close().await?;
        Ok(())
    }
}
