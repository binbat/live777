//! Output targets (declarative cascade-push / RTP sender / RTSP push),
//! static and runtime-managed.
//!
//! A `[[stream.<name>.targets]]` config entry with a `whip://`/`whips://` URL
//! pushes the stream to a downstream WHIP endpoint (typically another
//! live777 node) — the static counterpart of `POST /api/cascade/{stream}`
//! with a `target_url`, just as the WHEP source is the static counterpart
//! of a cascade pull. An `rtp://` URL instead sends the media out as plain
//! RTP over UDP, see [`rtp`]. An `rtsp://` URL pushes the media to an RTSP
//! server as a client (ANNOUNCE/SETUP/RECORD), see [`rtsp`]. The same three
//! schemes can also be added, listed and removed at runtime through
//! `POST`/`GET`/`DELETE /api/targets/...` (live777#473): runtime targets
//! share the supervisor semantics below, are registered in
//! [`TargetManager`] next to the static ones, and — like cascade pushes — do
//! not persist across restarts.
//!
//! The push is media-driven: one supervisor task per target establishes the
//! session when the stream gains a publisher (`PublishStarted`, real WHIP or
//! a source's virtual one) and tears it down when the publisher goes away
//! (`PublishStopped`). Negotiating per media epoch keeps the session's codecs
//! matched to the current publisher — a session negotiated before the codec
//! is known could not carry a later, different codec.
//!
//! A failed push (downstream down, ICE failure, session loss) is retried
//! with exponential backoff, mirroring the reconnect policy of the
//! RTSP/WHEP sources. For an `on_demand` stream the configured target acts
//! as standing demand: the supervisor registers with the manager's
//! on-demand idle accounting for its whole lifetime, so the sources are
//! never idle-stopped underneath it (live777#481), and whenever the stream
//! has neither a publisher nor a push session the supervisor starts its
//! sources, retried with the same backoff — so the relay recovers on its
//! own once an unreachable downstream is back.

mod manager;
#[cfg(feature = "target-rtp")]
pub(crate) mod rtp;
#[cfg(feature = "target-rtsp")]
pub(crate) mod rtsp;
#[cfg(feature = "target-whip")]
pub(crate) mod whip;

pub(crate) use manager::TargetManager;

/// Where a registered target came from: static config entries are owned by
/// the config file (the runtime API cannot remove them); runtime entries
/// were added through the API and vanish on restart, like cascade pushes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetOrigin {
    Config,
    Runtime,
}

impl TargetOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            TargetOrigin::Config => "config",
            TargetOrigin::Runtime => "runtime",
        }
    }
}

/// Why adding a target failed.
#[derive(Debug)]
pub(crate) enum StartTargetError {
    /// The stream does not exist (not provisioned, not live).
    StreamNotFound(String),
    /// A target with the same URL is already registered for the stream.
    Duplicate(String),
    /// URL or option validation failed, or the manager is shutting down.
    Invalid(anyhow::Error),
}

/// Why removing a runtime target failed.
#[derive(Debug)]
pub(crate) enum RemoveTargetError {
    /// No target with the URL is registered for the stream.
    NotFound,
    /// The target is a static config entry, not removable through the API.
    ConfigOwned,
}

/// The target URL as it may appear in API responses: credentials (the
/// WHIP token rides as userinfo) stripped.
pub(crate) fn redact_target_url(raw: &str) -> String {
    let raw = raw.trim();
    match raw.split_once("://") {
        Some((scheme, rest)) => {
            let rest = rest
                .rsplit_once('@')
                .map(|(_, after)| after)
                .unwrap_or(rest);
            format!("{scheme}://{rest}")
        }
        None => raw.to_string(),
    }
}

