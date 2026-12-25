use crate::config::Config;
#[cfg(any(
    test,
    feature = "source",
    feature = "target-whip",
    feature = "target-rtp",
    feature = "target-rtsp",
    feature = "rtsp"
))]
use crate::event::SessionStopReason;
use crate::event::{Event, StreamDeleteReason};

use crate::result::Result;

use auth::AuthPrincipal;
use chrono::{DateTime, Utc};
use std::time::Duration;

use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use std::vec;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::RwLock;
use tracing::{debug, info, trace};
use webrtc::peer_connection::RTCSessionDescription;
use webrtc::peer_connection::crypto::RTCCryptoProvider;
use webrtc::peer_connection::transport::tcp_mux::{TcpMux, TcpMuxDefault};
use webrtc::peer_connection::transport::udp_mux::{UdpMux, UdpMuxDefault};

#[cfg(feature = "source")]
use crate::forward::VIRTUAL_SOURCE_SESSION;
use crate::forward::message::Layer;
use crate::forward::{IceConfig, PeerForward, RemovePeerOutcome};
use crate::stream::cable::CableHub;
use crate::stream::config::ManagerConfig;
use crate::{AppError, metrics, new_broadcast_channel};

/// Grace period before an orphaned stream (no publisher, no subscribers) is
/// reclaimed by `subscribe_check_tick`. Leaves room for an in-flight
/// `add_subscribe` handshake to attach and never touches freshly created
/// forwards (`subscribe_leave_at` starts at the creation time).
const ORPHAN_GRACE: Duration = Duration::from_secs(5);

/// How often the stats tick refreshes bitrates and folds byte deltas into
/// the stream/server totals. Also the effective refresh rate of the media
/// statistics in the API and dashboard.
const STATS_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);

/// Orphan teardown only applies to auto-created streams: when neither
/// auto-create is enabled, an empty stream was provisioned explicitly (e.g.
/// via the admin API) and reaping it would break a later publish.
fn orphan_reap_allowed(strategy: &api::strategy::Strategy) -> bool {
    strategy.auto_create_whip || strategy.auto_create_whep
}

/// Single funnel for stream-teardown bookkeeping: the metrics decrement and
/// the `StreamDeleted` lifecycle event always fire as a pair.
fn emit_stream_deleted(
    event_sender: &broadcast::Sender<Event>,
    stream: &str,
    reason: StreamDeleteReason,
) {
    metrics::STREAM.dec();
    // Drop the stream's per-stream series outright. The prometheus client
    // never removes vec children on its own, so without this the series
    // would stay in /metrics forever (registry growth on churn) and
    // Prometheus would never mark them stale. Counter children restart at 0
    // if the stream name is recreated; the very last un-scraped tail of a
    // deleted stream is only lost from the per-stream series — the
    // server-wide counter keeps it.
    _ = metrics::STREAM_SESSIONS.remove_label_values(&[stream, "publish"]);
    _ = metrics::STREAM_SESSIONS.remove_label_values(&[stream, "subscribe"]);
    _ = metrics::STREAM_RTP_BYTES_TOTAL.remove_label_values(&[stream, "in"]);
    _ = metrics::STREAM_RTP_BYTES_TOTAL.remove_label_values(&[stream, "out"]);
    _ = metrics::STREAM_DATACHANNEL_BYTES_TOTAL.remove_label_values(&[stream, "in"]);
    _ = metrics::STREAM_DATACHANNEL_BYTES_TOTAL.remove_label_values(&[stream, "out"]);
    let _ = event_sender.send(Event::StreamDeleted {
        stream: stream.to_string(),
        reason,
    });
}

/// Mirror of [`emit_stream_deleted`]: the metrics increment and the `StreamCreated`
/// lifecycle event always fire as a pair.
fn emit_stream_created(event_sender: &broadcast::Sender<Event>, stream: &str) {
    metrics::STREAM.inc();
    let _ = event_sender.send(Event::StreamCreated {
        stream: stream.to_string(),
    });
}

#[cfg(feature = "source")]
use crate::stream::source::*;

/// One registered virtual subscriber; see the `virtual_subscribers` field on
/// [`Manager`].
#[derive(Clone)]
struct VirtualSubscriber {
    /// Session id shown in the API, following the reserved `virtual-…`
    /// naming (mirroring `virtual-source` on the publish side), e.g.
    /// `virtual-target-rtp-230.1.1.2:1720`.
    id: String,
    create_at: i64,
    /// The consumer's outbound media counters (live777#474): the same Arc is
    /// registered on the forward's tap list (sampled into the stream's
    /// outbound totals and the Prometheus `direction="out"` counters) and
    /// shown as the session's `stats`. Consumers without their own counters
    /// (WHIP push targets count through their real cascade session) leave it
    /// at zero.
    stats: Arc<crate::forward::stats::MediaStats>,
}

#[derive(Clone)]
pub struct Manager {
    #[cfg(feature = "usage")]
    pub(crate) usage: Option<Arc<crate::usage::Tracker>>,
    pub(crate) stream_map: Arc<RwLock<HashMap<String, PeerForward>>>,
    config: ManagerConfig,
    /// Single shared UDP socket every server-side session multiplexes over
    /// (fixed `udp://` port in `[webrtc] ice_addrs`), created once at startup.
    /// `None` = per-connection binds of `ice_udp_addrs` (or UDP disabled).
    udp_mux: Option<Arc<dyn UdpMux>>,
    /// Single shared ICE-TCP listener every server-side session accepts on
    /// (fixed `tcp://` port in `[webrtc] ice_addrs`), created once at startup.
    /// `None` = per-connection binds of `ice_tcp_addrs` (or TCP disabled).
    tcp_mux: Option<Arc<dyn TcpMux>>,
    /// Shared crypto provider used by `udp_mux` and passed into sessions.
    crypto_provider: Option<Arc<dyn RTCCryptoProvider>>,
    event_sender: broadcast::Sender<Event>,
    cancel: CancellationToken,
    /// Streams declared in the config file (`[stream.<name>]`). Provisioned
    /// streams are pre-registered at startup, always listed (even when idle)
    /// and exempt from every automatic teardown path.
    provisioned: Arc<HashSet<String>>,
    /// Pending "stop on-demand sources" timers, keyed by stream. A new
    /// subscriber cancels the pending stop for its stream.
    #[cfg(feature = "source")]
    on_demand_stop_timers: Arc<tokio::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>>,
    /// Per-stream locks serializing on-demand source starts and stops, so a
    /// slow camera start on one stream never blocks another stream's
    /// subscribers.
    #[cfg(feature = "source")]
    on_demand_locks: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Virtual subscribers per stream: internal media consumers that tap the
    /// forward's track broadcast directly instead of holding a subscribe
    /// session — static targets (`[[stream.<name>.targets]]`) and RTSP pull
    /// clients. This is the subscribe-side counterpart of the source's
    /// virtual publisher: registration makes the on-demand idle check count
    /// them as demand (live777#481), `Manager::info` synthesizes them into
    /// the stream's `subscribe.sessions` (reserved `virtual-…` ids,
    /// mirroring `virtual-source`), and attach/detach emits
    /// `SubscribeStarted`/`SubscribeStopped` like the virtual publisher's
    /// `PublishStarted`/`PublishStopped`. The recorder deliberately does not
    /// register: it must not keep an on-demand source alive by itself.
    virtual_subscribers: Arc<RwLock<HashMap<String, Vec<VirtualSubscriber>>>>,
    /// Per-stream cable hubs (datachannel buses + UDP bridges). Hubs are
    /// stream-level, not forward-level: a provisioned-stream reset recreates
    /// the forward but keeps the hub, so cable UDP bridges never churn their
    /// listen ports on reset. std Mutex: every op is O(1) and never held
    /// across an await.
    cable_hubs: Arc<std::sync::Mutex<HashMap<String, Arc<CableHub>>>>,
    #[cfg(feature = "target")]
    pub(crate) target_manager: crate::stream::target::TargetManager,
    #[cfg(feature = "source")]
    pub source_manager: SourceManager,
    #[cfg(feature = "cascade")]
    pub(crate) cascade_manager: crate::stream::cascade::CascadeManager,
    /// Bumped by the stats tick on every sample, so SSE stream subscribers
    /// refresh their snapshot on a fixed cadence even without lifecycle
    /// events (snapshot equality ignores stats). A `watch` version is
    /// level-triggered: slow consumers coalesce missed ticks instead of
    /// losing them.
    stats_version: watch::Sender<u64>,
}

/// Knobs bounding how long one stream's source startup may block.
#[cfg(feature = "source")]
#[derive(Clone, Copy)]
struct SourceStartBudget {
    /// How long to wait for the source's codec to become known before the
    /// start is considered failed.
    codec_timeout: Duration,
    /// Retry budget for transient capture-open failures. Background startup
    /// retries until shutdown; subscriber-triggered starts use the configured
    /// on-demand budget instead of retrying indefinitely under its lock.
    capture_retry_timeout: Option<Duration>,
    /// Per-attempt codec re-wait inside bridge creation. Startup paths give
    /// the source an extra grace period here; on-demand passes zero because
    /// the subscriber's wait budget was already spent on `codec_timeout`.
    bridge_codec_wait: Duration,
    /// How long to wait for the source's RTCP sender before continuing
    /// without it (non-fatal: keyframe requests just won't work).
    rtcp_wait: Duration,
    /// Bridge creation attempts before giving up.
    max_bridge_retries: u32,
}

/// Budget for startup-triggered source starts (auto-start, provisioned
/// reset): no one is synchronously waiting, so retries are cheap.
#[cfg(feature = "source")]
const STARTUP_SOURCE_BUDGET: SourceStartBudget = SourceStartBudget {
    codec_timeout: Duration::from_secs(10),
    capture_retry_timeout: None,
    bridge_codec_wait: crate::stream::source::manager::DEFAULT_BRIDGE_CODEC_WAIT,
    rtcp_wait: crate::stream::source::manager::DEFAULT_BRIDGE_RTCP_WAIT,
    max_bridge_retries: 3,
};

/// WHEP pulls can legitimately spend the libwish request timeout waiting for
/// a cold upstream on-demand source before the first media packet reveals the
/// codec. Keep the subscriber-side source wait above that 30 s HTTP budget.
#[cfg(feature = "source")]
const WHEP_ON_DEMAND_CODEC_WAIT: Duration = Duration::from_secs(35);

#[cfg(feature = "source")]
impl SourceStartBudget {
    /// Budget for subscriber-triggered (on-demand) starts: a single bridge
    /// attempt with no inner re-wait, so the waiting subscriber gets the
    /// outcome within roughly `on_demand_start_timeout_ms`.
    fn on_demand(entry: &crate::config::StreamEntry) -> Self {
        Self {
            codec_timeout: Duration::from_millis(entry.on_demand_start_timeout_ms),
            capture_retry_timeout: Some(Duration::from_millis(entry.on_demand_start_timeout_ms)),
            bridge_codec_wait: Duration::ZERO,
            rtcp_wait: Duration::from_millis(500),
            max_bridge_retries: 1,
        }
    }

    fn for_source(self, source_cfg: &crate::config::SourceConfig) -> Self {
        let Some(url) = source_cfg.url.as_deref() else {
            return self;
        };
        if is_whep_source_url(url) {
            Self {
                codec_timeout: self.codec_timeout.max(WHEP_ON_DEMAND_CODEC_WAIT),
                ..self
            }
        } else {
            self
        }
    }

    fn for_entry(self, entry: &crate::config::StreamEntry) -> Self {
        entry
            .sources
            .iter()
            .fold(self, |budget, source_cfg| budget.for_source(source_cfg))
    }
}

#[cfg(feature = "source")]
fn is_whep_source_url(url: &str) -> bool {
    let url = url.to_ascii_lowercase();
    url.starts_with("whep://") || url.starts_with("wheps://")
}

pub type Response = (RTCSessionDescription, String);

impl Manager {
    pub async fn new(config: Config, cancel: CancellationToken) -> Self {
        let (stats_version, _) = watch::channel(0u64);
        #[cfg(feature = "usage")]
        let stats_rx = stats_version.subscribe();
        #[cfg(feature = "usage")]
        let usage = crate::usage::Tracker::start(&config.usage, cancel.clone(), Some(stats_rx))
            .await
            .expect("invalid usage configuration");
        let cfg = ManagerConfig::from_config(config.clone());
        let (udp_mux, crypto_provider) = match cfg.ice_udp_mux {
            Some(addr) => {
                let socket = std::net::UdpSocket::bind(addr).unwrap_or_else(|e| {
                    panic!("Failed to bind webrtc.ice_addrs UDP mux {addr}: {e}")
                });
                let runtime = webrtc::runtime::default_runtime()
                    .expect("no async runtime found for the WebRTC UDP mux");
                let crypto = webrtc::peer_connection::crypto::default_provider()
                    .expect("failed to resolve a default crypto provider for the WebRTC UDP mux");
                let mux = UdpMuxDefault::new(runtime, socket, crypto.clone())
                    .unwrap_or_else(|e| panic!("Failed to create WebRTC UDP mux on {addr}: {e}"));
                let bound = mux.local_addr().unwrap_or(addr);
                info!("WebRTC UDP mux: all sessions share {}", bound);
                (Some(mux as Arc<dyn UdpMux>), Some(crypto))
            }
            None => (None, None),
        };
        let tcp_mux: Option<Arc<dyn TcpMux>> = cfg.ice_tcp_mux.map(|addr| {
            let listener = std::net::TcpListener::bind(addr)
                .unwrap_or_else(|e| panic!("Failed to bind webrtc.ice_addrs TCP mux {addr}: {e}"));
            let runtime = webrtc::runtime::default_runtime()
                .expect("no async runtime found for the WebRTC TCP mux");
            let mux = TcpMuxDefault::new(runtime, listener)
                .unwrap_or_else(|e| panic!("Failed to create WebRTC TCP mux on {addr}: {e}"));
            let bound = mux.local_addr().unwrap_or(addr);
            info!("WebRTC TCP mux: all sessions share {}", bound);
            mux as Arc<dyn TcpMux>
        });
        if udp_mux.is_some() || tcp_mux.is_some() {
            let udp_weak = udp_mux.as_ref().map(Arc::downgrade);
            let tcp_weak = tcp_mux.as_ref().map(Arc::downgrade);
            let shutdown_cancel = cancel.clone();
            tokio::spawn(async move {
                shutdown_cancel.cancelled().await;
                if let Some(mux) = udp_weak.and_then(|w| w.upgrade()) {
                    mux.close();
                }
                if let Some(mux) = tcp_weak.and_then(|w| w.upgrade()) {
                    mux.close();
                }
            });
        }
        let stream_map: Arc<RwLock<HashMap<String, PeerForward>>> = Default::default();
        let send = new_broadcast_channel!(64);
        let provisioned: Arc<HashSet<String>> =
            Arc::new(cfg.stream.streams.keys().cloned().collect());
        let cable_hubs: Arc<std::sync::Mutex<HashMap<String, Arc<CableHub>>>> = Default::default();

        tokio::spawn(Self::event_logger(send.subscribe(), cancel.clone()));

        #[cfg(feature = "source")]
        let source_manager = SourceManager::with_tier_hooks(&config);
        #[cfg(feature = "cascade")]
        let cascade_manager = crate::stream::cascade::CascadeManager::new(cancel.clone());
        #[cfg(feature = "target")]
        let target_manager = crate::stream::target::TargetManager::new(cancel.clone());

        tokio::spawn(Self::publish_check_tick(
            stream_map.clone(),
            send.clone(),
            provisioned.clone(),
            cable_hubs.clone(),
            #[cfg(feature = "source")]
            source_manager.clone(),
            #[cfg(feature = "cascade")]
            cascade_manager.clone(),
            #[cfg(feature = "target")]
            target_manager.clone(),
            cancel.clone(),
        ));
        tokio::spawn(Self::subscribe_check_tick(
            stream_map.clone(),
            send.clone(),
            provisioned.clone(),
            cable_hubs.clone(),
            #[cfg(feature = "source")]
            source_manager.clone(),
            #[cfg(feature = "cascade")]
            cascade_manager.clone(),
            #[cfg(feature = "target")]
            target_manager.clone(),
            cancel.clone(),
        ));

        let virtual_subscribers: Arc<RwLock<HashMap<String, Vec<VirtualSubscriber>>>> =
            Default::default();
        tokio::spawn(Self::stats_tick(
            stream_map.clone(),
            virtual_subscribers.clone(),
            stats_version.clone(),
            cancel.clone(),
        ));

        let manager = Manager {
            #[cfg(feature = "usage")]
            usage,
            stream_map,
            config: cfg,
            udp_mux,
            tcp_mux,
            crypto_provider,
            event_sender: send,
            cancel,
            provisioned,
            #[cfg(feature = "source")]
            on_demand_stop_timers: Default::default(),
            #[cfg(feature = "source")]
            on_demand_locks: Default::default(),
            virtual_subscribers,
            cable_hubs,
            #[cfg(feature = "target")]
            target_manager,
            #[cfg(feature = "source")]
            source_manager,
            #[cfg(feature = "cascade")]
            cascade_manager,
            stats_version,
        };

        #[cfg(feature = "source")]
        manager.spawn_on_demand_supervisor();

        manager
    }