/// Session id under which a static target registers as a virtual subscriber
/// (mirroring the source's `virtual-source` publisher): derived from the
/// credential-free target URL with the scheme separator collapsed and
/// path-hostile characters flattened, e.g.
/// `virtual-target-rtp-230.1.1.2:1720`.
#[cfg(any(
    test,
    feature = "target-whip",
    feature = "target-rtp",
    feature = "target-rtsp"
))]
pub(crate) fn virtual_target_session_id(display: &str) -> String {
    let display = display.replacen("://", "-", 1);
    let sanitized: String = display
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("virtual-target-{sanitized}")
}

#[cfg(test)]
mod tests {
    use super::virtual_target_session_id;

    #[test]
    fn virtual_target_session_id_is_path_safe_and_readable() {
        assert_eq!(
            virtual_target_session_id("rtp://230.1.1.2:1720"),
            "virtual-target-rtp-230.1.1.2:1720"
        );
        assert_eq!(
            virtual_target_session_id("rtsp://mediamtx.example.com:8554/live/dog"),
            "virtual-target-rtsp-mediamtx.example.com:8554_live_dog"
        );
        assert_eq!(
            virtual_target_session_id("whips://edge.example.com/whip/cam?x=1"),
            "virtual-target-whips-edge.example.com_whip_cam_x_1"
        );
    }

    #[cfg(feature = "target-whip")]
    #[test]
    fn validate_whip_target_url_checks_bearer_token_without_leaking_secret() {
        super::whip::validate_whip_target_url("whip://s3cret@edge-1:7777/whip/cam1").unwrap();
        let err =
            super::whip::validate_whip_target_url("whip://s3cret%0Avalue@edge-1:7777/whip/cam1")
                .unwrap_err()
                .to_string();
        assert!(!err.contains("s3cret"), "error leaked token: {err}");
    }

    #[cfg(feature = "target-rtp")]
    mod runtime_registry {
        use std::sync::Arc;
        use std::time::Duration;

        use tokio_util::sync::CancellationToken;

        use super::super::{
            RemoveTargetError, StartTargetError, TargetOrigin, redact_target_url,
            virtual_target_session_id,
        };
        use crate::config::{Config, StreamConfig, StreamEntry, TargetConfig};
        use crate::event::Event;
        use crate::stream::manager::Manager;

        fn rtp_target(url: &str) -> TargetConfig {
            TargetConfig {
                url: url.to_string(),
                multicast_interface: None,
                ttl: None,
                payload_type: None,
                sdp_file: None,
                cables: vec![],
            }
        }

        #[test]
        fn redact_target_url_strips_userinfo() {
            assert_eq!(
                redact_target_url("whip://secret-token@edge.example.com/whip/cam"),
                "whip://edge.example.com/whip/cam"
            );
            assert_eq!(
                redact_target_url("rtp://230.1.1.1:1720"),
                "rtp://230.1.1.1:1720"
            );
        }

        /// The runtime lifecycle: add, list, duplicate and invalid
        /// rejection, remove, not-found. Unknown streams are rejected.
        #[tokio::test]
        async fn runtime_target_registry_lifecycle() {
            let cancel = CancellationToken::new();
            let manager = Arc::new(Manager::new(Config::default(), cancel.clone()).await);
            manager.stream_create("cam".to_string()).await.unwrap();

            let err = manager
                .target_manager
                .start_runtime(
                    &manager,
                    "ghost".to_string(),
                    rtp_target("rtp://127.0.0.1:5004"),
                )
                .await;
            assert!(matches!(err, Err(StartTargetError::StreamNotFound(_))));

            manager
                .target_manager
                .start_runtime(
                    &manager,
                    "cam".to_string(),
                    rtp_target("rtp://127.0.0.1:5004"),
                )
                .await
                .unwrap();
            let targets = manager.target_manager.list();
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].0, "cam");
            assert_eq!(targets[0].2, TargetOrigin::Runtime);

            // Same URL on the same stream conflicts; on another stream it
            // does not.
            let err = manager
                .target_manager
                .start_runtime(
                    &manager,
                    "cam".to_string(),
                    rtp_target("rtp://127.0.0.1:5004"),
                )
                .await;
            assert!(matches!(err, Err(StartTargetError::Duplicate(_))));

            let err = manager
                .target_manager
                .start_runtime(&manager, "cam".to_string(), rtp_target("rtp://127.0.0.1:0"))
                .await;
            assert!(matches!(err, Err(StartTargetError::Invalid(_))));

            manager
                .target_manager
                .remove_runtime("cam", "rtp://127.0.0.1:5004")
                .unwrap();
            assert!(manager.target_manager.list().is_empty());
            assert!(matches!(
                manager
                    .target_manager
                    .remove_runtime("cam", "rtp://127.0.0.1:5004"),
                Err(RemoveTargetError::NotFound)
            ));

            cancel.cancel();
        }

        /// Static config targets register at startup with origin `config`;
        /// the runtime path cannot remove them, and a runtime target with
        /// the same URL conflicts.
        #[tokio::test]
        async fn config_target_is_registered_and_not_removable() {
            let mut streams = std::collections::HashMap::new();
            streams.insert(
                "cam".to_string(),
                StreamEntry {
                    targets: vec![rtp_target("rtp://127.0.0.1:5004")],
                    ..Default::default()
                },
            );
            let config = Config {
                stream: StreamConfig { streams },
                ..Default::default()
            };
            let cancel = CancellationToken::new();
            let manager = Arc::new(Manager::new(config, cancel.clone()).await);
            manager.provision_streams().await;
            manager.target_manager.init_static(&manager);

            let targets = manager.target_manager.list();
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].2, TargetOrigin::Config);

            assert!(matches!(
                manager
                    .target_manager
                    .remove_runtime("cam", "rtp://127.0.0.1:5004"),
                Err(RemoveTargetError::ConfigOwned)
            ));
            assert_eq!(manager.target_manager.list().len(), 1);

            let err = manager
                .target_manager
                .start_runtime(
                    &manager,
                    "cam".to_string(),
                    rtp_target("rtp://127.0.0.1:5004"),
                )
                .await;
            assert!(matches!(err, Err(StartTargetError::Duplicate(_))));

            cancel.cancel();
        }

        #[tokio::test]
        async fn remove_and_readd_same_target_url_is_not_clobbered_by_exiting_supervisor() {
            let cancel = CancellationToken::new();
            let manager = Arc::new(Manager::new(Config::default(), cancel.clone()).await);
            manager.stream_create("cam".to_string()).await.unwrap();

            let url = "rtp://127.0.0.1:5004";
            manager
                .target_manager
                .start_runtime(&manager, "cam".to_string(), rtp_target(url))
                .await
                .unwrap();
            manager.target_manager.remove_runtime("cam", url).unwrap();
            manager
                .target_manager
                .start_runtime(&manager, "cam".to_string(), rtp_target(url))
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(50)).await;
            let targets = manager.target_manager.list();
            assert_eq!(targets.len(), 1);
            assert_eq!(targets[0].0, "cam");
            assert_eq!(targets[0].1.url, url);

            cancel.cancel();
        }

        #[tokio::test]
        async fn stale_target_cleanup_does_not_detach_readded_stats() {
            let cancel = CancellationToken::new();
            let manager = Manager::new(Config::default(), cancel.clone()).await;
            manager.stream_create("cam".to_string()).await.unwrap();
            let forward = manager.get_forward("cam").await.unwrap();
            let id = virtual_target_session_id("rtp://127.0.0.1:5004");

            let old_stats = manager.add_virtual_subscriber("cam", id.clone()).await;
            forward.add_tap_stats(old_stats.clone());
            old_stats.inc(150);
            let new_stats = manager.add_virtual_subscriber("cam", id.clone()).await;
            forward.add_tap_stats(new_stats.clone());
            new_stats.inc(100);

            manager
                .remove_virtual_subscriber("cam", &id, &old_stats)
                .await;
            new_stats.inc(100);

            let info = manager.info(vec!["cam".to_string()]).await.remove(0);
            assert_eq!(info.subscribe.sessions.len(), 1);
            assert_eq!(info.subscribe.sessions[0].stats.bytes, 200);
            assert_eq!(info.stats.subscribe.bytes, 350);

            manager
                .remove_virtual_subscriber("cam", &id, &new_stats)
                .await;
            cancel.cancel();
        }

        #[tokio::test]
        async fn removing_target_during_track_wait_exits_promptly() {
            use rtc::rtp_transceiver::rtp_sender::{
                RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
            };
            use webrtc::media_stream::MediaStreamTrack;
            use webrtc::media_stream::track_local::TrackLocal;
            use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
            use webrtc::peer_connection::{
                MediaEngine, PeerConnection, PeerConnectionBuilder, RTCConfigurationBuilder,
                RTCIceGatheringState,
            };

            #[derive(Clone)]
            struct GatherHandler(Arc<tokio::sync::Notify>);
            #[async_trait::async_trait]
            impl webrtc::peer_connection::PeerConnectionEventHandler for GatherHandler {
                async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
                    if state == RTCIceGatheringState::Complete {
                        self.0.notify_one();
                    }
                }
            }

            let mut cfg = Config::default();
            cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".parse().unwrap()];
            let cancel = CancellationToken::new();
            let manager = Arc::new(Manager::new(cfg, cancel.clone()).await);
            manager.stream_create("cam".to_string()).await.unwrap();

            let gather = Arc::new(tokio::sync::Notify::new());
            let mut media_engine = MediaEngine::default();
            media_engine.register_default_codecs().unwrap();
            let pub_peer: Arc<dyn PeerConnection> = Arc::new(
                PeerConnectionBuilder::new()
                    .with_media_engine(media_engine)
                    .with_handler(Arc::new(GatherHandler(gather.clone())))
                    .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                    .with_configuration(RTCConfigurationBuilder::new().build())
                    .build()
                    .await
                    .unwrap(),
            );
            let pub_track: Arc<dyn TrackLocal> =
                Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
                    "cam".to_owned(),
                    "video".to_owned(),
                    "cam".to_owned(),
                    RtpCodecKind::Video,
                    vec![
                        RTCRtpEncodingParameters::default()
                            .with_rtp_coding_parameters(
                                RTCRtpCodingParameters::default().with_ssrc(0x4264_0001),
                            )
                            .with_codec(
                                RTCRtpCodec::default()
                                    .with_mime_type(
                                        rtc::peer_connection::configuration::media_engine::MIME_TYPE_H264
                                            .to_owned(),
                                    )
                                    .with_clock_rate(90000)
                                    .with_channels(0)
                                    .with_sdp_fmtp_line(
                                        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                                            .to_owned(),
                                    )
                                    .with_rtcp_feedback(vec![]),
                            ),
                    ],
                )));
            pub_peer.add_track(pub_track).await.unwrap();
            let offer = pub_peer.create_offer(None).await.unwrap();
            pub_peer.set_local_description(offer).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), gather.notified())
                .await
                .expect("publisher ICE gather");
            let offer_sdp = pub_peer.local_description().await.unwrap();
            // Do not send RTP packets so the RTP target parks in
            // wait_for_publish_tracks waiting for on_track.
            let (answer, _pub_session) = manager
                .publish_with_owner("cam".to_string(), offer_sdp, None)
                .await
                .unwrap();
            pub_peer.set_remote_description(answer).await.unwrap();

            let url = "rtp://127.0.0.1:5004";
            let virtual_id = virtual_target_session_id(url);
            manager
                .target_manager
                .start_runtime(&manager, "cam".to_string(), rtp_target(url))
                .await
                .unwrap();

            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let infos = manager.info(vec!["cam".to_string()]).await;
                    if infos
                        .first()
                        .is_some_and(|s| s.subscribe.sessions.iter().any(|x| x.id == virtual_id))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("target virtual subscriber not registered");

            tokio::time::sleep(Duration::from_millis(30)).await;
            let mut events = manager.subscribe_event();
            manager.target_manager.remove_runtime("cam", url).unwrap();

            tokio::time::timeout(Duration::from_millis(500), async {
                loop {
                    match events.recv().await {
                        Ok(Event::SubscribeStopped {
                            stream, session, ..
                        }) if stream == "cam" && session == virtual_id => break,
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            panic!("event bus closed")
                        }
                    }
                }
            })
            .await
            .expect("target supervisor did not cancel out of wait_for_publish_tracks promptly");

            let _ = pub_peer.close().await;
            cancel.cancel();
        }

        #[tokio::test]
        async fn deleting_dynamic_stream_stops_runtime_target_while_provisioned_reset_keeps_it() {
            let mut streams = std::collections::HashMap::new();
            streams.insert("prov".to_string(), StreamEntry::default());
            let config = Config {
                stream: StreamConfig { streams },
                ..Default::default()
            };
            let cancel = CancellationToken::new();
            let manager = Arc::new(Manager::new(config, cancel.clone()).await);
            manager.provision_streams().await;
            manager.stream_create("dyn".to_string()).await.unwrap();

            let dyn_url = "rtp://127.0.0.1:5004";
            let prov_url = "rtp://127.0.0.1:5006";
            let dyn_virtual_id = virtual_target_session_id(dyn_url);

            manager
                .target_manager
                .start_runtime(&manager, "dyn".to_string(), rtp_target(dyn_url))
                .await
                .unwrap();
            manager
                .target_manager
                .start_runtime(&manager, "prov".to_string(), rtp_target(prov_url))
                .await
                .unwrap();

            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let infos = manager.info(vec!["dyn".to_string()]).await;
                    if infos.first().is_some_and(|s| {
                        s.subscribe.sessions.iter().any(|x| x.id == dyn_virtual_id)
                    }) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("dynamic target virtual subscriber not registered");

            let mut events = manager.subscribe_event();
            manager.stream_delete("dyn".to_string()).await.unwrap();
            assert!(
                manager
                    .target_manager
                    .list()
                    .iter()
                    .all(|(s, _, _)| s != "dyn"),
                "dynamic stream target must be unregistered immediately on delete"
            );

            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match events.recv().await {
                        Ok(Event::SubscribeStopped {
                            stream, session, ..
                        }) if stream == "dyn" && session == dyn_virtual_id => break,
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            panic!("event bus closed")
                        }
                    }
                }
            })
            .await
            .expect("dynamic target supervisor did not detach virtual subscriber");

            manager.teardown_stream("prov").await.unwrap();
            let remaining = manager.target_manager.list();
            assert_eq!(remaining.len(), 1);
            assert_eq!(remaining[0].0, "prov");
            assert_eq!(remaining[0].1.url, prov_url);

            cancel.cancel();
        }

        #[tokio::test]
        async fn shutdown_stops_targets_and_rejects_new_registrations() {
            let cancel = CancellationToken::new();
            let manager = Arc::new(Manager::new(Config::default(), cancel.clone()).await);
            manager.stream_create("cam".to_string()).await.unwrap();

            manager
                .target_manager
                .start_runtime(
                    &manager,
                    "cam".to_string(),
                    rtp_target("rtp://127.0.0.1:5004"),
                )
                .await
                .unwrap();

            manager.target_manager.shutdown().await;
            assert!(!cancel.is_cancelled());
            assert!(manager.target_manager.list().is_empty());

            let err = manager
                .target_manager
                .start_runtime(
                    &manager,
                    "cam".to_string(),
                    rtp_target("rtp://127.0.0.1:5006"),
                )
                .await;
            assert!(matches!(err, Err(StartTargetError::Invalid(_))));

            cancel.cancel();
        }
    }
}