    /// Canonical lifecycle event log. Emits one debug line per bus event with
    /// its full payload (session, reason) — the single place that answers
    /// "why did this stream/session die". `ForwardChanged` is skipped: it is
    /// a high-frequency ping, not a lifecycle transition.
    async fn event_logger(mut event_recv: broadcast::Receiver<Event>, cancel: CancellationToken) {
        loop {
            let event = tokio::select! {
                _ = cancel.cancelled() => return,
                event = event_recv.recv() => match event {
                    Ok(event) => event,
                    // Surface the loss instead of skipping it silently: the
                    // dropped lines are exactly the ones this log exists for.
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        debug!("lifecycle: dropped {} events due to lag", n);
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            };
            match &event {
                Event::StreamCreated { stream } => {
                    debug!("lifecycle: stream created, stream : {}", stream);
                }
                Event::StreamDeleted { stream, reason } => {
                    debug!(
                        "lifecycle: stream deleted, stream : {}, reason : {:?}",
                        stream, reason
                    );
                }
                Event::PublishStarted { stream, session } => {
                    debug!(
                        "lifecycle: publish started, stream : {}, session : {}",
                        stream, session
                    );
                }
                Event::PublishStopped {
                    stream,
                    session,
                    reason,
                } => {
                    debug!(
                        "lifecycle: publish stopped, stream : {}, session : {}, reason : {:?}",
                        stream, session, reason
                    );
                }
                Event::SubscribeStarted { stream, session } => {
                    debug!(
                        "lifecycle: subscribe started, stream : {}, session : {}",
                        stream, session
                    );
                }
                Event::SubscribeStopped {
                    stream,
                    session,
                    reason,
                } => {
                    debug!(
                        "lifecycle: subscribe stopped, stream : {}, session : {}, reason : {:?}",
                        stream, session, reason
                    );
                }
                Event::ForwardChanged { .. } => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn publish_check_tick(
        stream_map: Arc<RwLock<HashMap<String, PeerForward>>>,
        event_sender: broadcast::Sender<Event>,
        provisioned: Arc<HashSet<String>>,
        cable_hubs: Arc<std::sync::Mutex<HashMap<String, Arc<CableHub>>>>,
        #[cfg(feature = "source")] source_manager: SourceManager,
        #[cfg(feature = "cascade")] cascade_manager: crate::stream::cascade::CascadeManager,
        #[cfg(feature = "target")] target_manager: crate::stream::target::TargetManager,
        cancel: CancellationToken,
    ) {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
                _ = cancel.cancelled() => return,
            }
            let stream_map_read = stream_map.read().await;
            let mut remove_streams = vec![];
            for (stream, forward) in stream_map_read.iter() {
                forward.cleanup_closed_sessions().await;

                // Provisioned streams are never auto-deleted; an idle
                // provisioned stream is a standby stream, not a leak.
                if provisioned.contains(stream) {
                    continue;
                }
                // Same exemption as subscribe_check_tick: a stream with a
                // registered source has a standing producer, so
                // auto_delete_whip must not reclaim it just because a real
                // WHIP publisher left earlier — the source bridge may be
                // actively feeding it.
                #[cfg(feature = "source")]
                if source_manager.has_source(stream).await {
                    continue;
                }
                let timeout = forward.strategy().auto_delete_whip.0;
                if timeout < 0 {
                    continue;
                }
                let forward_info = forward.info().await;
                if forward_info.publish_leave_at > 0
                    && Utc::now().timestamp_millis() - forward_info.publish_leave_at > timeout
                {
                    remove_streams.push(stream.clone());
                }
            }
            if remove_streams.is_empty() {
                continue;
            }
            drop(stream_map_read);
            let mut stream_map = stream_map.write().await;
            for stream in remove_streams.iter() {
                if let Some(forward) = stream_map.get(stream) {
                    let timeout = forward.strategy().auto_delete_whip.0;
                    if timeout < 0 {
                        continue;
                    }
                    let forward_info = forward.info().await;
                    if forward_info.publish_leave_at > 0
                        && Utc::now().timestamp_millis() - forward_info.publish_leave_at > timeout
                    {
                        #[cfg(feature = "cascade")]
                        cascade_manager.close_epoch(stream, forward.epoch_id());
                        let _ = forward.close().await;
                        stream_map.remove(stream);
                        // The stream is gone for good: drop its cable hub,
                        // cancelling any UDP bridges and freeing their ports.
                        cable_hubs
                            .lock()
                            .expect("cable hubs lock poisoned")
                            .remove(stream);
                        #[cfg(feature = "target")]
                        target_manager.stop_stream(stream);
                        let publish_leave_at =
                            DateTime::from_timestamp_millis(forward_info.publish_leave_at)
                                .unwrap()
                                .format("%Y-%m-%d %H:%M:%S")
                                .to_string();
                        info!(
                            "stream : {}, publish leave timeout, publish leave time : {}",
                            stream, publish_leave_at
                        );

                        emit_stream_deleted(
                            &event_sender,
                            stream,
                            StreamDeleteReason::PublishLeaveTimeout,
                        );
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn subscribe_check_tick(
        stream_map: Arc<RwLock<HashMap<String, PeerForward>>>,
        event_sender: broadcast::Sender<Event>,
        provisioned: Arc<HashSet<String>>,
        cable_hubs: Arc<std::sync::Mutex<HashMap<String, Arc<CableHub>>>>,
        #[cfg(feature = "source")] source_manager: SourceManager,
        #[cfg(feature = "cascade")] cascade_manager: crate::stream::cascade::CascadeManager,
        #[cfg(feature = "target")] target_manager: crate::stream::target::TargetManager,
        cancel: CancellationToken,
    ) {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
                _ = cancel.cancelled() => return,
            }
            let stream_map_read = stream_map.read().await;
            let mut remove_streams = vec![];
            for (stream, forward) in stream_map_read.iter() {
                // Provisioned streams are never auto-deleted (orphan reaper
                // and subscribe-leave timeout alike).
                if provisioned.contains(stream) {
                    continue;
                }
                // A stream with a registered source has a standing (or
                // in-flight) producer: neither the orphan reaper nor
                // auto_delete_whep may reclaim it ahead of the source's own
                // lifecycle. Runtime-created sources matter here: the bridge
                // can take seconds to come up, and a fresh forward's
                // subscribe_leave_at is its creation time, so an aggressive
                // timeout would kill the stream before the source attaches.
                #[cfg(feature = "source")]
                if source_manager.has_source(stream).await {
                    continue;
                }
                let now = Utc::now().timestamp_millis();
                let subscribe_leave_at = forward.subscribe_leave_at().await;
                if subscribe_leave_at <= 0 {
                    continue;
                }
                let strategy = forward.strategy();
                // Orphaned streams are reclaimed without any timeout gate: a
                // viewer that vanishes ungracefully never reaches remove_peer,
                // so this tick is the only path that frees the stream. The
                // exception: when neither auto-create is enabled, an empty
                // stream was provisioned explicitly (e.g. via the admin API)
                // and reaping it would make a later publish fail.
                let recreate = orphan_reap_allowed(strategy);
                if recreate
                    && now - subscribe_leave_at > ORPHAN_GRACE.as_millis() as i64
                    && forward.confirm_orphan_teardown().await
                {
                    remove_streams.push(stream.clone());
                    continue;
                }
                // Closed-session cleanup runs in publish_check_tick only, so we
                // don't duplicate the work (and the resulting events) each tick.
                let timeout = strategy.auto_delete_whep.0;
                if timeout < 0 {
                    continue;
                }
                if now - subscribe_leave_at > timeout {
                    remove_streams.push(stream.clone());
                }
            }
            if remove_streams.is_empty() {
                continue;
            }
            drop(stream_map_read);
            let mut stream_map = stream_map.write().await;
            for stream in remove_streams.iter() {
                if let Some(forward) = stream_map.get(stream) {
                    let now = Utc::now().timestamp_millis();
                    let subscribe_leave_at = forward.subscribe_leave_at().await;
                    if subscribe_leave_at <= 0 {
                        continue;
                    }
                    // Recheck under the write lock: a publisher or subscriber
                    // may have attached since the read pass.
                    let strategy = forward.strategy();
                    let recreate = orphan_reap_allowed(strategy);
                    let orphaned = recreate
                        && now - subscribe_leave_at > ORPHAN_GRACE.as_millis() as i64
                        && forward.confirm_orphan_teardown().await;
                    let timeout = strategy.auto_delete_whep.0;
                    let leave_timeout = timeout >= 0 && now - subscribe_leave_at > timeout;
                    if !orphaned && !leave_timeout {
                        continue;
                    }
                    #[cfg(feature = "cascade")]
                    cascade_manager.close_epoch(stream, forward.epoch_id());
                    let _ = forward.close().await;
                    stream_map.remove(stream);
                    // The stream is gone for good: drop its cable hub,
                    // cancelling any UDP bridges and freeing their ports.
                    cable_hubs
                        .lock()
                        .expect("cable hubs lock poisoned")
                        .remove(stream);
                    #[cfg(feature = "target")]
                    target_manager.stop_stream(stream);
                    let reason = if orphaned {
                        StreamDeleteReason::Orphaned
                    } else {
                        StreamDeleteReason::SubscribeLeaveTimeout
                    };
                    let subscribe_leave_at = DateTime::from_timestamp_millis(subscribe_leave_at)
                        .unwrap()
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string();
                    if orphaned {
                        info!(
                            "stream : {}, orphaned, subscribe leave time : {}",
                            stream, subscribe_leave_at
                        );
                    } else {
                        info!(
                            "stream : {}, subscribe leave timeout, subscribe leave time : {}",
                            stream, subscribe_leave_at
                        );
                    }

                    emit_stream_deleted(&event_sender, stream, reason);
                }
            }
        }
    }

    /// Public stream creation (admin API). Provisioned streams are owned by
    /// the config file: creating one through the API is always a conflict,
    /// even in the brief window where an internal teardown has unregistered
    /// the forward but not yet reset it.
    pub async fn stream_create(&self, stream: String) -> std::result::Result<(), anyhow::Error> {
        if self.is_provisioned(&stream) {
            return Err(anyhow::anyhow!(
                "stream '{stream}' is declared in the config file and cannot be created through the API"
            ));
        }
        self.do_stream_create(stream).await
    }

    async fn do_stream_create(&self, stream: String) -> std::result::Result<(), anyhow::Error> {
        {
            let stream_map = self.stream_map.read().await;
            if stream_map.contains_key(&stream) {
                return Err(anyhow::anyhow!("resource already exists"));
            }
        }

        debug!("create stream: {}", stream.clone());
        let forward = self.build_forward(&stream);

        let mut stream_map = self.stream_map.write().await;
        if stream_map.contains_key(&stream) {
            let _ = forward.close().await;
            return Err(anyhow::anyhow!("resource already exists"));
        }
        stream_map.insert(stream.clone(), forward.clone());
        drop(stream_map);
        self.register_stream_created(&stream);
        self.init_stream_forward(&stream, &forward).await;
        Ok(())
    }

    /// Pre-register every stream declared in the config file so that it
    /// exists (and is listed) even while idle. Provisioned streams are exempt
    /// from automatic teardown; their `StreamCreated` events fire here, at
    /// startup, so hooks and the recorder see them immediately.
    ///
    /// Must be called after hook/recorder init so the bus consumers are
    /// already subscribed (the bus does not replay).
    pub async fn provision_streams(&self) {
        let mut names: Vec<&String> = self.config.stream.streams.keys().collect();
        names.sort();
        for stream in names {
            if let Err(e) = self.do_stream_create(stream.clone()).await {
                // A stream can already exist if e.g. the RTSP server created
                // it first; that is not an error worth aborting startup for.
                debug!("provision stream {} skipped: {}", stream, e);
            }
        }
    }

    /// Whether `stream` is declared in the config file (`[stream.<name>]`).
    pub fn is_provisioned(&self, stream: &str) -> bool {
        self.provisioned.contains(stream)
    }

    /// Whether `stream` currently has a live publisher session (a real WHIP
    /// publisher or a source bridge's virtual one). Drives the target
    /// supervisors' media-driven start/stop.
    #[cfg(any(
        feature = "target-whip",
        feature = "target-rtp",
        feature = "target-rtsp"
    ))]
    pub async fn has_publisher(&self, stream: &str) -> bool {
        self.info(vec![stream.to_string()])
            .await
            .first()
            .is_some_and(|s| s.publish.sessions.iter().any(|x| x.leave_at == 0))
    }

    /// Whether `stream` is a provisioned stream with `on_demand = true`.
    /// Drives the recorder's publish-triggered recording for such streams,
    /// and the target supervisor's on-demand source kick.
    #[cfg(any(
        feature = "recorder",
        all(
            feature = "source",
            any(
                feature = "target-whip",
                feature = "target-rtp",
                feature = "target-rtsp"
            )
        )
    ))]
    pub fn is_on_demand_stream(&self, stream: &str) -> bool {
        self.config
            .stream
            .streams
            .get(stream)
            .is_some_and(|e| e.on_demand)
    }

    /// Get (or create) the stream-level cable hub for `stream`. Hubs are
    /// created alongside the forward and survive provisioned-stream resets;
    /// they are dropped only when the stream itself is deleted.
    fn cable_hub_for(&self, stream: &str) -> Arc<CableHub> {
        let mut hubs = self.cable_hubs.lock().expect("cable hubs lock poisoned");
        hubs.entry(stream.to_string())
            .or_insert_with(|| {
                if let Some(entry) = self.config.stream.streams.get(stream) {
                    return Arc::new(CableHub::from_configs(&entry.cables));
                }
                Arc::new(CableHub::bare())
            })
            .clone()
    }

    #[cfg(feature = "source")]
    pub(crate) fn source_net_config(&self) -> crate::stream::source::SourceNetConfig {
        crate::stream::source::SourceNetConfig {
            #[cfg(feature = "source-whep")]
            ice_servers: self.config.ice_servers.clone(),
            #[cfg(feature = "source-whep")]
            ice_addrs: self.config.outgoing_ice_addrs.clone(),
            #[cfg(feature = "source-whep")]
            ice_external_ips: self.config.ice_external_ips.clone(),
            #[cfg(feature = "source-whep")]
            ice_external_ip_type: self.config.ice_external_ip_type,
        }
    }

    fn build_forward(&self, stream: &str) -> PeerForward {
        let entry = self.config.stream.streams.get(stream);
        let strategy = api::strategy::Strategy::effective(
            &self.config.strategy,
            entry.and_then(|e| e.strategy.as_ref()),
        );
        let cables = self.cable_hub_for(stream);
        let forward = PeerForward::new(
            stream.to_string(),
            IceConfig {
                ice_servers: self.config.ice_servers.clone(),
                ice_udp_addrs: self.config.ice_udp_addrs.clone(),
                outgoing_ice: self.config.outgoing_ice_addrs.clone(),
                udp_mux: self.udp_mux.clone(),
                ice_tcp_addrs: self.config.ice_tcp_addrs.clone(),
                tcp_mux: self.tcp_mux.clone(),
                crypto_provider: self.crypto_provider.clone(),
                ice_lite: self.config.ice_lite,
                ice_external_ips: self.config.ice_external_ips.clone(),
                ice_external_ip_type: self.config.ice_external_ip_type,
            },
            cables,
            strategy,
            self.event_sender.clone(),
        );
        #[cfg(feature = "usage")]
        {
            *forward.internal.usage.lock().unwrap() = self.usage.clone();
        }
        forward
    }

    fn register_stream_created(&self, stream: &str) {
        info!("add stream : {}", stream);
        emit_stream_created(&self.event_sender, stream);
    }

    async fn init_stream_forward(&self, stream: &str, forward: &PeerForward) {
        if let Some(entry) = self.config.stream.streams.get(stream) {
            forward
                .cables()
                .attach_static_endpoints(stream, entry)
                .await;
        }
    }

    /// Public stream deletion (admin API). Provisioned streams are owned by
    /// the config file and cannot be deleted through the API.
    pub async fn stream_delete(&self, stream: String) -> std::result::Result<(), anyhow::Error> {
        if self.is_provisioned(&stream) {
            return Err(anyhow::anyhow!(
                "stream '{stream}' is declared in the config file and cannot be deleted"
            ));
        }
        self.teardown_stream(&stream).await
    }

    /// Internal teardown used by the RTSP server (re-ANNOUNCE) and by
    /// session-removal cascades. A dynamic stream is removed outright. A
    /// provisioned stream cannot be unregistered, so its forward is reset to
    /// standby instead: all sessions closed, sources stopped, an empty
    /// forward re-registered. The media-plane replacement is signalled with
    /// a `StreamDeleted` + `StreamCreated` pair so per-stream consumers
    /// (recorder, hooks) restart their state; the registration itself never
    /// lapses and no automatic path ever emits `StreamDeleted` for it.
    pub(crate) async fn teardown_stream(
        &self,
        stream: &str,
    ) -> std::result::Result<(), anyhow::Error> {
        let forward = {
            let mut stream_map = self.stream_map.write().await;
            let forward = stream_map.remove(stream);
            #[cfg(feature = "cascade")]
            if let Some(ref f) = forward {
                self.cascade_manager.close_epoch(stream, f.epoch_id());
            }
            forward
        };
        let _ = match forward {
            Some(forward) => forward.close().await,
            None => return Err(anyhow::anyhow!("resource not exists")),
        };

        if self.is_provisioned(stream) {
            // A provisioned stream is reset, not deleted: the event pair
            // carries the dedicated Reset reason so hooks can tell a standby
            // reset apart from a real deletion.
            emit_stream_deleted(&self.event_sender, stream, StreamDeleteReason::Reset);
            #[cfg(feature = "source")]
            let _ = self
                .stop_stream_source(stream, SessionStopReason::PeerClosed)
                .await;
            // The cable hub is intentionally NOT dropped: the reset rebuilds
            // the forward on the same hub, so cable buses and UDP bridges
            // (and their listen ports) survive the reset untouched.
            self.reset_provisioned_stream(stream).await;
        } else {
            self.cable_hubs
                .lock()
                .expect("cable hubs lock poisoned")
                .remove(stream);
            #[cfg(feature = "target")]
            self.target_manager.stop_stream(stream);
            self.do_stream_delete(stream.to_string()).await;
            info!("remove stream : {}", stream);
        }
        Ok(())
    }

    /// Re-register a provisioned stream after a teardown: rebuild an empty
    /// forward and restore the post-startup state — always-on sources are
    /// restarted, on-demand sources stay stopped until the next subscriber.
    /// Emits the paired `StreamCreated` so snapshot consumers see the stream
    /// return in standby state.
    async fn reset_provisioned_stream(&self, stream: &str) {
        let forward = self.build_forward(stream);
        {
            let mut stream_map = self.stream_map.write().await;
            if stream_map.contains_key(stream) {
                // Someone recreated the stream concurrently; keep that one.
                let _ = forward.close().await;
                return;
            }
            stream_map.insert(stream.to_string(), forward.clone());
        }
        info!("reset provisioned stream to standby: {}", stream);
        self.register_stream_created(stream);
        self.init_stream_forward(stream, &forward).await;

        #[cfg(feature = "source")]
        if let Some(entry) = self.config.stream.streams.get(stream)
            && !entry.on_demand
            && !entry.sources.is_empty()
        {
            self.start_stream_sources(stream, entry, STARTUP_SOURCE_BUDGET)
                .await;
        }
    }

    async fn do_stream_delete(&self, stream: String) {
        emit_stream_deleted(&self.event_sender, &stream, StreamDeleteReason::ApiDeleted);
    }

    pub async fn publish_with_owner(
        &self,
        stream: String,
        offer: RTCSessionDescription,
        owner: Option<AuthPrincipal>,
    ) -> Result<Response> {
        trace!(
            "Publishing to stream: {}, offer type: {:?}",
            stream, offer.sdp_type
        );
        // A stream whose configured source is actively feeding tracks cannot
        // also accept a WHIP publisher — every subscriber would receive both
        // publishers' tracks mixed. Reject like mediamtx's "already
        // publishing" instead. (The reverse direction — a subscriber
        // starting the on-demand source while a publisher is live — is
        // guarded in `ensure_on_demand_source`.)
        #[cfg(feature = "source")]
        if self.source_manager.has_bridge(&stream).await
            || self.source_manager.has_source(&stream).await
            || self.source_manager.is_starting(&stream)
        {
            return Err(AppError::stream_source_active(format!(
                "stream '{stream}' has an active or starting configured source"
            )));
        }
        let forward = self
            .get_or_create_forward_for_operation(
                &stream,
                self.config.effective_strategy(&stream).auto_create_whip,
            )
            .await;

        match forward {
            Some(forward) => forward.set_publish_with_owner(offer, owner).await,
            None => Err(AppError::stream_not_found("stream not exists")),
        }
    }

    pub async fn subscribe(
        &self,
        stream: String,
        offer: RTCSessionDescription,
        owner: Option<AuthPrincipal>,
    ) -> Result<Response> {
        trace!(
            "Subscribing to stream: {}, offer SDP length: {}",
            stream,
            offer.sdp.len()
        );
        // An on-demand stream starts its configured sources here, before the
        // SDP answer is built, so the subscriber's answer already contains
        // the source tracks (WHIP/WHEP has no renegotiation). A source that
        // fails to come up fails the subscribe instead.
        #[cfg(feature = "source")]
        self.ensure_on_demand_source(&stream).await?;
        let forward = self
            .get_or_create_forward_for_operation(
                &stream,
                self.config.effective_strategy(&stream).auto_create_whep,
            )
            .await;

        if let Some(forward) = forward {
            Ok(forward.add_subscribe(offer, owner).await?)
        } else {
            Err(AppError::stream_not_found("stream not exists"))
        }
    }

    /// Look up an existing forward under a read lock; if absent and
    /// `auto_create` is true, create it outside of any lock and insert it
    /// under a brief write lock. Closes a racily-created duplicate to avoid
    /// leaking PeerForward resources.
    async fn get_or_create_forward_for_operation(
        &self,
        stream: &str,
        auto_create: bool,
    ) -> Option<PeerForward> {
        {
            let stream_map = self.stream_map.read().await;
            if let Some(forward) = stream_map.get(stream) {
                return Some(forward.clone());
            }
        }

        if !auto_create {
            return None;
        }

        let raw_forward = self.build_forward(stream);
        let (forward, duplicate_to_close) = {
            let mut stream_map = self.stream_map.write().await;
            if let Some(existing) = stream_map.get(stream) {
                (existing.clone(), Some(raw_forward.clone()))
            } else {
                stream_map.insert(stream.to_string(), raw_forward.clone());
                (raw_forward.clone(), None)
            }
        };
        if let Some(duplicate) = duplicate_to_close {
            let _ = duplicate.close().await;
        } else {
            self.register_stream_created(stream);
            self.init_stream_forward(stream, &forward).await;
        }
        Some(forward)
    }

    pub async fn is_session_owner(
        &self,
        stream: &str,
        session: &str,
        owner: Option<&AuthPrincipal>,
    ) -> Option<bool> {
        let forward = self.stream_map.read().await.get(stream).cloned();
        match forward {
            Some(forward) => forward.is_session_owner(session, owner).await,
            None => None,
        }
    }

    pub async fn add_ice_candidate(
        &self,
        stream: String,
        session: String,
        ice_candidates: String,
    ) -> Result<()> {
        let streams = self.stream_map.read().await;
        let forward = streams.get(&stream).cloned();
        drop(streams);
        if let Some(forward) = forward {
            forward.add_ice_candidate(session, ice_candidates).await
        } else {
            Err(AppError::session_not_found("session not exists"))
        }
    }

    pub async fn remove_stream_session(&self, stream: String, session: String) -> Result<()> {
        // Virtual subscribers (static targets, RTSP pulls) are listed in the
        // API but owned by their consumer's supervisor; deleting them through
        // the session API would desync the supervisor's own bookkeeping.
        if self
            .virtual_subscribers
            .read()
            .await
            .get(&stream)
            .is_some_and(|entries| entries.iter().any(|v| v.id == session))
        {
            return Err(AppError::BadRequest(format!(
                "session '{session}' on stream '{stream}' is a virtual subscriber owned by a static target or RTSP pull client and cannot be deleted"
            )));
        }
        let streams = self.stream_map.read().await;
        let forward = streams.get(&stream).cloned();
        drop(streams);
        if let Some(forward) = forward {
            match forward.remove_peer(session.clone()).await? {
                RemovePeerOutcome::PublisherRemoved => {
                    // A new publisher may already be mid-handshake on this
                    // forward — deleting the stream now would kill it, so
                    // skip the delete and let the new publisher take over.
                    if !forward.publish_setup_in_progress() {
                        self.stream_delete_allow_missing(stream).await?;
                    }
                }
                RemovePeerOutcome::Orphaned => {
                    // The orphan hint races with publishers/subscribers
                    // attaching — confirm under the forward's locks first.
                    // When neither auto-create is enabled the stream was
                    // provisioned explicitly; leave its teardown to the
                    // admin so a later publish can still find it.
                    if orphan_reap_allowed(forward.strategy())
                        && forward.confirm_orphan_teardown().await
                    {
                        self.stream_delete_allow_missing(stream).await?;
                    }
                }
                RemovePeerOutcome::None => {}
            }
            Ok(())
        } else {
            Err(AppError::session_not_found("session not exists"))
        }
    }

    /// Delete a stream whose teardown was decided by `remove_stream_session`.
    /// The reaper or a concurrent DELETE may have already removed it — that
    /// is the desired end state, so treat an already-missing stream as
    /// success instead of propagating `teardown_stream`'s "resource not
    /// exists" error (which would surface as a 500 on the DELETE API).
    async fn stream_delete_allow_missing(
        &self,
        stream: String,
    ) -> std::result::Result<(), anyhow::Error> {
        match self.teardown_stream(&stream).await {
            Err(_e) if !self.stream_map.read().await.contains_key(&stream) => {
                debug!(
                    "stream : {} already removed by a concurrent teardown",
                    stream
                );
                Ok(())
            }
            result => result,
        }
    }

    pub async fn layers(&self, stream: String) -> Result<Vec<Layer>> {
        let stream_map = self.stream_map.read().await;
        let forward = stream_map.get(&stream).cloned();
        drop(stream_map);
        if let Some(forward) = forward {
            forward.layers().await
        } else {
            Err(AppError::stream_not_found("stream not exists"))
        }
    }

    pub async fn session_layers(&self, stream: String, session: &str) -> Result<Vec<Layer>> {
        let stream_map = self.stream_map.read().await;
        let forward = stream_map.get(&stream).cloned();
        drop(stream_map);
        let Some(forward) = forward else {
            return Err(AppError::stream_not_found("stream not exists"));
        };
        if !forward.has_subscribe_session(session).await {
            return Err(AppError::session_not_found("session not exists"));
        }
        forward.layers().await
    }

    /// Inject a message into a stream's cable. Without `session` the message
    /// is broadcast onto the resolved bus's `to_subscribers` (the declared
    /// cable for `label`, else the anonymous default pair); with `session`
    /// it is sent directly onto that session's open datachannel with this
    /// label. Returns the receiver count: the bus's live receivers minus
    /// the permanent drain task for broadcast, 1 for a successful direct
    /// send. A direct send's failure is classified by
    /// [`Self::cable_send_error`]: only a closed channel evicts the registry
    /// entry and reports the session as gone — a still-connecting channel
    /// (409, retryable) or an oversized payload (400) leaves it intact.
    pub async fn cable_inject(
        &self,
        stream: &str,
        label: &str,
        data: Vec<u8>,
        session: Option<&str>,
    ) -> Result<usize> {
        let stream_map = self.stream_map.read().await;
        let forward = stream_map.get(stream).cloned();
        drop(stream_map);
        let Some(forward) = forward else {
            return Err(AppError::stream_not_found("stream not exists"));
        };
        match session {
            Some(session) => {
                let channel = forward.cable_channel(session, label).await.ok_or_else(|| {
                    AppError::session_not_found(format!(
                        "session '{session}' has no open channel '{label}'"
                    ))
                })?;
                let len = data.len() as u64;
                match channel.send(bytes::BytesMut::from(&data[..])).await {
                    Ok(()) => {
                        // The direct send bypasses the bus's write loop, so
                        // it feeds the DataChannel metrics itself.
                        metrics::DATACHANNEL_MESSAGES_TOTAL
                            .with_label_values(&["out"])
                            .inc();
                        metrics::DATACHANNEL_BYTES_TOTAL
                            .with_label_values(&["out"])
                            .inc_by(len);
                        metrics::STREAM_DATACHANNEL_BYTES_TOTAL
                            .with_label_values(&[stream, "out"])
                            .inc_by(len);
                        Ok(1)
                    }
                    Err(err) => {
                        let failure = Self::cable_send_error(session, label, &err);
                        if matches!(failure, AppError::SessionNotFound(_)) {
                            forward.evict_cable_channel(session, label, &channel).await;
                        }
                        Err(failure)
                    }
                }
            }
            None => {
                let sender = forward.cables().route(label).to_subscribers.clone();
                let receivers = sender.receiver_count().saturating_sub(1);
                // The permanent drain receiver keeps this from failing; a
                // hypothetical zero-receiver error just means nobody got it.
                let _ = sender.send(data);
                Ok(receivers)
            }
        }
    }

    /// Classify a failed direct send onto a cable channel. Only a closed
    /// channel is terminal — the registry entry is stale and the caller
    /// reports the session as gone (404). A still-connecting channel (the
    /// registry holds channels before their DCEP handshake completes) is a
    /// retryable conflict (409), and a payload over the channel's negotiated
    /// max message size is a client error (400): neither must evict the
    /// entry, the channel itself is still healthy.
    fn cable_send_error(session: &str, label: &str, err: &webrtc::error::Error) -> AppError {
        match err {
            webrtc::error::Error::ErrDataChannelClosed => AppError::session_not_found(format!(
                "session '{session}' channel '{label}' is gone"
            )),
            webrtc::error::Error::ErrDataChannelNotOpen => AppError::conflict(format!(
                "session '{session}' channel '{label}' is not open yet; retry"
            )),
            webrtc::error::Error::ErrOutboundPacketTooLarge => AppError::bad_request(format!(
                "payload exceeds channel '{label}'s negotiated max message size"
            )),
            err => AppError::InternalServerError(anyhow::anyhow!(
                "session '{session}' channel '{label}' send failed: {err}"
            )),
        }
    }

    /// Subscribe to a stream's cable bus in the receive direction: the
    /// resolved bus's `to_publisher` receiver (the declared cable for
    /// `label`, else the anonymous default pair) — messages flowing from
    /// peer channels (and DC-target UDP injects) towards the publisher
    /// seat, the counterpart of [`Self::cable_inject`]'s broadcast side.
    /// Senders are not tagged, so no per-session receive exists.
    pub async fn cable_subscribe(
        &self,
        stream: &str,
        label: &str,
    ) -> Result<broadcast::Receiver<Vec<u8>>> {
        let stream_map = self.stream_map.read().await;
        let forward = stream_map.get(stream).cloned();
        drop(stream_map);
        let Some(forward) = forward else {
            return Err(AppError::stream_not_found("stream not exists"));
        };
        Ok(forward.cables().route(label).to_publisher.subscribe())
    }

    pub async fn select_layer(
        &self,
        stream: String,
        session: String,
        layer: Option<Layer>,
    ) -> Result<()> {
        let stream_map = self.stream_map.read().await;
        let forward = stream_map.get(&stream).cloned();
        drop(stream_map);
        if let Some(forward) = forward {
            forward.select_layer(session, layer).await
        } else {
            Err(AppError::stream_not_found("stream not exists"))
        }
    }

    pub async fn change_resource(
        &self,
        stream: String,
        session: String,
        change: (String, bool),
    ) -> Result<()> {
        let stream_map = self.stream_map.read().await;
        let forward = stream_map.get(&stream).cloned();
        drop(stream_map);
        if let Some(forward) = forward {
            forward.change_resource(session, change).await
        } else {
            Err(AppError::stream_not_found("stream not exists"))
        }
    }

    pub async fn info(&self, streams: Vec<String>) -> Vec<api::response::Stream> {
        let mut streams = streams.clone();
        streams.retain(|stream| !stream.trim().is_empty());
        let mut resp = vec![];
        {
            let stream_map = self.stream_map.read().await;
            for (stream, forward) in stream_map.iter() {
                if streams.is_empty() || streams.contains(stream) {
                    let mut info: api::response::Stream = forward.info().await.into();
                    Self::backfill_stream_flags(&self.config.stream, &mut info);
                    resp.push(info);
                }
            }
        }
        Self::backfill_virtual_subscribers(&self.virtual_subscribers, &mut resp).await;
        resp
    }

    /// Append the registered virtual subscribers (static targets, RTSP pull
    /// clients) to each stream's subscribe session list. They tap tracks
    /// directly and have no real session in the forward, so — mirroring the
    /// `virtual-source` publisher synthesized in `PeerForward::info` — they
    /// surface here as always-Connected sessions with reserved `virtual-…`
    /// ids.
    async fn backfill_virtual_subscribers(
        virtual_subscribers: &Arc<RwLock<HashMap<String, Vec<VirtualSubscriber>>>>,
        streams: &mut [api::response::Stream],
    ) {
        let virtual_subscribers = virtual_subscribers.read().await;
        for stream in streams.iter_mut() {
            let Some(entries) = virtual_subscribers.get(&stream.id) else {
                continue;
            };
            stream
                .subscribe
                .sessions
                .extend(entries.iter().map(|v| api::response::Session {
                    id: v.id.clone(),
                    created_at: v.create_at,
                    leave_at: 0,
                    state: api::response::RTCPeerConnectionState::Connected,
                    cascade: None,
                    has_data_channel: false,
                    stats: v.stats.snapshot(),
                }));
        }
    }

    /// Register a virtual subscriber on `stream`: an internal consumer that
    /// taps the forward's track broadcast directly (a static target, an RTSP
    /// pull client). While at least one is registered, the on-demand idle
    /// check treats the stream as consumed. Emits `SubscribeStarted` like a
    /// real subscriber, so dashboards and the on-demand supervisor observe
    /// the same lifecycle.
    ///
    /// Returns the consumer's media counter (live777#474): a target's send
    /// tasks `inc()` it per packet, and each send epoch registers it on the
    /// forward (`PeerForward::add_tap_stats`) so the stats tick folds it into
    /// the stream's outbound totals and the Prometheus `direction="out"`
    /// counters. The counter outlives individual send epochs, so a target's
    /// reported bytes accumulate across rebuilds.
    #[cfg(any(
        test,
        feature = "target-whip",
        feature = "target-rtp",
        feature = "target-rtsp",
        feature = "rtsp"
    ))]
    pub(crate) async fn add_virtual_subscriber(
        &self,
        stream: &str,
        id: String,
    ) -> Arc<crate::forward::stats::MediaStats> {
        let stats = Arc::new(crate::forward::stats::MediaStats::new());
        self.virtual_subscribers
            .write()
            .await
            .entry(stream.to_string())
            .or_default()
            .push(VirtualSubscriber {
                id: id.clone(),
                create_at: Utc::now().timestamp_millis(),
                stats: stats.clone(),
            });
        metrics::SUBSCRIBE.inc();
        // A pending on-demand stop is obsolete the moment a consumer
        // arrives — cancel it eagerly; the event below re-cancels it for
        // any consumer listening asynchronously.
        #[cfg(feature = "source")]
        self.cancel_on_demand_stop(stream).await;
        let _ = self.event_sender.send(Event::SubscribeStarted {
            stream: stream.to_string(),
            session: id,
        });
        stats
    }
    /// Remove the matching virtual-subscriber instance previously added with
    /// [`Manager::add_virtual_subscriber`]. Idempotent: unknown ids and stale
    /// instances are a no-op, mirroring `remove_subscribe`. The consumer's
    /// media counter is detached from the forward only if it is still the
    /// registered instance, folding its un-sampled tail into the stream's
    /// outbound totals.
    #[cfg(any(
        test,
        feature = "target-whip",
        feature = "target-rtp",
        feature = "target-rtsp",
        feature = "rtsp"
    ))]
    pub(crate) async fn remove_virtual_subscriber(
        &self,
        stream: &str,
        id: &str,
        stats: &Arc<crate::forward::stats::MediaStats>,
    ) {
        {
            let mut all = self.virtual_subscribers.write().await;
            let Some(entries) = all.get_mut(stream) else {
                return;
            };
            let Some(pos) = entries
                .iter()
                .position(|s| s.id == id && Arc::ptr_eq(&s.stats, stats))
            else {
                return;
            };
            entries.remove(pos);
            if entries.is_empty() {
                all.remove(stream);
            }
        }
        // Detach the consumer's counter from the forward's tap list (the
        // fold keeps the stream total monotonic). Only the tap-capable
        // features carry a live forward lookup; without them no tap was
        // ever registered.
        #[cfg(any(feature = "target-rtp", feature = "target-rtsp"))]
        if let Some(forward) = self.get_forward(stream).await {
            forward.remove_tap_stats(stats).await;
        }
        metrics::SUBSCRIBE.dec();
        let _ = self.event_sender.send(Event::SubscribeStopped {
            stream: stream.to_string(),
            session: id.to_string(),
            reason: SessionStopReason::PeerClosed,
        });
        // The last consumer may have gone away: arm the close-after timer
        // eagerly instead of relying on the event alone (which broadcast
        // lag can drop).
        #[cfg(feature = "source")]
        self.maybe_arm_on_demand_stop(stream).await;
    }

    /// Fill in the config-derived flags (`provisioned`, `on_demand`) and the
    /// declared cables on an API stream view; the forward itself doesn't
    /// know them.
    fn backfill_stream_flags(
        stream_cfg: &crate::config::StreamConfig,
        stream: &mut api::response::Stream,
    ) {
        if let Some(entry) = stream_cfg.streams.get(&stream.id) {
            stream.provisioned = true;
            stream.on_demand = entry.on_demand;
            stream.cables = entry.cables.iter().map(Into::into).collect();
        }
    }

    #[cfg(feature = "cascade")]
    pub(crate) fn effective_auto_create_whip(&self, stream: &str) -> bool {
        self.config.effective_strategy(stream).auto_create_whip
    }

    #[cfg(feature = "cascade")]
    pub(crate) async fn get_or_create_forward_with_cascade_epoch(
        &self,
        stream: &str,
        auto_create: bool,
    ) -> Option<(PeerForward, Arc<crate::stream::cascade::StreamCascadeEpoch>)> {
        {
            let stream_map = self.stream_map.read().await;
            if let Some(forward) = stream_map.get(stream) {
                let epoch = self
                    .cascade_manager
                    .ensure_epoch(stream, forward.epoch_id());
                return Some((forward.clone(), epoch));
            }
        }

        if !auto_create {
            return None;
        }

        let raw_forward = self.build_forward(stream);
        let (forward, epoch, duplicate_to_close) = {
            let mut stream_map = self.stream_map.write().await;
            if let Some(existing) = stream_map.get(stream) {
                let epoch = self
                    .cascade_manager
                    .ensure_epoch(stream, existing.epoch_id());
                (existing.clone(), epoch, Some(raw_forward.clone()))
            } else {
                stream_map.insert(stream.to_string(), raw_forward.clone());
                let epoch = self
                    .cascade_manager
                    .ensure_epoch(stream, raw_forward.epoch_id());
                (raw_forward.clone(), epoch, None)
            }
        };
        if let Some(duplicate) = duplicate_to_close {
            let _ = duplicate.close().await;
        } else {
            self.register_stream_created(stream);
            self.init_stream_forward(stream, &forward).await;
        }
        Some((forward, epoch))
    }

    #[cfg(feature = "cascade")]
    pub(crate) async fn get_forward_with_cascade_epoch(
        &self,
        stream: &str,
    ) -> Option<(PeerForward, Arc<crate::stream::cascade::StreamCascadeEpoch>)> {
        let stream_map = self.stream_map.read().await;
        let forward = stream_map.get(stream)?;
        let epoch = self
            .cascade_manager
            .ensure_epoch(stream, forward.epoch_id());
        Some((forward.clone(), epoch))
    }

    #[cfg(feature = "cascade")]
    pub async fn cascade_pull(
        &self,
        stream: String,
        src: String,
        token: Option<String>,
    ) -> Result<()> {
        let cascade_manager = self.cascade_manager.clone();
        cascade_manager.pull(self, stream, src, token).await
    }

    #[cfg(feature = "cascade")]
    pub async fn cascade_push(
        &self,
        stream: String,
        dst: String,
        token: Option<String>,
    ) -> Result<String> {
        // A cascade push is a subscriber of this stream: start on-demand
        // sources before the reforward session is set up.
        #[cfg(feature = "source")]
        self.ensure_on_demand_source(&stream).await?;
        let cascade_manager = self.cascade_manager.clone();
        cascade_manager.push(self, stream, dst, token).await
    }

    /// Periodic media-statistics sampler: refreshes per-session bitrates,
    /// folds byte deltas into the stream and server totals, and bumps the
    /// stats version so SSE/net4mqtt stream subscribers refresh their
    /// snapshot on a fixed cadence. The version bump is unconditional on
    /// purpose: any trigger based on byte deltas cannot see derived values
    /// change — most notably a silent stream's rate decaying to zero — so
    /// stats freshness is driven by cadence, not detection.
    async fn stats_tick(
        stream_map: Arc<RwLock<HashMap<String, PeerForward>>>,
        virtual_subscribers: Arc<RwLock<HashMap<String, Vec<VirtualSubscriber>>>>,
        stats_version: watch::Sender<u64>,
        cancel: CancellationToken,
    ) {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(STATS_SAMPLE_INTERVAL) => {}
                _ = cancel.cancelled() => return,
            }
            // Clone the forwards out first so stream creation/teardown
            // (write lock on the map) is not blocked while sampling.
            let forwards: Vec<PeerForward> = stream_map.read().await.values().cloned().collect();
            for forward in forwards {
                let sample = forward.sample_stats().await;
                let deltas = sample.deltas;
                if deltas.inbound > 0 {
                    metrics::RTP_BYTES_TOTAL
                        .with_label_values(&["in"])
                        .inc_by(deltas.inbound);
                    metrics::STREAM_RTP_BYTES_TOTAL
                        .with_label_values(&[forward.stream.as_str(), "in"])
                        .inc_by(deltas.inbound);
                }
                if deltas.outbound > 0 {
                    metrics::RTP_BYTES_TOTAL
                        .with_label_values(&["out"])
                        .inc_by(deltas.outbound);
                    metrics::STREAM_RTP_BYTES_TOTAL
                        .with_label_values(&[forward.stream.as_str(), "out"])
                        .inc_by(deltas.outbound);
                }
                // Set (not inc/dec) per-stream session gauges from the live
                // counts so they cannot drift across churn; series of
                // deleted streams are removed by `emit_stream_deleted`.
                metrics::STREAM_SESSIONS
                    .with_label_values(&[forward.stream.as_str(), "publish"])
                    .set(sample.publishers as f64);
                // Virtual subscribers (static targets, RTSP pulls) have no
                // session in the forward, so the sample cannot see them;
                // count them like the virtual publisher is counted on the
                // publish side.
                let virtual_count = virtual_subscribers
                    .read()
                    .await
                    .get(forward.stream.as_str())
                    .map_or(0, Vec::len) as u64;
                metrics::STREAM_SESSIONS
                    .with_label_values(&[forward.stream.as_str(), "subscribe"])
                    .set((sample.subscribers + virtual_count) as f64);
            }
            stats_version.send_modify(|v| *v += 1);
        }
    }

    /// Static output targets declared in the config file, as
    /// `(stream, target)` pairs sorted by stream name for a deterministic
    /// startup order.
    #[cfg(feature = "target")]
    pub fn static_targets(&self) -> Vec<(String, crate::config::TargetConfig)> {
        let mut targets: Vec<(String, crate::config::TargetConfig)> = self
            .config
            .stream
            .streams
            .iter()
            .flat_map(|(stream, entry)| {
                entry
                    .targets
                    .iter()
                    .map(move |target| (stream.clone(), target.clone()))
            })
            .collect();
        targets.sort_by(|a, b| a.0.cmp(&b.0));
        targets
    }

    /// Shutdown token shared by the manager's background tasks.
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    async fn do_snapshot(
        stream_map: &Arc<RwLock<HashMap<String, PeerForward>>>,
        stream_cfg: &crate::config::StreamConfig,
        virtual_subscribers: &Arc<RwLock<HashMap<String, Vec<VirtualSubscriber>>>>,
        streams: &[String],
    ) -> Vec<api::response::Stream> {
        let stream_map = stream_map.read().await;
        let mut infos: Vec<api::response::Stream> = vec![];
        for forward in stream_map.values() {
            if !streams.is_empty() && !streams.contains(&forward.stream) {
                continue;
            }
            let mut info: api::response::Stream = forward.info().await.into();
            Self::backfill_stream_flags(stream_cfg, &mut info);
            infos.push(info);
        }
        drop(stream_map);
        Self::backfill_virtual_subscribers(virtual_subscribers, &mut infos).await;
        infos.sort_by(|a, b| a.id.cmp(&b.id));
        for info in &mut infos {
            info.publish.sessions.sort_by(|a, b| a.id.cmp(&b.id));
            info.subscribe.sessions.sort_by(|a, b| a.id.cmp(&b.id));
        }
        infos
    }

    #[cfg(any(feature = "net4mqtt", feature = "recorder"))]
    pub async fn snapshot(&self, streams: &[String]) -> Vec<api::response::Stream> {
        Self::do_snapshot(
            &self.stream_map,
            &self.config.stream,
            &self.virtual_subscribers,
            streams,
        )
        .await
    }

    pub async fn sse_handler(
        &self,
        streams: Vec<String>,
    ) -> Result<tokio::sync::mpsc::Receiver<Vec<api::response::Stream>>> {
        // A newer full snapshot supersedes older ones. Keep a single item of
        // backpressure so a slow dashboard or Liveman replica cannot accumulate
        // a queue of obsolete full snapshots.
        let (send, recv) = tokio::sync::mpsc::channel(1);
        let mut event_recv = self.event_sender.subscribe();
        let stream_map = self.stream_map.clone();
        let stream_cfg = self.config.stream.clone();
        let virtual_subscribers = self.virtual_subscribers.clone();
        let mut stats_version = self.stats_version.subscribe();
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            // Dedup on the exact serialized payload, which covers the stats:
            // the stats tick transmits only when something visible actually
            // changed — live rates refresh every tick while media flows, a
            // silent stream's decay to zero is pushed exactly once, and an
            // idle server sends nothing.
            let mut last_payload: Option<String> = None;

            #[allow(clippy::too_many_arguments)]
            async fn send_snapshot(
                stream_map: &Arc<RwLock<HashMap<String, PeerForward>>>,
                stream_cfg: &crate::config::StreamConfig,
                virtual_subscribers: &Arc<RwLock<HashMap<String, Vec<VirtualSubscriber>>>>,
                streams: &[String],
                last_payload: &mut Option<String>,
                send: &tokio::sync::mpsc::Sender<Vec<api::response::Stream>>,
                event_recv: &mut broadcast::Receiver<Event>,
                stats_version: &mut watch::Receiver<u64>,
                cancel: &CancellationToken,
            ) -> bool {
                let permit = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return false,
                    permit = send.reserve() => match permit {
                        Ok(permit) => permit,
                        Err(_) => return false,
                    },
                };
                // Drain events and stats ticks queued while waiting for a slow
                // consumer so they fold into this single snapshot.
                let mut events_closed = false;
                loop {
                    match event_recv.try_recv() {
                        Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                        Err(broadcast::error::TryRecvError::Empty) => break,
                        Err(broadcast::error::TryRecvError::Closed) => {
                            events_closed = true;
                            break;
                        }
                    }
                }
                let _ = stats_version.borrow_and_update();
                let infos =
                    Manager::do_snapshot(stream_map, stream_cfg, virtual_subscribers, streams)
                        .await;
                let Ok(payload) = serde_json::to_string(&infos) else {
                    // Plain-data structs cannot realistically fail to
                    // serialize; keep the stream alive if they ever do.
                    return !events_closed;
                };
                if last_payload.as_deref() == Some(payload.as_str()) {
                    return !events_closed;
                }
                trace!("sse send snapshot with {} streams", infos.len());
                *last_payload = Some(payload);
                permit.send(infos);
                !events_closed
            }

            // Send an initial snapshot so the consumer has current state immediately.
            if !send_snapshot(
                &stream_map,
                &stream_cfg,
                &virtual_subscribers,
                &streams,
                &mut last_payload,
                &send,
                &mut event_recv,
                &mut stats_version,
                &cancel,
            )
            .await
            {
                return;
            }

            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        break;
                    }
                    event = event_recv.recv() => {
                        let mut relevant = match event {
                            Ok(event) => {
                                streams.is_empty() || streams.iter().any(|s| s == event.stream())
                            }
                            // Re-sync unconditionally after dropping events.
                            Err(broadcast::error::RecvError::Lagged(_)) => true,
                            Err(broadcast::error::RecvError::Closed) => break,
                        };
                        let mut events_closed = false;
                        loop {
                            match event_recv.try_recv() {
                                Ok(event) => {
                                    relevant |= streams.is_empty()
                                        || streams.iter().any(|s| s == event.stream());
                                }
                                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                                    relevant = true;
                                }
                                Err(broadcast::error::TryRecvError::Empty) => break,
                                Err(broadcast::error::TryRecvError::Closed) => {
                                    events_closed = true;
                                    break;
                                }
                            }
                        }
                        if relevant
                            && !send_snapshot(
                                &stream_map,
                                &stream_cfg,
                                &virtual_subscribers,
                                &streams,
                                &mut last_payload,
                                &send,
                                &mut event_recv,
                                &mut stats_version,
                                &cancel,
                            )
                            .await
                        {
                            break;
                        }
                        if events_closed {
                            break;
                        }
                    }
                    // Stats tick: `watch` is level-triggered — a slow
                    // consumer coalesces missed ticks rather than losing
                    // them, and a closed channel ends the loop. The payload
                    // dedup in `send_snapshot` decides whether the tick
                    // produced anything worth sending.
                    result = stats_version.changed() => {
                        if result.is_err() {
                            break;
                        }
                        if !send_snapshot(
                            &stream_map,
                            &stream_cfg,
                            &virtual_subscribers,
                            &streams,
                            &mut last_payload,
                            &send,
                            &mut event_recv,
                            &mut stats_version,
                            &cancel,
                        )
                        .await
                        {
                            break;
                        }
                    }
                }
            }
        });
        Ok(recv)
    }

    #[cfg(feature = "source")]
    async fn wait_for_source_codec(&self, stream_id: &str, timeout: Duration) -> bool {
        let start = std::time::Instant::now();

        while start.elapsed() < timeout {
            if self.source_manager.is_codec_ready(stream_id).await {
                return true;
            }

            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }

        false
    }

    // ── On-demand sources ──────────────────────────────────────────────
    //
    // A stream with `on_demand = true` keeps its configured sources stopped
    // until the first subscriber (WHEP / cascade / RTSP pull) arrives, and
    // stops them again `on_demand_close_after_ms` after the last one leaves.
    // The stream itself is provisioned and stays listed the whole time.

    /// Start the stream's configured sources if it is an on-demand stream
    /// whose sources are not running. Blocks until the source bridge is up
    /// (up to `on_demand_start_timeout_ms`) so the caller's SDP answer can
    /// include the source tracks — WHIP/WHEP has no renegotiation, so a
    /// subscriber answered before the tracks exist would never receive
    /// media; instead the subscribe fails with an error and the client can
    /// retry.
    ///
    /// Non-on-demand streams with actual media sources wait up to the normal
    /// startup budget while their background start is pending; a live WHIP
    /// publisher satisfies the same requirement. A source that is still
    /// unavailable at the deadline fails explicitly rather than establishing
    /// a trackless session that cannot recover.
    ///
    /// Readiness is judged by the *bridge*, not by source existence: a
    /// source that is merely present (a concurrent start still waiting for
    /// its codec, or a zombie from a failed start) has no tracks yet, so
    /// answering a subscriber now would break it silently. Such callers
    /// serialize behind the per-stream lock below instead.
    #[cfg(feature = "source")]
    pub async fn ensure_on_demand_source(&self, stream: &str) -> Result<()> {
        // A pending stop from the previous viewer epoch is obsolete the
        // moment a new consumer arrives — cancel it before any early return.
        self.cancel_on_demand_stop(stream).await;

        let Some(entry) = self.config.stream.streams.get(stream) else {
            return Ok(());
        };
        let has_media_source = entry.sources.iter().any(|source| {
            source.url.is_some() || {
                #[cfg(feature = "native-source")]
                {
                    source.to_spec(stream).is_some()
                }
                #[cfg(not(feature = "native-source"))]
                {
                    false
                }
            }
        });
        if !has_media_source {
            return Ok(());
        }
        if !entry.on_demand {
            let deadline = std::time::Instant::now() + STARTUP_SOURCE_BUDGET.codec_timeout;
            loop {
                if self.source_manager.has_bridge(stream).await {
                    return Ok(());
                }
                if let Some(forward) = self.stream_map.read().await.get(stream).cloned()
                    && !forward.has_no_live_publisher().await
                {
                    return Ok(());
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    return Err(AppError::throw(format!(
                        "source for stream '{stream}' is not ready"
                    )));
                }
                tokio::time::sleep(
                    Duration::from_millis(50).min(deadline.saturating_duration_since(now)),
                )
                .await;
            }
        }
        if self.source_manager.has_bridge(stream).await {
            // The sources are already running, and the pending stop was
            // cancelled above: re-arm the close-after timer so a caller
            // that never consumes (a failed subscribe handshake, a cascade
            // push retrying an unreachable downstream) leaves the sources
            // running only for close_after instead of forever. A real
            // subscriber cancels it again via SubscribeStarted.
            self.maybe_arm_on_demand_stop(stream).await;
            return Ok(());
        }

        // Serialize start vs. start and start vs. stop for THIS stream only.
        // A subscriber arriving while another one's start is in flight
        // blocks here and then finds the bridge up.
        let lock = self.on_demand_lock(stream).await;
        let _guard = lock.lock().await;
        if self.source_manager.has_bridge(stream).await {
            // Same re-arm as above: the pending stop was cancelled on entry.
            self.maybe_arm_on_demand_stop(stream).await;
            return Ok(());
        }

        // A live WHIP/cascade publisher feeds the media; starting the
        // configured source would mix two publishers' tracks.
        let forward = self.stream_map.read().await.get(stream).cloned();
        if let Some(forward) = forward
            && !forward.has_no_live_publisher().await
        {
            return Ok(());
        }

        // A source left over from a failed start (present, but no bridge)
        // would make `add_source` bail — remove the zombie before retrying.
        // No PublishStopped can be emitted here: the zombie never had a
        // bridge, so no PublishStarted was ever paired with it.
        if self.source_manager.has_source(stream).await {
            self.stop_stream_source_locked(stream, SessionStopReason::PeerClosed)
                .await?;
        }

        let budget = SourceStartBudget::on_demand(entry).for_entry(entry);

        info!("on-demand: starting sources for stream {}", stream);
        self.start_stream_sources(stream, entry, budget).await;

        if self.source_manager.has_bridge(stream).await {
            // Safety net: arm the close-after timer now. A subscriber that
            // actually attaches cancels it via SubscribeStarted; a caller
            // that never consumes (RTSP DESCRIBE without PLAY, a failed
            // SDP handshake) leaves the source running only for close_after
            // instead of forever. `close_after` must comfortably exceed a
            // subscribe handshake or the timer could stop the source while
            // the first subscriber is still connecting.
            self.maybe_arm_on_demand_stop(stream).await;
            return Ok(());
        }

        // Not ready: stop the half-started source inline so no zombie
        // lingers (and blocks later ensures) until the close-after timer
        // would get around to it.
        tracing::error!(
            "on-demand: source for stream {} not ready after {:?}",
            stream,
            budget.codec_timeout
        );
        self.stop_stream_source_locked(stream, SessionStopReason::PeerClosed)
            .await?;
        Err(AppError::throw(format!(
            "on-demand source for stream '{stream}' not ready"
        )))
    }

    /// Get (or create) the per-stream on-demand start/stop lock.
    #[cfg(feature = "source")]
    async fn on_demand_lock(&self, stream: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.on_demand_locks
            .lock()
            .await
            .entry(stream.to_string())
            .or_default()
            .clone()
    }

    /// Start all configured sources of one stream entry (shared by
    /// `auto_start_sources` and `ensure_on_demand_source`). `budget` bounds
    /// each wait along the way; see [`SourceStartBudget`].
    #[cfg(feature = "source")]
    async fn start_stream_sources(
        &self,
        stream_id: &str,
        entry: &crate::config::StreamEntry,
        budget: SourceStartBudget,
    ) {
        for source_cfg in &entry.sources {
            // Structured native sources: kind + capture + encoder
            #[cfg(feature = "native-source")]
            if let Some(spec) = source_cfg.to_spec(stream_id) {
                tracing::info!(
                    "Starting native source: {} (video_backend={}, audio_backend={})",
                    spec.stream_id,
                    spec.capture
                        .as_ref()
                        .map(|c| c.backend.as_str())
                        .unwrap_or("none"),
                    spec.audio_capture
                        .as_ref()
                        .map(|c| c.backend.as_str())
                        .unwrap_or("none"),
                );
                let source = match create_source_from_spec(&spec).await {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::error!("Failed to create source {}: {}", spec.stream_id, e);
                        continue;
                    }
                };
                self.start_single_source(source, &spec.stream_id, budget)
                    .await;
                continue;
            }
            // URL-based sources (RTSP / SDP / WHEP)
            if let Some(ref url) = source_cfg.url {
                tracing::info!(
                    "Starting URL-based source: {} from {}",
                    stream_id,
                    crate::stream::source::redact_url(url)
                );
                let source = match create_source_from_url(
                    stream_id,
                    url,
                    source_cfg,
                    self.source_net_config(),
                )
                .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::error!("Failed to create source {}: {}", stream_id, e);
                        continue;
                    }
                };
                self.start_single_source(source, stream_id, budget.for_source(source_cfg))
                    .await;
            }
        }
    }

    /// Stop the stream's source bridge + source (if running) and remove the
    /// virtual tracks they installed, returning the stream to standby.
    /// Serialized with on-demand starts through the per-stream lock, so a
    /// stop can never interleave with an in-flight `ensure_on_demand_source`.
    #[cfg(feature = "source")]
    pub async fn stop_stream_source(&self, stream: &str, reason: SessionStopReason) -> Result<()> {
        let lock = self.on_demand_lock(stream).await;
        let _guard = lock.lock().await;
        self.stop_stream_source_locked(stream, reason).await
    }

    /// Lock-free inner half of [`Manager::stop_stream_source`], for callers
    /// already holding the stream's on-demand lock. `PublishStopped` (and
    /// the `metrics::PUBLISH` decrement) is emitted only when a bridge
    /// actually existed, pairing the `PublishStarted` from bridge creation.
    #[cfg(feature = "source")]
    async fn stop_stream_source_locked(
        &self,
        stream: &str,
        reason: SessionStopReason,
    ) -> Result<()> {
        self.source_manager.cancel_start(stream);
        // Snapshot before removal: `remove_source` drops the bridge too.
        let had_bridge = self.source_manager.has_bridge(stream).await;
        if self.source_manager.has_source(stream).await {
            self.source_manager.remove_source(stream).await?;
        }
        if let Some(forward) = self.stream_map.read().await.get(stream) {
            forward.remove_virtual_tracks().await;
        }
        if had_bridge {
            self.emit_source_publish_stopped(stream, reason);
        }
        info!("stopped source for stream {}", stream);
        Ok(())
    }

    /// Emit the virtual publisher's `PublishStopped` for a source-backed
    /// stream whose bridge just went away.
    #[cfg(feature = "source")]
    pub(crate) fn emit_source_publish_stopped(&self, stream: &str, reason: SessionStopReason) {
        metrics::PUBLISH.dec();
        let _ = self.event_sender.send(Event::PublishStopped {
            stream: stream.to_string(),
            session: VIRTUAL_SOURCE_SESSION.to_string(),
            reason,
        });
    }

    /// Emit the virtual publisher's `PublishStarted` for a source-backed
    /// stream whose bridge just came up.
    #[cfg(feature = "source")]
    pub(crate) fn emit_source_publish_started(&self, stream: &str) {
        metrics::PUBLISH.inc();
        let _ = self.event_sender.send(Event::PublishStarted {
            stream: stream.to_string(),
            session: VIRTUAL_SOURCE_SESSION.to_string(),
        });
    }

    /// Supervisor translating subscriber lifecycle into on-demand source
    /// stops: `SubscribeStarted` cancels a pending stop, `SubscribeStopped`
    /// (with an empty subscriber set) arms the close-after timer.
    #[cfg(feature = "source")]
    fn spawn_on_demand_supervisor(&self) {
        let manager = self.clone();
        let mut events = self.event_sender.subscribe();
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    _ = cancel.cancelled() => return,
                    event = events.recv() => match event {
                        Ok(event) => event,
                        // Missed events can only delay a stop; the next
                        // subscribe transition re-evaluates the stream.
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                };
                match event {
                    Event::SubscribeStarted { stream, .. } => {
                        manager.cancel_on_demand_stop(&stream).await;
                    }
                    Event::SubscribeStopped { stream, .. } => {
                        manager.maybe_arm_on_demand_stop(&stream).await;
                    }
                    _ => {}
                }
            }
        });
    }

    /// Cancel a pending on-demand source stop for `stream`, if any.
    #[cfg(feature = "source")]
    async fn cancel_on_demand_stop(&self, stream: &str) {
        let handle = self.on_demand_stop_timers.lock().await.remove(stream);
        if let Some(handle) = handle {
            handle.abort();
        }
    }

    /// Arm the close-after timer if `stream` is an on-demand stream whose
    /// subscriber set just became empty. The timer re-checks under the same
    /// conditions before stopping the sources.
    #[cfg(feature = "source")]
    async fn maybe_arm_on_demand_stop(&self, stream: &str) {
        let Some(entry) = self.config.stream.streams.get(stream) else {
            return;
        };
        if !entry.on_demand || !self.source_manager.has_source(stream).await {
            return;
        }
        if !self.on_demand_stream_idle(stream).await {
            return;
        }

        let close_after = Duration::from_millis(entry.on_demand_close_after_ms);
        let manager = self.clone();
        let stream = stream.to_string();
        let handle = {
            let stream = stream.clone();
            tokio::spawn(async move {
                tokio::time::sleep(close_after).await;
                // Unregister BEFORE stopping: from here on this task is the
                // stopper, and a cancel must become a no-op instead of
                // aborting the stop halfway through (which would leave
                // stale virtual tracks and an unpaired PublishStarted
                // behind). Cancels during the sleep above still abort.
                manager.on_demand_stop_timers.lock().await.remove(&stream);
                // Re-check under the start/stop lock: a subscriber or RTSP
                // pull may have arrived while the timer was sleeping
                // without cancelling it (e.g. events dropped under
                // broadcast lag), and the stop must not interleave with an
                // in-flight start.
                let lock = manager.on_demand_lock(&stream).await;
                let _guard = lock.lock().await;
                if manager.on_demand_stream_idle(&stream).await {
                    info!(
                        "on-demand: stopping sources for stream {} (no subscribers for {:?})",
                        stream, close_after
                    );
                    if let Err(e) = manager
                        .stop_stream_source_locked(&stream, SessionStopReason::IdleTimeout)
                        .await
                    {
                        tracing::error!("on-demand: failed to stop source for {}: {:?}", stream, e);
                    }
                }
            })
        };

        let mut timers = self.on_demand_stop_timers.lock().await;
        // A newer timer replaces an older pending one for the same stream.
        if let Some(old) = timers.insert(stream, handle) {
            old.abort();
        }
    }

    /// `true` when nothing consumes the stream's media right now: no
    /// subscriber sessions (WHEP/cascade) and no registered virtual
    /// subscribers (static targets, RTSP pull clients).
    /// The recorder is intentionally not counted: it taps tracks internally
    /// and must not keep an on-demand source alive by itself.
    #[cfg(feature = "source")]
    async fn on_demand_stream_idle(&self, stream: &str) -> bool {
        if self
            .virtual_subscribers
            .read()
            .await
            .get(stream)
            .is_some_and(|v| !v.is_empty())
        {
            return false;
        }
        let stream_map = self.stream_map.read().await;
        match stream_map.get(stream) {
            Some(forward) => forward.has_no_subscribers().await,
            None => true,
        }
    }

    #[cfg(feature = "source")]
    pub async fn auto_start_sources(
        &self,
        stream_config: &crate::config::StreamConfig,
    ) -> Result<()> {
        let count: usize = stream_config
            .streams
            .values()
            .filter(|e| !e.on_demand)
            .map(|e| e.sources.len())
            .sum();
        if count == 0 {
            tracing::info!("No sources configured, skipping auto-start");
            return Ok(());
        }

        tracing::info!("Auto-starting {} sources", count);

        let mut starts = tokio::task::JoinSet::new();
        for (stream_id, entry) in &stream_config.streams {
            // On-demand sources start on the first subscriber instead.
            if entry.on_demand {
                continue;
            }
            let manager = self.clone();
            let stream_id = stream_id.clone();
            let entry = entry.clone();
            starts.spawn(async move {
                manager
                    .start_stream_sources(&stream_id, &entry, STARTUP_SOURCE_BUDGET)
                    .await;
            });
        }
        while let Some(result) = starts.join_next().await {
            if let Err(e) = result {
                tracing::error!("Source auto-start task failed: {e}");
            }
        }

        tracing::info!("Auto-start sources completed");
        Ok(())
    }

    #[cfg(feature = "source")]
    async fn start_single_source(
        &self,
        source: Box<dyn crate::stream::source::StreamSource>,
        stream_id: &str,
        budget: SourceStartBudget,
    ) {
        if let Err(e) = self
            .source_manager
            .add_source_with_retry(source, budget.capture_retry_timeout, self.cancel.clone())
            .await
        {
            tracing::error!("Failed to start source {}: {}", stream_id, e);
            return;
        }

        let codec_ready = self
            .wait_for_source_codec(stream_id, budget.codec_timeout)
            .await;

        if !codec_ready {
            tracing::warn!(
                "Codec not ready for source: {} after {:?}, continuing anyway",
                stream_id,
                budget.codec_timeout
            );
        }

        let forward = self.get_or_create_forward(stream_id).await;

        let mut retry_count = 0;

        loop {
            match self
                .source_manager
                .create_bridge(
                    stream_id,
                    forward.clone(),
                    budget.bridge_codec_wait,
                    budget.rtcp_wait,
                )
                .await
            {
                Ok(_) => {
                    tracing::info!("Successfully started source: {}", stream_id);
                    self.emit_source_publish_started(stream_id);
                    break;
                }
                Err(e) => {
                    retry_count += 1;
                    if retry_count >= budget.max_bridge_retries {
                        tracing::error!(
                            "Failed to create bridge for {} after {} retries: {}",
                            stream_id,
                            budget.max_bridge_retries,
                            e
                        );
                        if let Err(cleanup_err) = self
                            .stop_stream_source_locked(stream_id, SessionStopReason::PeerClosed)
                            .await
                        {
                            tracing::error!(
                                "Failed to clean up source {} after bridge creation failure: {:?}",
                                stream_id,
                                cleanup_err
                            );
                        }
                        break;
                    }

                    tracing::warn!(
                        "Failed to create bridge for {} (attempt {}/{}): {}, retrying...",
                        stream_id,
                        retry_count,
                        budget.max_bridge_retries,
                        e
                    );

                    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                }
            }
        }
    }

    #[cfg(feature = "source")]
    pub async fn get_or_create_forward_for_source(
        &self,
        stream_id: &str,
    ) -> crate::forward::PeerForward {
        self.get_or_create_forward(stream_id).await
    }

    #[cfg(feature = "source")]
    pub(crate) async fn get_or_create_forward(
        &self,
        stream_id: &str,
    ) -> crate::forward::PeerForward {
        // Fast path: forward already exists.
        {
            let stream_map = self.stream_map.read().await;
            if let Some(forward) = stream_map.get(stream_id) {
                return forward.clone();
            }
        }

        // Create the forward outside the write lock (via the shared
        // `build_forward` helper) so I/O in `init_stream_forward` does not
        // block unrelated stream operations.
        let forward = self.build_forward(stream_id);

        // Re-check under write lock in case a concurrent caller won the race.
        let existing = {
            let mut stream_map = self.stream_map.write().await;
            if let Some(existing) = stream_map.get(stream_id) {
                Some(existing.clone())
            } else {
                stream_map.insert(stream_id.to_string(), forward.clone());
                None
            }
        };
        if let Some(existing) = existing {
            let _ = forward.close().await;
            return existing;
        }

        self.register_stream_created(stream_id);
        tracing::info!("Created PeerForward for source: {}", stream_id);
        self.init_stream_forward(stream_id, &forward).await;
        forward
    }

    pub fn subscribe_event(&self) -> broadcast::Receiver<Event> {
        self.event_sender.subscribe()
    }

    /// Subscribe to the stats-tick version stream: bumped on every
    /// [`Manager::stats_tick`] sample, so snapshot consumers (SSE, net4mqtt)
    /// refresh live counters on the sampling cadence.
    #[cfg(feature = "net4mqtt")]
    pub(crate) fn subscribe_stats_version(&self) -> watch::Receiver<u64> {
        self.stats_version.subscribe()
    }

    #[cfg(any(
        feature = "rtsp",
        feature = "recorder",
        feature = "target-rtp",
        feature = "target-rtsp"
    ))]
    pub(crate) async fn get_forward(&self, stream: &str) -> Option<crate::forward::PeerForward> {
        let map = self.stream_map.read().await;
        map.get(stream).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use tokio::time::{Duration, timeout};

    fn config_with_streams(streams: HashMap<String, crate::config::StreamEntry>) -> Config {
        Config {
            stream: crate::config::StreamConfig { streams },
            ..Default::default()
        }
    }

    #[cfg(feature = "source")]
    fn source_config(url: &str) -> crate::config::SourceConfig {
        crate::config::SourceConfig {
            url: Some(url.to_string()),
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
        }
    }

    #[cfg(feature = "source")]
    #[tokio::test]
    async fn cable_only_source_does_not_wait_for_media() {
        let mut cfg = crate::config::Config::default();
        cfg.stream.streams.insert(
            "dc-only".into(),
            crate::config::StreamEntry {
                sources: vec![crate::config::SourceConfig {
                    cables: vec![crate::config::CableEndpoint {
                        label: "control".into(),
                        url: "udp://127.0.0.1:0".into(),
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let manager = Manager::new(cfg, CancellationToken::new()).await;
        manager.provision_streams().await;
        tokio::time::timeout(
            Duration::from_millis(250),
            manager.ensure_on_demand_source("dc-only"),
        )
        .await
        .expect("cable-only streams must not wait for a media bridge")
        .unwrap();
    }

    #[cfg(feature = "source")]
    #[test]
    fn whep_source_extends_on_demand_codec_budget() {
        let budget = SourceStartBudget {
            codec_timeout: Duration::from_secs(10),
            capture_retry_timeout: Some(Duration::ZERO),
            bridge_codec_wait: Duration::ZERO,
            rtcp_wait: Duration::ZERO,
            max_bridge_retries: 1,
        };

        assert_eq!(
            budget
                .for_source(&source_config("whep://edge/whep/cam"))
                .codec_timeout,
            WHEP_ON_DEMAND_CODEC_WAIT
        );
        assert_eq!(
            budget
                .for_source(&source_config("rtsp://edge/cam"))
                .codec_timeout,
            Duration::from_secs(10)
        );
        assert_eq!(
            budget
                .for_source(&source_config("file://cam.sdp"))
                .codec_timeout,
            Duration::from_secs(10)
        );

        let entry = crate::config::StreamEntry {
            sources: vec![
                source_config("rtsp://edge/cam"),
                source_config("wheps://edge/whep/cam"),
            ],
            ..Default::default()
        };
        assert_eq!(
            budget.for_entry(&entry).codec_timeout,
            WHEP_ON_DEMAND_CODEC_WAIT
        );
    }

    #[tokio::test]
    async fn concurrent_auto_create_emits_one_stream_created_event() {
        let cancel = CancellationToken::new();
        let manager = Manager::new(Config::default(), cancel).await;
        let mut events = manager.event_sender.subscribe();
        let stream = "race-auto-create";

        let (r1, r2, r3, r4, r5, r6, r7, r8) = tokio::join!(
            manager.get_or_create_forward_for_operation(stream, true),
            manager.get_or_create_forward_for_operation(stream, true),
            manager.get_or_create_forward_for_operation(stream, true),
            manager.get_or_create_forward_for_operation(stream, true),
            manager.get_or_create_forward_for_operation(stream, true),
            manager.get_or_create_forward_for_operation(stream, true),
            manager.get_or_create_forward_for_operation(stream, true),
            manager.get_or_create_forward_for_operation(stream, true),
        );
        let results = [r1, r2, r3, r4, r5, r6, r7, r8];

        assert!(results.iter().all(Option::is_some));

        let mut created_events = 0;
        while let Ok(Ok(event)) = timeout(Duration::from_millis(50), events.recv()).await {
            if let Event::StreamCreated { stream: s } = event
                && s == stream
            {
                created_events += 1;
            }
        }

        assert_eq!(created_events, 1);
    }

    #[tokio::test]
    async fn provisioned_streams_appear_in_info_at_startup() {
        let cancel = CancellationToken::new();
        let mut streams = HashMap::new();
        streams.insert(
            "static-cam".to_string(),
            crate::config::StreamEntry {
                on_demand: true,
                ..Default::default()
            },
        );
        streams.insert("plain".to_string(), crate::config::StreamEntry::default());
        let manager = Manager::new(config_with_streams(streams), cancel).await;

        manager.provision_streams().await;

        let infos = manager.info(vec![]).await;
        assert_eq!(infos.len(), 2);
        let static_cam = infos.iter().find(|s| s.id == "static-cam").unwrap();
        assert!(static_cam.provisioned);
        assert!(static_cam.on_demand);
        assert!(static_cam.publish.sessions.is_empty());
        assert!(static_cam.subscribe.sessions.is_empty());
        let plain = infos.iter().find(|s| s.id == "plain").unwrap();
        assert!(plain.provisioned);
        assert!(!plain.on_demand);

        // Dynamic streams are not flagged as provisioned.
        manager.stream_create("dynamic".to_string()).await.unwrap();
        let dynamic = manager.info(vec!["dynamic".to_string()]).await;
        assert_eq!(dynamic.len(), 1);
        assert!(!dynamic[0].provisioned);

        // Creating an existing stream is a conflict — provisioned ones too.
        assert!(
            manager
                .stream_create("static-cam".to_string())
                .await
                .is_err()
        );
        assert!(manager.stream_create("dynamic".to_string()).await.is_err());
    }

    /// Provisioned streams must survive both the orphan reaper and the
    /// subscribe-leave timeout; a dynamic stream with the same strategy is
    /// reclaimed as usual.
    #[tokio::test]
    async fn provisioned_stream_survives_reapers() {
        let cancel = CancellationToken::new();
        let mut streams = HashMap::new();
        streams.insert("prov".to_string(), crate::config::StreamEntry::default());
        let manager = Manager::new(config_with_streams(streams), cancel.clone()).await;
        manager.provision_streams().await;
        // A dynamic stream under the same default strategy (auto-create on)
        // becomes an orphan right away: no publisher, no subscribers.
        manager.stream_create("dyn".to_string()).await.unwrap();

        // ORPHAN_GRACE is 5s and the reaper ticks every 1s; wait long enough
        // for both paths to have had several chances to fire.
        tokio::time::sleep(Duration::from_millis(7000)).await;

        let ids: Vec<String> = manager
            .info(vec![])
            .await
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert!(
            ids.contains(&"prov".to_string()),
            "provisioned stream reaped"
        );
        assert!(!ids.contains(&"dyn".to_string()), "dynamic stream survived");

        cancel.cancel();
    }

    #[tokio::test]
    async fn provisioned_stream_cannot_be_deleted_but_teardown_resets_it() {
        let cancel = CancellationToken::new();
        let mut streams = HashMap::new();
        streams.insert("prov".to_string(), crate::config::StreamEntry::default());
        let manager = Manager::new(config_with_streams(streams), cancel).await;
        let mut events = manager.event_sender.subscribe();
        manager.provision_streams().await;

        // Drain the provisioning StreamCreated.
        let _ = timeout(Duration::from_millis(100), events.recv()).await;

        // The public delete path rejects provisioned streams outright.
        let err = manager.stream_delete("prov".to_string()).await;
        assert!(err.is_err(), "provisioned stream delete must be rejected");
        let infos = manager.info(vec!["prov".to_string()]).await;
        assert_eq!(infos.len(), 1, "provisioned stream disappeared");

        // The internal teardown path (RTSP re-ANNOUNCE, session cascades)
        // resets the stream to standby instead.
        manager.teardown_stream("prov").await.unwrap();
        let infos = manager.info(vec!["prov".to_string()]).await;
        assert_eq!(infos.len(), 1);
        assert!(infos[0].provisioned);
        assert!(infos[0].publish.sessions.is_empty());
        assert!(infos[0].subscribe.sessions.is_empty());

        // A StreamDeleted + StreamCreated pair was emitted (deleted first).
        let mut seen_deleted = false;
        let mut seen_created_after_delete = false;
        while let Ok(Ok(event)) = timeout(Duration::from_millis(100), events.recv()).await {
            match event {
                Event::StreamDeleted { stream, .. } if stream == "prov" => seen_deleted = true,
                Event::StreamCreated { stream } if stream == "prov" && seen_deleted => {
                    seen_created_after_delete = true;
                }
                _ => {}
            }
        }
        assert!(seen_deleted, "no StreamDeleted emitted");
        assert!(
            seen_created_after_delete,
            "no standby StreamCreated emitted"
        );
    }

    /// Virtual subscribers are listed in the API but owned by their
    /// consumer's supervisor: the session-delete path must reject them
    /// instead of desyncing the supervisor's bookkeeping.
    #[tokio::test]
    async fn virtual_subscriber_cannot_be_deleted_via_session_api() {
        let cancel = CancellationToken::new();
        let manager = Manager::new(Config::default(), cancel.clone()).await;
        manager.stream_create("cam".to_string()).await.unwrap();
        let stats = manager
            .add_virtual_subscriber("cam", "virtual-target-rtp-230.1.1.2:1720".to_string())
            .await;

        let err = manager
            .remove_stream_session(
                "cam".to_string(),
                "virtual-target-rtp-230.1.1.2:1720".to_string(),
            )
            .await;
        assert!(
            matches!(err, Err(AppError::BadRequest(_))),
            "deleting a virtual subscriber must be rejected: {err:?}"
        );
        // Still registered and visible.
        let infos = manager.info(vec!["cam".to_string()]).await;
        assert!(
            infos[0]
                .subscribe
                .sessions
                .iter()
                .any(|s| s.id == "virtual-target-rtp-230.1.1.2:1720")
        );

        manager
            .remove_virtual_subscriber("cam", "virtual-target-rtp-230.1.1.2:1720", &stats)
            .await;
        assert!(
            manager.info(vec!["cam".to_string()]).await[0]
                .subscribe
                .sessions
                .is_empty()
        );

        cancel.cancel();
    }

    #[cfg(feature = "source-sdp")]
    mod on_demand {
        use super::*;

        /// Write a minimal H264-over-RTP SDP to a temp file and return its
        /// path. Port 0 lets the OS assign the UDP receive ports.
        async fn write_test_sdp(name: &str) -> String {
            let path = std::env::temp_dir().join(format!(
                "live777-on-demand-{}-{}.sdp",
                name,
                std::process::id()
            ));
            let sdp = "v=0\r\n\
                       o=- 0 0 IN IP4 127.0.0.1\r\n\
                       s=test\r\n\
                       c=IN IP4 127.0.0.1\r\n\
                       t=0 0\r\n\
                       m=video 0 RTP/AVP 96\r\n\
                       a=rtpmap:96 H264/90000\r\n";
            tokio::fs::write(&path, sdp).await.unwrap();
            path.to_string_lossy().to_string()
        }

        fn on_demand_config(sdp_path: &str) -> Config {
            let mut streams = HashMap::new();
            streams.insert(
                "od".to_string(),
                crate::config::StreamEntry {
                    sources: vec![crate::config::SourceConfig {
                        url: Some(format!("file://{}", sdp_path)),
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
                    on_demand_close_after_ms: 200,
                    on_demand_start_timeout_ms: 3000,
                    ..Default::default()
                },
            );
            config_with_streams(streams)
        }

        #[tokio::test]
        async fn sources_start_and_stop_with_subscribers() {
            let sdp_path = write_test_sdp("cycle").await;
            let cancel = CancellationToken::new();
            let manager = Manager::new(on_demand_config(&sdp_path), cancel.clone()).await;
            let mut events = manager.event_sender.subscribe();
            manager.provision_streams().await;

            // Standby: listed, provisioned, but no source running.
            assert!(!manager.source_manager.has_source("od").await);
            let infos = manager.info(vec!["od".to_string()]).await;
            assert_eq!(infos.len(), 1);
            assert!(infos[0].on_demand);
            assert!(infos[0].publish.sessions.is_empty());

            // First subscriber arrives -> source starts, virtual publisher appears.
            manager.ensure_on_demand_source("od").await.unwrap();
            assert!(manager.source_manager.has_source("od").await);
            let infos = manager.info(vec!["od".to_string()]).await;
            assert!(
                infos[0]
                    .publish
                    .sessions
                    .iter()
                    .any(|s| s.id == "virtual-source"),
                "no virtual publisher after start: {:?}",
                infos[0].publish.sessions
            );

            let started = timeout(Duration::from_secs(1), async {
                loop {
                    match events.recv().await {
                        Ok(Event::PublishStarted { stream, session })
                            if stream == "od" && session == "virtual-source" =>
                        {
                            break;
                        }
                        Ok(_) => continue,
                        Err(e) => panic!("event bus error: {e}"),
                    }
                }
            })
            .await;
            assert!(started.is_ok(), "no virtual PublishStarted emitted");

            // Last subscriber leaves -> close_after (200ms) -> source stops.
            let _ = manager
                .event_sender
                .send(Event::SubscribeStopped {
                    stream: "od".to_string(),
                    session: "some-viewer".to_string(),
                    reason: crate::event::SessionStopReason::PeerClosed,
                })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert!(
                !manager.source_manager.has_source("od").await,
                "on-demand source did not stop after close_after"
            );
            let infos = manager.info(vec!["od".to_string()]).await;
            assert!(
                infos[0].publish.sessions.is_empty(),
                "stale virtual publisher after stop"
            );

            let stopped = timeout(Duration::from_secs(1), async {
                loop {
                    match events.recv().await {
                        Ok(Event::PublishStopped {
                            stream, session, ..
                        }) if stream == "od" && session == "virtual-source" => {
                            break;
                        }
                        Ok(_) => continue,
                        Err(e) => panic!("event bus error: {e}"),
                    }
                }
            })
            .await;
            assert!(stopped.is_ok(), "no virtual PublishStopped emitted");

            cancel.cancel();
            let _ = std::fs::remove_file(&sdp_path);
        }

        #[tokio::test]
        async fn new_subscriber_cancels_pending_stop() {
            let sdp_path = write_test_sdp("cancel").await;
            let cancel = CancellationToken::new();
            let manager = Manager::new(on_demand_config(&sdp_path), cancel.clone()).await;
            manager.provision_streams().await;
            manager.ensure_on_demand_source("od").await.unwrap();
            assert!(manager.source_manager.has_source("od").await);

            // Viewer leaves, then returns before close_after elapses.
            let _ = manager
                .event_sender
                .send(Event::SubscribeStopped {
                    stream: "od".to_string(),
                    session: "viewer-1".to_string(),
                    reason: crate::event::SessionStopReason::PeerClosed,
                })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = manager
                .event_sender
                .send(Event::SubscribeStarted {
                    stream: "od".to_string(),
                    session: "viewer-2".to_string(),
                })
                .unwrap();

            // Well past close_after: the stop timer must have been cancelled.
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(
                manager.source_manager.has_source("od").await,
                "on-demand source stopped despite the new subscriber"
            );

            manager
                .stop_stream_source("od", crate::event::SessionStopReason::PeerClosed)
                .await
                .unwrap();
            cancel.cancel();
            let _ = std::fs::remove_file(&sdp_path);
        }

        /// Regression for live777#481: a static target taps the track
        /// broadcast directly (no subscribe session), so without
        /// virtual-subscriber accounting the idle check stops the on-demand
        /// sources every close_after and the target supervisor kicks them
        /// back up — a permanent flap. While a virtual subscriber is
        /// registered the sources must survive subscriber-less periods; its
        /// removal re-arms the close-after timer.
        #[tokio::test]
        async fn virtual_subscriber_keeps_sources_alive_until_detach() {
            let sdp_path = write_test_sdp("virtual-sub").await;
            let cancel = CancellationToken::new();
            let manager = Manager::new(on_demand_config(&sdp_path), cancel.clone()).await;
            let mut events = manager.event_sender.subscribe();
            manager.provision_streams().await;

            // A target supervisor registers at startup, then kicks the
            // sources (its standing demand).
            let virtual_id = "virtual-target-rtp-230.1.1.2:1720".to_string();
            let virtual_stats = manager
                .add_virtual_subscriber("od", virtual_id.clone())
                .await;
            manager.ensure_on_demand_source("od").await.unwrap();
            assert!(manager.source_manager.has_source("od").await);

            // The registration is visible in the API as a synthesized
            // subscribe session, and its lifecycle rides the event bus.
            let infos = manager.info(vec!["od".to_string()]).await;
            let session = infos[0]
                .subscribe
                .sessions
                .iter()
                .find(|s| s.id == virtual_id)
                .expect("virtual subscriber must be listed in subscribe.sessions");
            assert_eq!(session.leave_at, 0);
            let started = timeout(Duration::from_secs(1), async {
                loop {
                    match events.recv().await {
                        Ok(Event::SubscribeStarted { stream, session })
                            if stream == "od" && session == virtual_id =>
                        {
                            break;
                        }
                        Ok(_) => continue,
                        Err(e) => panic!("event bus error: {e}"),
                    }
                }
            })
            .await;
            assert!(
                started.is_ok(),
                "no SubscribeStarted for the virtual subscriber"
            );

            // The last viewer leaves: with the virtual subscriber present
            // the close-after timer must not stop the sources.
            let _ = manager
                .event_sender
                .send(Event::SubscribeStopped {
                    stream: "od".to_string(),
                    session: "some-viewer".to_string(),
                    reason: crate::event::SessionStopReason::PeerClosed,
                })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert!(
                manager.source_manager.has_source("od").await,
                "on-demand source stopped while a virtual subscriber was registered"
            );

            // The consumer goes away: the close-after timer is re-armed and
            // stops the now-idle sources.
            manager
                .remove_virtual_subscriber("od", &virtual_id, &virtual_stats)
                .await;
            let infos = manager.info(vec!["od".to_string()]).await;
            assert!(
                !infos[0]
                    .subscribe
                    .sessions
                    .iter()
                    .any(|s| s.id == virtual_id),
                "virtual subscriber lingered in the API after removal"
            );
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert!(
                !manager.source_manager.has_source("od").await,
                "on-demand source kept running after the last virtual subscriber left"
            );

            // Removal is idempotent.
            manager
                .remove_virtual_subscriber("od", &virtual_id, &virtual_stats)
                .await;

            cancel.cancel();
            let _ = std::fs::remove_file(&sdp_path);
        }

        /// A consumer that cancels the pending stop but never materializes
        /// (a cascade push retrying an unreachable downstream, a failed
        /// WHEP handshake) must not leave the sources running forever: the
        /// ensure early-return re-arms the close-after timer.
        #[tokio::test]
        async fn ensure_with_running_source_rearms_stop_timer() {
            let sdp_path = write_test_sdp("rearm").await;
            let cancel = CancellationToken::new();
            let manager = Manager::new(on_demand_config(&sdp_path), cancel.clone()).await;
            manager.provision_streams().await;

            manager.ensure_on_demand_source("od").await.unwrap();
            assert!(manager.source_manager.has_source("od").await);

            // Simulate the consumer-less ensure: cancel the pending
            // safety-net stop (as ensure does on entry) with no
            // SubscribeStarted ever following.
            manager.cancel_on_demand_stop("od").await;

            // The bridge is already up: the early return must re-arm the
            // stop instead of leaving the sources running forever.
            manager.ensure_on_demand_source("od").await.unwrap();

            // Well past close_after (200ms): the sources must have stopped.
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert!(
                !manager.source_manager.has_source("od").await,
                "on-demand source kept running after a consumer-less ensure"
            );

            cancel.cancel();
            let _ = std::fs::remove_file(&sdp_path);
        }

        #[tokio::test]
        async fn ensure_fails_and_cleans_up_when_source_never_ready() {
            // An SDP file that doesn't exist yet: source creation fails, so
            // the ensure must error out instead of letting the subscriber
            // hang — and clean up inline so a later ensure gets a fresh
            // retry instead of finding a zombie.
            let sdp_path = std::env::temp_dir().join(format!(
                "live777-on-demand-retry-{}.sdp",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&sdp_path);
            let cancel = CancellationToken::new();
            let mut streams = HashMap::new();
            streams.insert(
                "od".to_string(),
                crate::config::StreamEntry {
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
                    on_demand_close_after_ms: 100,
                    on_demand_start_timeout_ms: 100,
                    ..Default::default()
                },
            );
            let manager = Manager::new(config_with_streams(streams), cancel.clone()).await;
            manager.provision_streams().await;

            let result = manager.ensure_on_demand_source("od").await;
            assert!(result.is_err(), "ensure must fail for a dead source");
            assert!(
                !manager.source_manager.has_source("od").await,
                "failed source must not linger"
            );

            // The file appears: the next ensure retries cleanly and brings
            // the bridge (and with it the answer-ready tracks) up.
            let sdp = "v=0\r\n\
                       o=- 0 0 IN IP4 127.0.0.1\r\n\
                       s=test\r\n\
                       c=IN IP4 127.0.0.1\r\n\
                       t=0 0\r\n\
                       m=video 0 RTP/AVP 96\r\n\
                       a=rtpmap:96 H264/90000\r\n";
            tokio::fs::write(&sdp_path, sdp).await.unwrap();
            manager.ensure_on_demand_source("od").await.unwrap();
            assert!(
                manager.source_manager.has_bridge("od").await,
                "retry after the file appeared must bring the bridge up"
            );

            manager
                .stop_stream_source("od", crate::event::SessionStopReason::PeerClosed)
                .await
                .unwrap();
            cancel.cancel();
            let _ = std::fs::remove_file(&sdp_path);
        }

        /// A source whose codec never becomes ready: stands in for the
        /// zombie a failed start would leave behind.
        struct NeverReadySource {
            id: String,
            stopped: Arc<std::sync::atomic::AtomicBool>,
            rtp_tx: broadcast::Sender<crate::stream::source::MediaPacket>,
            state_tx: broadcast::Sender<crate::stream::source::StateChangeEvent>,
        }

        #[async_trait::async_trait]
        impl crate::stream::source::StreamSource for NeverReadySource {
            fn stream_id(&self) -> &str {
                &self.id
            }

            fn state(&self) -> crate::stream::source::StreamSourceState {
                crate::stream::source::StreamSourceState::Connected
            }

            async fn start(&mut self) -> anyhow::Result<()> {
                Ok(())
            }

            async fn stop(&mut self) -> anyhow::Result<()> {
                self.stopped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }

            fn subscribe_rtp(&self) -> broadcast::Receiver<crate::stream::source::MediaPacket> {
                self.rtp_tx.subscribe()
            }

            fn subscribe_state(
                &self,
            ) -> broadcast::Receiver<crate::stream::source::StateChangeEvent> {
                self.state_tx.subscribe()
            }
        }

        #[tokio::test]
        async fn start_single_source_cleans_up_when_bridge_creation_fails() {
            let cancel = CancellationToken::new();
            let manager = Manager::new(Config::default(), cancel.clone()).await;
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (rtp_tx, _) = broadcast::channel(1);
            let (state_tx, _) = broadcast::channel(1);

            manager
                .start_single_source(
                    Box::new(NeverReadySource {
                        id: "dead".to_string(),
                        stopped: stopped.clone(),
                        rtp_tx,
                        state_tx,
                    }),
                    "dead",
                    SourceStartBudget {
                        codec_timeout: Duration::from_millis(10),
                        capture_retry_timeout: Some(Duration::ZERO),
                        bridge_codec_wait: Duration::ZERO,
                        rtcp_wait: Duration::ZERO,
                        max_bridge_retries: 1,
                    },
                )
                .await;

            assert!(
                stopped.load(std::sync::atomic::Ordering::SeqCst),
                "failed source was not stopped"
            );
            assert!(
                !manager.source_manager.has_source("dead").await,
                "failed source must not remain registered"
            );
            assert!(
                !manager.source_manager.has_bridge("dead").await,
                "failed bridge must not remain registered"
            );

            cancel.cancel();
        }

        #[tokio::test]
        async fn ensure_replaces_zombie_source_and_retries() {
            let sdp_path = write_test_sdp("zombie").await;
            let cancel = CancellationToken::new();
            let manager = Manager::new(on_demand_config(&sdp_path), cancel.clone()).await;
            manager.provision_streams().await;

            // Simulate the leftover of a failed start: a source that exists
            // but has no bridge (its codec never became ready). An ensure
            // that mistook source existence for readiness would return a
            // track-less Ok here.
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (rtp_tx, _) = broadcast::channel(1);
            let (state_tx, _) = broadcast::channel(1);
            manager
                .source_manager
                .add_source(Box::new(NeverReadySource {
                    id: "od".to_string(),
                    stopped: stopped.clone(),
                    rtp_tx,
                    state_tx,
                }))
                .await
                .unwrap();
            assert!(manager.source_manager.has_source("od").await);
            assert!(!manager.source_manager.has_bridge("od").await);

            manager.ensure_on_demand_source("od").await.unwrap();
            assert!(
                stopped.load(std::sync::atomic::Ordering::SeqCst),
                "zombie source was not stopped"
            );
            assert!(
                manager.source_manager.has_bridge("od").await,
                "configured source was not started after zombie cleanup"
            );

            manager
                .stop_stream_source("od", crate::event::SessionStopReason::PeerClosed)
                .await
                .unwrap();
            cancel.cancel();
            let _ = std::fs::remove_file(&sdp_path);
        }

        #[tokio::test]
        async fn publish_rejected_while_source_is_running() {
            let sdp_path = write_test_sdp("publish-guard").await;
            let cancel = CancellationToken::new();
            let manager = Manager::new(on_demand_config(&sdp_path), cancel.clone()).await;
            manager.provision_streams().await;
            manager.ensure_on_demand_source("od").await.unwrap();
            assert!(manager.source_manager.has_bridge("od").await);

            // A WHIP publisher attaching to a stream whose configured source
            // is actively feeding tracks would mix both publishers' tracks
            // into every subscriber — reject instead.
            let offer = RTCSessionDescription::offer(
                "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=test\r\nt=0 0\r\n".to_string(),
            )
            .unwrap();
            let err = manager
                .publish_with_owner("od".to_string(), offer, None)
                .await;
            assert!(
                matches!(err, Err(AppError::StreamSourceActive(_))),
                "publish onto a source-active stream must be a source-active conflict: {err:?}"
            );

            manager
                .stop_stream_source("od", crate::event::SessionStopReason::PeerClosed)
                .await
                .unwrap();
            cancel.cancel();
            let _ = std::fs::remove_file(&sdp_path);
        }
    }

    /// A failed direct send is classified by cause: only a closed channel
    /// is terminal (404, registry eviction); a connecting channel is a
    /// retryable 409 and an oversized payload a 400 — neither may evict.
    #[test]
    fn cable_send_error_classification() {
        use webrtc::error::Error;
        assert!(matches!(
            Manager::cable_send_error("s", "l", &Error::ErrDataChannelClosed),
            AppError::SessionNotFound(_)
        ));
        assert!(matches!(
            Manager::cable_send_error("s", "l", &Error::ErrDataChannelNotOpen),
            AppError::Conflict(_)
        ));
        assert!(matches!(
            Manager::cable_send_error("s", "l", &Error::ErrOutboundPacketTooLarge),
            AppError::BadRequest(_)
        ));
        assert!(matches!(
            Manager::cable_send_error("s", "l", &Error::ErrClosedPipe),
            AppError::InternalServerError(_)
        ));
    }

    #[tokio::test]
    async fn slow_sse_consumer_coalesces_event_burst_to_latest_snapshot() {
        let cancel = CancellationToken::new();
        let manager = Manager::new(Config::default(), cancel.clone()).await;
        let mut snapshots = manager.sse_handler(vec![]).await.unwrap();

        let initial = timeout(Duration::from_secs(5), snapshots.recv())
            .await
            .expect("initial snapshot timed out")
            .expect("sse channel closed early");
        assert!(initial.is_empty());

        for index in 0..80 {
            manager
                .stream_create(format!("burst-{index:03}"))
                .await
                .unwrap();
        }

        let mut latest_seen = false;
        for _ in 0..3 {
            let snapshot = timeout(Duration::from_secs(5), snapshots.recv())
                .await
                .expect("coalesced snapshot timed out")
                .expect("sse channel closed early");
            if snapshot.len() == 80 {
                latest_seen = true;
                break;
            }
        }
        assert!(
            latest_seen,
            "slow SSE consumer did not coalesce burst to latest 80-stream snapshot"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn sse_handler_exits_promptly_on_cancel_when_consumer_stalled() {
        let cancel = CancellationToken::new();
        let manager = Manager::new(Config::default(), cancel.clone()).await;
        let mut snapshots = manager.sse_handler(vec![]).await.unwrap();

        // Leave the initial snapshot unread in the channel(1) buffer and
        // trigger a lifecycle event so the producer waits on send.reserve().
        manager.stream_create("stalled".to_string()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        cancel.cancel();

        let first = timeout(Duration::from_secs(1), snapshots.recv())
            .await
            .expect("initial snapshot timed out");
        assert!(first.is_some());
        let closed = timeout(Duration::from_secs(1), snapshots.recv())
            .await
            .expect("sse_handler stalled on cancel");
        assert!(closed.is_none());
    }
}
