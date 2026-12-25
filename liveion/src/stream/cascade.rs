use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Weak};
use std::time::Duration;

use libwish::Client;
use tokio::sync::watch;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};
use webrtc::peer_connection::{RTCPeerConnectionState, RTCSessionDescription};

use crate::AppError;
use crate::forward::DeadSessionOutcome;
use crate::forward::PeerForward;
use crate::forward::message::CascadeInfo;
use crate::result::Result;
use crate::stream::manager::Manager;

const TRACK_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const SECONDARY_TRACK_GRACE: Duration = Duration::from_secs(1);
const CANCELLED_WISH_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_DELETE_TIMEOUT: Duration = Duration::from_secs(2);

/// Normalize an optional cascade credential into an `Authorization: Bearer <token>`
/// header map.
///
/// Accepts either a raw Bearer token (from `parse_whip_url`, `liveman`, or
/// `POST /api/cascade/{stream}`) or a legacy pre-prefixed `"Bearer <token>"`
/// value without doubling the scheme. An omitted or empty string (`""`)
/// produces `Ok(None)` so unauthenticated callers send no `Authorization`
/// header and do not clobber userinfo tokens in `whep(s)://` / `whip(s)://` URLs.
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

/// Normalize a cascade endpoint URL for lock keys and idempotency matching.
///
/// Maps `whip(s)://`/`whep(s)://` onto `http(s)://` before calling
/// `libwish::redact_url` so WHATWG URL parsing lowercases hosts and strips
/// default ports (`:80`/`:443`) while removing userinfo credentials.
pub(crate) fn canonical_cascade_endpoint(raw: &str) -> String {
    let normalized = match raw.split_once("://") {
        Some((scheme, rest))
            if scheme.eq_ignore_ascii_case("whip") || scheme.eq_ignore_ascii_case("whep") =>
        {
            format!("http://{rest}")
        }
        Some((scheme, rest))
            if scheme.eq_ignore_ascii_case("whips") || scheme.eq_ignore_ascii_case("wheps") =>
        {
            format!("https://{rest}")
        }
        _ => raw.to_string(),
    };
    libwish::redact_url(&normalized)
}

type CascadeLockMap<K> = Arc<std::sync::Mutex<HashMap<K, Weak<AsyncMutex<()>>>>>;

fn prune_lock_entry<K: Eq + Hash>(map: &CascadeLockMap<K>, key: &K) {
    let mut guard = map.lock().expect("cascade lock map poisoned");
    if guard.get(key).is_some_and(|weak| weak.strong_count() == 0) {
        guard.remove(key);
    }
}

struct PendingLockSlot<K: Eq + Hash + Clone> {
    key: K,
    map: CascadeLockMap<K>,
    mutex: Option<Arc<AsyncMutex<()>>>,
}

impl<K: Eq + Hash + Clone> PendingLockSlot<K> {
    fn acquire(map: &CascadeLockMap<K>, key: K) -> Self {
        let mutex = {
            let mut guard = map.lock().expect("cascade lock map poisoned");
            if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
                existing
            } else {
                let fresh = Arc::new(AsyncMutex::new(()));
                guard.insert(key.clone(), Arc::downgrade(&fresh));
                fresh
            }
        };
        Self {
            key,
            map: map.clone(),
            mutex: Some(mutex),
        }
    }

    async fn lock_owned(mut self) -> CascadeOwnedLockGuard<K> {
        let mutex = self
            .mutex
            .clone()
            .expect("pending cascade lock slot active until acquired");
        let guard = mutex.lock_owned().await;
        // Release the slot's own Arc while `guard` keeps strong_count >= 1, so
        // `Drop` on `self` leaves the live entry in place and only a cancelled
        // waiter prunes it.
        self.mutex.take();
        CascadeOwnedLockGuard {
            key: self.key.clone(),
            map: self.map.clone(),
            guard: Some(guard),
        }
    }
}

impl<K: Eq + Hash + Clone> Drop for PendingLockSlot<K> {
    fn drop(&mut self) {
        if self.mutex.take().is_some() {
            prune_lock_entry(&self.map, &self.key);
        }
    }
}

/// Owned RAII guard for a per-link cascade mutex.
///
/// Can be moved into a detached orphan-cleanup task so subsequent requests for
/// the same key wait for a cancelled `201 -> DELETE` sequence to finish before
/// issuing a new `POST`. Prunes the map entry once the last waiter drops.
struct CascadeOwnedLockGuard<K: Eq + Hash + Clone> {
    key: K,
    map: CascadeLockMap<K>,
    guard: Option<OwnedMutexGuard<()>>,
}

impl<K: Eq + Hash + Clone> Drop for CascadeOwnedLockGuard<K> {
    fn drop(&mut self) {
        self.guard.take();
        prune_lock_entry(&self.map, &self.key);
    }
}

/// RAII holder pairing an unregistered remote cascade session with the
/// per-link lock guard.
///
/// Any early return after `Client::wish` completes (failed `wish` response
/// parsing, failed local commit, or an epoch closed concurrently before
/// `try_register_link`) drops this value and spawns a bounded, shutdown-aware
/// remote `DELETE` while keeping the lock held so fast retries cannot race
/// orphan cleanup. Disarmed only when `try_register_link` transfers ownership
/// into the epoch.
struct PendingRemoteSession<K: Eq + Hash + Clone + Send + 'static> {
    client: Option<Client>,
    lock_guard: Option<CascadeOwnedLockGuard<K>>,
    shutdown_cancel: CancellationToken,
}

impl<K: Eq + Hash + Clone + Send + 'static> PendingRemoteSession<K> {
    fn new(
        client: Client,
        lock_guard: CascadeOwnedLockGuard<K>,
        shutdown_cancel: CancellationToken,
    ) -> Self {
        Self {
            client: Some(client),
            lock_guard: Some(lock_guard),
            shutdown_cancel,
        }
    }

    fn session_url(&self) -> Option<String> {
        self.client.as_ref().and_then(|c| c.session_url.clone())
    }

    fn take(&mut self) -> (Client, CascadeOwnedLockGuard<K>) {
        (
            self.client.take().expect("pending remote client present"),
            self.lock_guard
                .take()
                .expect("pending cascade lock guard present"),
        )
    }
}

impl<K: Eq + Hash + Clone + Send + 'static> Drop for PendingRemoteSession<K> {
    fn drop(&mut self) {
        if let (Some(client), Some(lock_guard)) = (self.client.take(), self.lock_guard.take()) {
            spawn_orphan_delete_with_lock(client, lock_guard, self.shutdown_cancel.clone());
        }
    }
}

#[derive(Clone)]
struct ActiveCascadeLink {
    session_id: String,
    canonical_endpoint: String,
    session_cancel: CancellationToken,
    state_rx: watch::Receiver<RTCPeerConnectionState>,
}

impl ActiveCascadeLink {
    fn is_healthy(&self) -> bool {
        !self.session_cancel.is_cancelled()
            && !matches!(
                *self.state_rx.borrow(),
                RTCPeerConnectionState::Disconnected
                    | RTCPeerConnectionState::Failed
                    | RTCPeerConnectionState::Closed
            )
    }
}

struct EpochState {
    closed: bool,
    pull: Option<ActiveCascadeLink>,
    pushes: HashMap<String, ActiveCascadeLink>,
    remote_clients: HashMap<String, Client>,
}

enum LinkLookup {
    Healthy(String),
    Dead {
        session_id: String,
        same_endpoint: bool,
    },
    Conflict,
    None,
}

enum ExistingLink {
    Healthy(String),
    Conflict,
    Vacant,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum CascadeLockKey {
    Pull {
        stream: String,
    },
    Push {
        stream: String,
        canonical_dst: String,
    },
}

enum CascadeLinkKind {
    Pull,
    Push(String),
}

/// Per-forward cascade lifecycle epoch.
///
/// Bound to a specific `PeerForward` epoch ID so a provisioned-stream reset
/// cancels in-flight handshakes and deletes remote resources for the old
/// forward without affecting the freshly created replacement.
pub(crate) struct StreamCascadeEpoch {
    epoch_id: u64,
    cancel: CancellationToken,
    state: std::sync::Mutex<EpochState>,
}

impl StreamCascadeEpoch {
    fn new(epoch_id: u64, parent_cancel: &CancellationToken) -> Self {
        Self {
            epoch_id,
            cancel: parent_cancel.child_token(),
            state: std::sync::Mutex::new(EpochState {
                closed: false,
                pull: None,
                pushes: HashMap::new(),
                remote_clients: HashMap::new(),
            }),
        }
    }

    fn new_closed(epoch_id: u64, parent_cancel: &CancellationToken) -> Self {
        let cancel = parent_cancel.child_token();
        cancel.cancel();
        Self {
            epoch_id,
            cancel,
            state: std::sync::Mutex::new(EpochState {
                closed: true,
                pull: None,
                pushes: HashMap::new(),
                remote_clients: HashMap::new(),
            }),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn inspect_link(&self, kind: &CascadeLinkKind, canonical_endpoint: &str) -> LinkLookup {
        let state = self.state.lock().expect("cascade epoch state poisoned");
        match kind {
            CascadeLinkKind::Pull => match state.pull.as_ref() {
                None => LinkLookup::None,
                Some(link) if !link.is_healthy() => LinkLookup::Dead {
                    session_id: link.session_id.clone(),
                    same_endpoint: link.canonical_endpoint == canonical_endpoint,
                },
                Some(link) if link.canonical_endpoint == canonical_endpoint => {
                    LinkLookup::Healthy(link.session_id.clone())
                }
                Some(_) => LinkLookup::Conflict,
            },
            CascadeLinkKind::Push(canonical_dst) => match state.pushes.get(canonical_dst) {
                None => LinkLookup::None,
                Some(link) if link.is_healthy() => LinkLookup::Healthy(link.session_id.clone()),
                Some(link) => LinkLookup::Dead {
                    session_id: link.session_id.clone(),
                    same_endpoint: true,
                },
            },
        }
    }

    fn try_register_link<K>(
        self: &Arc<Self>,
        kind: CascadeLinkKind,
        link: ActiveCascadeLink,
        pending: &mut PendingRemoteSession<K>,
    ) -> Option<CascadeOwnedLockGuard<K>>
    where
        K: Eq + Hash + Clone + Send + 'static,
    {
        let session_id = link.session_id.clone();
        let session_cancel = link.session_cancel.clone();
        let lock_guard = {
            let mut state = self.state.lock().expect("cascade epoch state poisoned");
            if state.closed {
                return None;
            }
            let (client, lock_guard) = pending.take();
            match &kind {
                CascadeLinkKind::Pull => {
                    state.pull = Some(link);
                }
                CascadeLinkKind::Push(canonical_dst) => {
                    state.pushes.insert(canonical_dst.clone(), link);
                }
            }
            if client.session_url.is_some() {
                state.remote_clients.insert(session_id.clone(), client);
            }
            lock_guard
        };
        spawn_session_cleanup_watcher(self.clone(), session_id, kind, session_cancel);
        Some(lock_guard)
    }

    fn close_and_take_clients(&self) -> Vec<Client> {
        let clients = {
            let mut state = self.state.lock().expect("cascade epoch state poisoned");
            state.closed = true;
            state.pull = None;
            state.pushes.clear();
            std::mem::take(&mut state.remote_clients)
        };
        self.cancel.cancel();
        clients
            .into_values()
            .filter(|c| c.session_url.is_some())
            .collect()
    }
}

async fn resolve_existing_link(
    epoch: &StreamCascadeEpoch,
    forward: &PeerForward,
    kind: &CascadeLinkKind,
    canonical_endpoint: &str,
) -> ExistingLink {
    match epoch.inspect_link(kind, canonical_endpoint) {
        LinkLookup::Healthy(id) => ExistingLink::Healthy(id),
        LinkLookup::Conflict => ExistingLink::Conflict,
        LinkLookup::None => ExistingLink::Vacant,
        LinkLookup::Dead {
            session_id,
            same_endpoint,
        } => {
            let outcome = match kind {
                CascadeLinkKind::Pull => forward.evict_dead_publish_session(&session_id).await,
                CascadeLinkKind::Push(_) => forward.evict_dead_subscribe_session(&session_id).await,
            };
            match outcome {
                DeadSessionOutcome::Evicted | DeadSessionOutcome::Absent => ExistingLink::Vacant,
                DeadSessionOutcome::StillHealthy if same_endpoint => {
                    ExistingLink::Healthy(session_id)
                }
                DeadSessionOutcome::StillHealthy => ExistingLink::Conflict,
            }
        }
    }
}

fn spawn_session_cleanup_watcher(
    epoch: Arc<StreamCascadeEpoch>,
    session_id: String,
    kind: CascadeLinkKind,
    session_cancel: CancellationToken,
) {
    tokio::spawn(async move {
        tokio::select! {
            _ = session_cancel.cancelled() => {}
            _ = epoch.cancel.cancelled() => {}
        }
        let client = {
            let mut state = epoch.state.lock().expect("cascade epoch state poisoned");
            match &kind {
                CascadeLinkKind::Pull => {
                    if state
                        .pull
                        .as_ref()
                        .is_some_and(|link| link.session_id == session_id)
                    {
                        state.pull = None;
                    }
                }
                CascadeLinkKind::Push(canonical_dst) => {
                    if state
                        .pushes
                        .get(canonical_dst)
                        .is_some_and(|link| link.session_id == session_id)
                    {
                        state.pushes.remove(canonical_dst);
                    }
                }
            }
            state.remote_clients.remove(&session_id)
        };
        if let Some(client) = client
            && client.session_url.is_some()
            && let Err(err) = client.remove_resource().await
        {
            debug!("cascade remote session DELETE failed: {err}");
        }
    });
}

async fn delete_orphan_session<K>(
    client: Client,
    lock_guard: CascadeOwnedLockGuard<K>,
    shutdown_cancel: CancellationToken,
) where
    K: Eq + Hash + Clone + Send + 'static,
{
    let _lock_guard = lock_guard;
    tokio::select! {
        _ = shutdown_cancel.cancelled() => {}
        res = tokio::time::timeout(CANCELLED_WISH_DRAIN_TIMEOUT, client.remove_resource()) => {
            if let Ok(Err(err)) = res {
                debug!("cascade remote orphan DELETE failed: {err}");
            }
        }
    }
}

fn spawn_orphan_delete_with_lock<K>(
    client: Client,
    lock_guard: CascadeOwnedLockGuard<K>,
    shutdown_cancel: CancellationToken,
) where
    K: Eq + Hash + Clone + Send + 'static,
{
    if client.session_url.is_none() || shutdown_cancel.is_cancelled() {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(delete_orphan_session(client, lock_guard, shutdown_cancel));
    }
}

fn spawn_remove_resource(client: Client) {
    if client.session_url.is_none() {
        return;
    }
    tokio::spawn(async move {
        if let Err(err) = client.remove_resource().await {
            debug!("cascade remote orphan DELETE failed: {err}");
        }
    });
}

struct EpochRegistry {
    shutting_down: bool,
    epochs: HashMap<String, Arc<StreamCascadeEpoch>>,
}

struct CascadeManagerInner {
    shutdown_cancel: CancellationToken,
    registry: std::sync::Mutex<EpochRegistry>,
    locks: CascadeLockMap<CascadeLockKey>,
}

/// Stream-manager-level owner of outbound WHIP/WHEP cascade lifecycle.
///
/// Centralizes single-flight locking, active-link idempotency, structured
/// `CancellationToken` epochs bound to each `PeerForward`, and symmetric
/// remote HTTP `DELETE` cleanup for both pull and push sessions.
#[derive(Clone)]
pub(crate) struct CascadeManager {
    inner: Arc<CascadeManagerInner>,
}

impl CascadeManager {
    pub(crate) fn new(root_cancel: CancellationToken) -> Self {
        Self {
            inner: Arc::new(CascadeManagerInner {
                shutdown_cancel: root_cancel.child_token(),
                registry: std::sync::Mutex::new(EpochRegistry {
                    shutting_down: false,
                    epochs: HashMap::new(),
                }),
                locks: Default::default(),
            }),
        }
    }

    /// Return the active cascade epoch for `(stream, epoch_id)`, creating one
    /// if absent and closing any stale epoch from a previous forward.
    pub(crate) fn ensure_epoch(&self, stream: &str, epoch_id: u64) -> Arc<StreamCascadeEpoch> {
        let (epoch, stale) = {
            let mut registry = self.inner.registry.lock().expect("cascade epochs poisoned");
            if registry.shutting_down || self.inner.shutdown_cancel.is_cancelled() {
                return Arc::new(StreamCascadeEpoch::new_closed(
                    epoch_id,
                    &self.inner.shutdown_cancel,
                ));
            }
            if let Some(existing) = registry.epochs.get(stream)
                && existing.epoch_id == epoch_id
            {
                return existing.clone();
            }
            let fresh = Arc::new(StreamCascadeEpoch::new(
                epoch_id,
                &self.inner.shutdown_cancel,
            ));
            let stale = registry.epochs.insert(stream.to_string(), fresh.clone());
            (fresh, stale)
        };
        if let Some(stale) = stale {
            for client in stale.close_and_take_clients() {
                spawn_remove_resource(client);
            }
        }
        epoch
    }

    /// Close and remove the epoch matching `(stream, epoch_id)`, cancelling
    /// in-flight handshakes and asynchronously deleting remote sessions.
    pub(crate) fn close_epoch(&self, stream: &str, epoch_id: u64) {
        let removed = {
            let mut registry = self.inner.registry.lock().expect("cascade epochs poisoned");
            if registry
                .epochs
                .get(stream)
                .is_some_and(|e| e.epoch_id == epoch_id)
            {
                registry.epochs.remove(stream)
            } else {
                None
            }
        };
        if let Some(epoch) = removed {
            for client in epoch.close_and_take_clients() {
                spawn_remove_resource(client);
            }
        }
    }

    /// Cancel every active cascade epoch and delete remote cascade sessions
    /// concurrently within a bounded shutdown budget.
    pub(crate) async fn shutdown(&self) {
        let epochs: Vec<Arc<StreamCascadeEpoch>> = {
            let mut registry = self.inner.registry.lock().expect("cascade epochs poisoned");
            registry.shutting_down = true;
            registry.epochs.drain().map(|(_, epoch)| epoch).collect()
        };
        let mut clients = Vec::new();
        for epoch in epochs {
            clients.extend(epoch.close_and_take_clients());
        }
        // Cancel after collecting clients so cleanup watchers cannot race
        // shutdown's bounded JoinSet, and before awaiting DELETEs so any
        // in-flight wish/drain task aborts immediately during the 2 s window.
        self.inner.shutdown_cancel.cancel();
        if clients.is_empty() {
            return;
        }
        let mut deletes = JoinSet::new();
        for client in clients {
            deletes.spawn(async move {
                if let Err(err) = client.remove_resource().await {
                    debug!("cascade shutdown DELETE failed: {err}");
                }
            });
        }
        let _ = tokio::time::timeout(SHUTDOWN_DELETE_TIMEOUT, async {
            while deletes.join_next().await.is_some() {}
        })
        .await;
    }

    async fn run_cancellable_wish<K>(
        &self,
        epoch: &StreamCascadeEpoch,
        mut client: Client,
        offer_sdp: String,
        lock_guard: CascadeOwnedLockGuard<K>,
        log_push_dst: Option<&str>,
    ) -> Result<(PendingRemoteSession<K>, RTCSessionDescription)>
    where
        K: Eq + Hash + Clone + Send + 'static,
    {
        let mut wish_task = tokio::spawn(async move {
            let res = client.wish(offer_sdp).await;
            (client, res)
        });

        tokio::select! {
            join_res = &mut wish_task => {
                let (client, wish_res) = join_res
                    .map_err(|err| AppError::InternalServerError(err.into()))?;
                let pending = PendingRemoteSession::new(
                    client,
                    lock_guard,
                    self.inner.shutdown_cancel.clone(),
                );
                if epoch.is_cancelled() {
                    return Err(AppError::throw("stream closed"));
                }
                match wish_res {
                    Ok((target_sdp, _)) => Ok((pending, target_sdp)),
                    Err(err) => {
                        if let Some(dst) = log_push_dst {
                            error!(
                                "cascade push dst: {}, err: {}",
                                libwish::redact_url(dst),
                                err
                            );
                        }
                        Err(AppError::InternalServerError(err))
                    }
                }
            }
            _ = epoch.cancel.cancelled() => {
                let shutdown_cancel = self.inner.shutdown_cancel.clone();
                if shutdown_cancel.is_cancelled() {
                    wish_task.abort();
                    drop(lock_guard);
                } else {
                    // Keep the per-key lock guard until the in-flight HTTP POST
                    // settles and any returned remote session is deleted, so a
                    // fast retry after a provisioned reset cannot race cleanup.
                    tokio::spawn(async move {
                        let finished = tokio::select! {
                            _ = shutdown_cancel.cancelled() => {
                                wish_task.abort();
                                return;
                            }
                            res = tokio::time::timeout(CANCELLED_WISH_DRAIN_TIMEOUT, &mut wish_task) => res,
                        };
                        let Ok(Ok((client, _))) = finished else {
                            wish_task.abort();
                            return;
                        };
                        if client.session_url.is_some() {
                            delete_orphan_session(client, lock_guard, shutdown_cancel).await;
                        }
                    });
                }
                Err(AppError::throw("stream closed"))
            }
        }
    }

    pub(crate) async fn pull(
        &self,
        manager: &Manager,
        stream: String,
        src: String,
        token: Option<String>,
    ) -> Result<()> {
        let pull_guard = PendingLockSlot::acquire(
            &self.inner.locks,
            CascadeLockKey::Pull {
                stream: stream.clone(),
            },
        )
        .lock_owned()
        .await;

        let Some((forward, epoch)) = manager
            .get_or_create_forward_with_cascade_epoch(
                &stream,
                manager.effective_auto_create_whip(&stream),
            )
            .await
        else {
            return Err(AppError::stream_not_found("stream not exists"));
        };

        let auth_headers = cascade_bearer_headers(token.as_deref())?;
        let canonical_src = canonical_cascade_endpoint(&src);

        if epoch.is_cancelled() {
            return Err(AppError::throw("stream closed"));
        }
        if matches!(
            epoch.inspect_link(&CascadeLinkKind::Pull, &canonical_src),
            LinkLookup::Healthy(_)
        ) {
            return Ok(());
        }

        // Held for the whole handshake so `publish_setup_in_progress()` keeps
        // stream teardown vetoed while the pull is negotiating.
        let _publish_guard = forward.lock_publish().await;

        if epoch.is_cancelled() {
            return Err(AppError::throw("stream closed"));
        }
        match resolve_existing_link(&epoch, &forward, &CascadeLinkKind::Pull, &canonical_src).await
        {
            ExistingLink::Healthy(_) => return Ok(()),
            ExistingLink::Conflict => {
                return Err(AppError::stream_already_exists(
                    "A connection has already been established",
                ));
            }
            ExistingLink::Vacant => {}
        }
        forward.ensure_publish_vacant().await?;

        let prepared = forward.prepare_outgoing_publish().await?;
        tokio::select! {
            _ = prepared.gather_complete.notified() => {}
            _ = epoch.cancel.cancelled() => {
                prepared.abort().await;
                return Err(AppError::throw("stream closed"));
            }
        }
        let offer_sdp = match prepared.local_offer_sdp().await {
            Ok(sdp) => sdp,
            Err(err) => {
                prepared.abort().await;
                return Err(err);
            }
        };

        let client = Client::new(src.clone(), auth_headers);
        let (mut pending, target_sdp) = match self
            .run_cancellable_wish(&epoch, client, offer_sdp, pull_guard, None)
            .await
        {
            Ok(tuple) => tuple,
            Err(err) => {
                prepared.abort().await;
                return Err(err);
            }
        };

        let cascade_info = CascadeInfo {
            source_url: Some(libwish::redact_url(&src)),
            target_url: None,
            session_url: pending.session_url(),
        };
        let committed = forward
            .commit_outgoing_publish(prepared, target_sdp, cascade_info)
            .await?;

        let link = ActiveCascadeLink {
            session_id: committed.session_id,
            canonical_endpoint: canonical_src,
            session_cancel: committed.session_cancel,
            state_rx: committed.state_rx,
        };
        let Some(_pull_guard) = epoch.try_register_link(CascadeLinkKind::Pull, link, &mut pending)
        else {
            forward.rollback_outgoing_publish(committed.peer).await;
            return Err(AppError::throw("stream closed"));
        };

        Ok(())
    }

    pub(crate) async fn push(
        &self,
        manager: &Manager,
        stream: String,
        dst: String,
        token: Option<String>,
    ) -> Result<String> {
        let canonical_dst = canonical_cascade_endpoint(&dst);
        let push_guard = PendingLockSlot::acquire(
            &self.inner.locks,
            CascadeLockKey::Push {
                stream: stream.clone(),
                canonical_dst: canonical_dst.clone(),
            },
        )
        .lock_owned()
        .await;

        let Some((forward, epoch)) = manager.get_forward_with_cascade_epoch(&stream).await else {
            return Err(AppError::stream_not_found("stream not exists"));
        };

        let auth_headers = cascade_bearer_headers(token.as_deref())?;
        if epoch.is_cancelled() {
            return Err(AppError::throw("stream closed"));
        }

        let kind = CascadeLinkKind::Push(canonical_dst.clone());
        match resolve_existing_link(&epoch, &forward, &kind, &canonical_dst).await {
            ExistingLink::Healthy(session_id) => {
                close_non_cascade_subscribers(&forward).await;
                return Ok(session_id);
            }
            ExistingLink::Conflict | ExistingLink::Vacant => {}
        }

        if !forward.has_publish_or_tracks().await {
            return Err(AppError::throw("no active publish stream for cascade push"));
        }

        // A WHIP session reaches Connected before its first RTP packet reveals
        // the publisher's actual codec. Building the cascade offer during that
        // gap can pick the first default codec (typically VP8) even when the
        // publisher transmits H.264, producing a connected hop with no video.
        forward
            .wait_for_publish_tracks_cancellable(
                TRACK_WAIT_TIMEOUT,
                Some(SECONDARY_TRACK_GRACE),
                &epoch.cancel,
            )
            .await?;
        if epoch.is_cancelled() {
            return Err(AppError::throw("stream closed"));
        }

        let prepared = forward.prepare_outgoing_subscribe().await?;
        tokio::select! {
            _ = prepared.gather_complete.notified() => {}
            _ = epoch.cancel.cancelled() => {
                prepared.abort().await;
                return Err(AppError::throw("stream closed"));
            }
        }
        let offer_sdp = match prepared.local_offer_sdp().await {
            Ok(sdp) => sdp,
            Err(err) => {
                prepared.abort().await;
                return Err(err);
            }
        };

        let client = Client::new(dst.clone(), auth_headers);
        let (mut pending, target_sdp) = match self
            .run_cancellable_wish(&epoch, client, offer_sdp, push_guard, Some(&dst))
            .await
        {
            Ok(tuple) => tuple,
            Err(err) => {
                prepared.abort().await;
                return Err(err);
            }
        };

        let cascade_info = CascadeInfo {
            source_url: None,
            target_url: Some(libwish::redact_url(&dst)),
            session_url: pending.session_url(),
        };
        let committed = forward
            .commit_outgoing_subscribe(prepared, target_sdp, cascade_info)
            .await?;
        let session_id = committed.session_id.clone();

        let link = ActiveCascadeLink {
            session_id: session_id.clone(),
            canonical_endpoint: canonical_dst.clone(),
            session_cancel: committed.session_cancel,
            state_rx: committed.state_rx,
        };
        let Some(_push_guard) =
            epoch.try_register_link(CascadeLinkKind::Push(canonical_dst), link, &mut pending)
        else {
            forward.rollback_outgoing_subscribe(committed.peer).await;
            return Err(AppError::throw("stream closed"));
        };

        close_non_cascade_subscribers(&forward).await;
        Ok(session_id)
    }

    #[cfg(test)]
    fn lock_count(&self) -> usize {
        self.inner
            .locks
            .lock()
            .expect("cascade locks poisoned")
            .len()
    }

    #[cfg(test)]
    fn epoch_count(&self) -> usize {
        self.inner
            .registry
            .lock()
            .expect("cascade epochs poisoned")
            .epochs
            .len()
    }
}

async fn close_non_cascade_subscribers(forward: &PeerForward) {
    if forward.strategy().cascade_push_close_sub {
        for subscribe_session_info in forward.info().await.subscribe_session_infos {
            if subscribe_session_info.cascade.is_none() {
                // Return value discarded: if this removal orphans the stream,
                // the subscribe_check_tick reaper tears it down after the grace
                // period.
                let _ = forward.remove_peer(subscribe_session_info.id).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::rtp_transceiver::rtp_sender::{
        RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use webrtc::media_stream::MediaStreamTrack;
    use webrtc::media_stream::track_local::TrackLocal;
    use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
    use webrtc::peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, RTCConfigurationBuilder,
        RTCIceGatheringState,
    };

    fn test_config() -> crate::config::Config {
        let mut cfg = crate::config::Config::default();
        cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".parse().unwrap()];
        cfg
    }

    async fn new_test_manager() -> (Manager, CancellationToken) {
        let cancel = CancellationToken::new();
        let manager = Manager::new(test_config(), cancel.clone()).await;
        (manager, cancel)
    }

    async fn read_http_request(
        stream: &mut tokio::net::TcpStream,
    ) -> (String, Option<String>, String) {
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

    async fn attach_datachannel_publisher(
        manager: &Manager,
        stream: &str,
    ) -> Result<Arc<dyn PeerConnection>> {
        struct NoopHandler;
        #[async_trait::async_trait]
        impl webrtc::peer_connection::PeerConnectionEventHandler for NoopHandler {}

        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        let pub_peer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_handler(Arc::new(NoopHandler))
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .with_configuration(RTCConfigurationBuilder::new().build())
                .build()
                .await?,
        );
        let _dc = pub_peer.create_data_channel("probe", None).await?;
        let offer = pub_peer.create_offer(None).await?;
        pub_peer.set_local_description(offer.clone()).await?;
        let (_answer, _session_id) = manager
            .publish_with_owner(stream.to_string(), offer, None)
            .await?;
        Ok(pub_peer)
    }

    async fn attach_connected_h264_publisher(
        manager: &Manager,
        stream: &str,
    ) -> Result<(Arc<dyn PeerConnection>, Arc<dyn TrackLocal>)> {
        #[derive(Clone)]
        struct ConnectedHandler {
            state_tx: watch::Sender<RTCPeerConnectionState>,
            gather: Arc<tokio::sync::Notify>,
        }
        #[async_trait::async_trait]
        impl webrtc::peer_connection::PeerConnectionEventHandler for ConnectedHandler {
            async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
                let _ = self.state_tx.send(state);
            }
            async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
                if state == RTCIceGatheringState::Complete {
                    self.gather.notify_one();
                }
            }
        }

        let (state_tx, mut state_rx) = watch::channel(RTCPeerConnectionState::New);
        let gather = Arc::new(tokio::sync::Notify::new());
        let mut media_engine = MediaEngine::default();
        // Register VP8 (PT 96) before H.264 (PT 102) so a premature cascade
        // offer built from default codecs picks VP8.
        media_engine.register_default_codecs()?;
        let pub_peer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_handler(Arc::new(ConnectedHandler {
                    state_tx,
                    gather: gather.clone(),
                }))
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .with_configuration(RTCConfigurationBuilder::new().build())
                .build()
                .await?,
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
        pub_peer.add_track(pub_track.clone()).await?;
        let offer = pub_peer.create_offer(None).await?;
        pub_peer.set_local_description(offer).await?;
        tokio::time::timeout(Duration::from_secs(5), gather.notified())
            .await
            .expect("publisher ICE gather");
        let offer_sdp = pub_peer.local_description().await.unwrap();
        let (answer, _pub_session) = manager
            .publish_with_owner(stream.to_string(), offer_sdp, None)
            .await?;
        pub_peer.set_remote_description(answer).await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while *state_rx.borrow() != RTCPeerConnectionState::Connected {
                state_rx.changed().await.unwrap();
            }
        })
        .await
        .expect("publisher Connected");
        Ok((pub_peer, pub_track))
    }

    #[test]
    fn cascade_bearer_headers_normalizes_and_redacts_errors() {
        assert!(cascade_bearer_headers(None).unwrap().is_none());
        assert!(cascade_bearer_headers(Some("")).unwrap().is_none());

        for (input, expected) in [
            ("s3cret", "Bearer s3cret"),
            ("bearer", "Bearer bearer"),
            ("Bearer s3cret", "Bearer s3cret"),
            ("bearer   s3cret", "Bearer s3cret"),
            ("BEARER\ts3cret", "Bearer s3cret"),
        ] {
            let headers = cascade_bearer_headers(Some(input))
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
            let err = cascade_bearer_headers(Some(empty)).unwrap_err();
            assert!(
                err.to_string().contains("empty Bearer token"),
                "unexpected error for {empty:?}: {err}"
            );
        }

        for invalid in ["s3cret\ninjected", "Bearer s3cret\ninjected"] {
            let err = cascade_bearer_headers(Some(invalid)).unwrap_err();
            let msg = err.to_string();
            assert!(
                !msg.contains("s3cret"),
                "error leaked secret for {invalid:?}: {msg}"
            );
        }
    }

    #[test]
    fn canonical_cascade_endpoint_normalizes_schemes_and_strips_userinfo() {
        assert_eq!(
            canonical_cascade_endpoint("whip://s3cret@127.0.0.1:7777/whip/cam"),
            "http://127.0.0.1:7777/whip/cam"
        );
        assert_eq!(
            canonical_cascade_endpoint("WHIP://other@127.0.0.1:7777/whip/cam"),
            "http://127.0.0.1:7777/whip/cam"
        );
        assert_eq!(
            canonical_cascade_endpoint("http://127.0.0.1:7777/whip/cam"),
            "http://127.0.0.1:7777/whip/cam"
        );
        assert_eq!(
            canonical_cascade_endpoint("whips://tok@example.com/whip/cam"),
            "https://example.com/whip/cam"
        );
        assert_eq!(
            canonical_cascade_endpoint("whep://tok@127.0.0.1:7777/whep/cam"),
            "http://127.0.0.1:7777/whep/cam"
        );
        assert_eq!(
            canonical_cascade_endpoint("wheps://tok@example.com/whep/cam"),
            "https://example.com/whep/cam"
        );
        assert_eq!(
            canonical_cascade_endpoint("whip://s3cret@EXAMPLE.COM:80/whip/cam"),
            "http://example.com/whip/cam"
        );
        assert_eq!(
            canonical_cascade_endpoint("whips://tok@EXAMPLE.COM:443/whip/cam"),
            "https://example.com/whip/cam"
        );
        assert_eq!(
            canonical_cascade_endpoint("wheps://tok@EXAMPLE.COM:443/whep/cam"),
            "https://example.com/whep/cam"
        );
    }

    #[tokio::test]
    async fn cascade_push_userinfo_token_redacts_api_and_authenticates_delete() -> Result<()> {
        let (upstream, up_cancel) = new_test_manager().await;
        let (downstream, down_cancel) = new_test_manager().await;
        let _pub_peer = attach_datachannel_publisher(&upstream, "cascade-push-auth-up").await?;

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
            let offer = RTCSessionDescription::offer(offer_sdp).expect("parse offer");
            let (answer, _) = down_clone
                .publish_with_owner("cascade-push-auth-down".to_string(), offer, None)
                .await
                .expect("downstream publish");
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

        let session_id = upstream
            .cascade_push(
                "cascade-push-auth-up".to_string(),
                format!("whip://s3cret@{addr}/whip/down"),
                None,
            )
            .await?;

        let infos = upstream
            .info(vec!["cascade-push-auth-up".to_string()])
            .await;
        let sub_session = infos[0]
            .subscribe
            .sessions
            .iter()
            .find(|s| s.id == session_id)
            .expect("subscribe session present");
        let cascade = sub_session.cascade.as_ref().expect("cascade info present");
        assert_eq!(
            cascade.target_url.as_deref(),
            Some(format!("whip://{addr}/whip/down").as_str())
        );
        assert_eq!(
            cascade.session_url.as_deref(),
            Some(format!("http://{addr}/session/down/1").as_str())
        );

        upstream
            .remove_stream_session("cascade-push-auth-up".to_string(), session_id)
            .await?;
        let (post_auth, delete_line, delete_auth) =
            tokio::time::timeout(Duration::from_secs(5), rx)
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
        assert_eq!(upstream.cascade_manager.lock_count(), 0);

        up_cancel.cancel();
        down_cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn cascade_push_raw_and_empty_tokens_send_bearer_auth_and_cleanup() -> Result<()> {
        for (case, use_userinfo, token_arg) in [
            ("raw", false, Some("s3cret".to_string())),
            ("empty-with-userinfo", true, Some(String::new())),
        ] {
            let (upstream, up_cancel) = new_test_manager().await;
            let (downstream, down_cancel) = new_test_manager().await;
            let up_stream = format!("cascade-push-{case}-up");
            let down_stream = format!("cascade-push-{case}-down");
            let _pub_peer = attach_datachannel_publisher(&upstream, &up_stream).await?;

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock WHIP server");
            let addr = listener.local_addr().expect("local addr");
            let (tx, rx) = tokio::sync::oneshot::channel();
            let down_clone = downstream.clone();
            let down_stream_srv = down_stream.clone();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept POST");
                let (post_line, post_auth, offer_sdp) = read_http_request(&mut sock).await;
                assert!(
                    post_line.starts_with("POST /whip/down "),
                    "unexpected POST line: {post_line}"
                );
                let offer = RTCSessionDescription::offer(offer_sdp).expect("parse offer");
                let (answer, _) = down_clone
                    .publish_with_owner(down_stream_srv, offer, None)
                    .await
                    .expect("downstream publish");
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
            let session_id = upstream
                .cascade_push(up_stream.clone(), dst, token_arg)
                .await?;
            upstream
                .remove_stream_session(up_stream, session_id)
                .await?;
            let (post_auth, delete_line, delete_auth) =
                tokio::time::timeout(Duration::from_secs(5), rx)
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
            assert_eq!(upstream.cascade_manager.lock_count(), 0);

            up_cancel.cancel();
            down_cancel.cancel();
        }
        Ok(())
    }

    #[tokio::test]
    async fn cascade_pull_authenticates_post_and_sends_remote_delete_on_teardown() -> Result<()> {
        let (upstream, up_cancel) = new_test_manager().await;
        let (downstream, down_cancel) = new_test_manager().await;
        let _pub_peer = attach_datachannel_publisher(&upstream, "cascade-pull-auth-up").await?;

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
            let offer = RTCSessionDescription::offer(offer_sdp).expect("parse offer");
            let (answer, _) = up_clone
                .subscribe("cascade-pull-auth-up".to_string(), offer, None)
                .await
                .expect("upstream subscribe");
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/up/1\r\n\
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

        downstream
            .cascade_pull(
                "cascade-pull-auth-down".to_string(),
                format!("whep://pull-s3cret@{addr}/whep/up"),
                None,
            )
            .await?;

        let infos = downstream
            .info(vec!["cascade-pull-auth-down".to_string()])
            .await;
        let pub_session = &infos[0].publish.sessions[0];
        let cascade = pub_session.cascade.as_ref().expect("cascade info present");
        assert_eq!(
            cascade.source_url.as_deref(),
            Some(format!("whep://{addr}/whep/up").as_str())
        );

        downstream
            .remove_stream_session("cascade-pull-auth-down".to_string(), pub_session.id.clone())
            .await?;
        let (post_auth, delete_line, delete_auth) =
            tokio::time::timeout(Duration::from_secs(5), rx)
                .await
                .expect("timed out waiting for pull DELETE")
                .expect("mock server channel closed");
        let _ = server.await;

        assert_eq!(post_auth.as_deref(), Some("Bearer pull-s3cret"));
        assert!(
            delete_line.starts_with("DELETE /session/up/1 "),
            "unexpected DELETE line: {delete_line}"
        );
        assert_eq!(delete_auth.as_deref(), Some("Bearer pull-s3cret"));
        assert_eq!(downstream.cascade_manager.lock_count(), 0);
        assert_eq!(downstream.cascade_manager.epoch_count(), 0);

        down_cancel.cancel();
        up_cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn cascade_push_is_idempotent_under_concurrency_and_prunes_locks() -> Result<()> {
        let (upstream, up_cancel) = new_test_manager().await;
        let (downstream, down_cancel) = new_test_manager().await;

        // Rejecting an empty publisher-less stream leaves no stale lock entry.
        upstream
            .stream_create("cascade-push-idem-up".to_string())
            .await
            .unwrap();
        let empty_err = upstream
            .cascade_push(
                "cascade-push-idem-up".to_string(),
                "http://127.0.0.1:1/whip/none".to_string(),
                None,
            )
            .await;
        assert!(empty_err.is_err());
        assert_eq!(upstream.cascade_manager.lock_count(), 0);

        let _pub_peer = attach_datachannel_publisher(&upstream, "cascade-push-idem-up").await?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock WHIP server");
        let addr = listener.local_addr().expect("local addr");
        let post_count = Arc::new(AtomicUsize::new(0));
        let post_count_srv = post_count.clone();
        let down_clone = downstream.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept POST");
            post_count_srv.fetch_add(1, Ordering::SeqCst);
            let (_post_line, _post_auth, offer_sdp) = read_http_request(&mut sock).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let offer = RTCSessionDescription::offer(offer_sdp).expect("parse offer");
            let (answer, _) = down_clone
                .publish_with_owner("cascade-push-idem-down".to_string(), offer, None)
                .await
                .expect("downstream publish");
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/down/idem\r\n\
                 Content-Type: application/sdp\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                answer.sdp.len(),
                answer.sdp
            );
            sock.write_all(resp.as_bytes()).await.expect("write 201");
        });

        let (r1, r2, r3) = tokio::join!(
            upstream.cascade_push(
                "cascade-push-idem-up".to_string(),
                format!("whip://s3cret@{addr}/whip/down"),
                None,
            ),
            upstream.cascade_push(
                "cascade-push-idem-up".to_string(),
                format!("http://{addr}/whip/down"),
                Some("s3cret".to_string()),
            ),
            upstream.cascade_push(
                "cascade-push-idem-up".to_string(),
                format!("http://{addr}/whip/down"),
                Some("Bearer s3cret".to_string()),
            ),
        );
        let (s1, s2, s3) = (r1?, r2?, r3?);
        assert_eq!(s1, s2);
        assert_eq!(s2, s3);
        assert_eq!(post_count.load(Ordering::SeqCst), 1);
        assert_eq!(upstream.cascade_manager.lock_count(), 0);

        let _ = server.await;
        up_cancel.cancel();
        down_cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn cascade_push_cleans_up_remote_orphan_when_stream_deleted_mid_handshake() -> Result<()>
    {
        let (upstream, up_cancel) = new_test_manager().await;
        let (downstream, down_cancel) = new_test_manager().await;
        let _pub_peer = attach_datachannel_publisher(&upstream, "cascade-push-orphan-up").await?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock WHIP server");
        let addr = listener.local_addr().expect("local addr");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let up_delete = upstream.clone();
        let down_clone = downstream.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept POST");
            let (_post_line, _post_auth, offer_sdp) = read_http_request(&mut sock).await;
            let offer = RTCSessionDescription::offer(offer_sdp).expect("parse offer");
            let (answer, _) = down_clone
                .publish_with_owner("cascade-push-orphan-down".to_string(), offer, None)
                .await
                .expect("downstream publish");
            // Simulate stream deletion racing with the remote WHIP 201 response.
            up_delete
                .stream_delete("cascade-push-orphan-up".to_string())
                .await
                .expect("delete upstream stream");
            // Brief yield so the foreground cancellation task enters drain mode
            // before 201 arrives.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/down/orphan-1\r\n\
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
            let _ = tx.send((delete_line, delete_auth));
        });

        let err = upstream
            .cascade_push(
                "cascade-push-orphan-up".to_string(),
                format!("whip://s3cret@{addr}/whip/down"),
                None,
            )
            .await;
        assert!(err.is_err(), "deleted upstream must reject push");

        let (delete_line, delete_auth) = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("timed out waiting for orphan DELETE")
            .expect("mock server channel closed");
        let _ = server.await;
        assert!(
            delete_line.starts_with("DELETE /session/down/orphan-1 "),
            "unexpected DELETE line: {delete_line}"
        );
        assert_eq!(delete_auth.as_deref(), Some("Bearer s3cret"));

        tokio::time::timeout(Duration::from_secs(2), async {
            while upstream.cascade_manager.lock_count() != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("push lock must be pruned once orphan DELETE completes");
        assert_eq!(upstream.cascade_manager.epoch_count(), 0);

        up_cancel.cancel();
        down_cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn cascade_push_aborts_immediately_when_stream_torn_down_during_track_wait() -> Result<()>
    {
        let mut cfg = test_config();
        cfg.stream.streams.insert(
            "prov-cam".to_string(),
            crate::config::StreamEntry::default(),
        );
        let cancel = CancellationToken::new();
        let manager = Manager::new(cfg, cancel.clone()).await;
        manager.provision_streams().await;

        let (pub_peer, _pub_track) = attach_connected_h264_publisher(&manager, "prov-cam").await?;

        let started = std::time::Instant::now();
        let manager_teardown = manager.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = manager_teardown.teardown_stream("prov-cam").await;
        });

        let err = manager
            .cascade_push(
                "prov-cam".to_string(),
                "http://127.0.0.1:1/whip/down".to_string(),
                None,
            )
            .await;
        assert!(err.is_err(), "teardown must abort track wait");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "expected prompt cancellation instead of 10s track wait, took {:?}",
            started.elapsed()
        );
        assert_eq!(manager.cascade_manager.lock_count(), 0);
        // Provisioned stream was reset to standby and can be queried normally.
        let infos = manager.info(vec!["prov-cam".to_string()]).await;
        assert_eq!(infos.len(), 1);
        assert!(infos[0].publish.sessions.is_empty());

        let _ = pub_peer.close().await;
        cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn cascade_pull_is_idempotent_for_healthy_session() -> Result<()> {
        let (upstream, up_cancel) = new_test_manager().await;
        let (downstream, down_cancel) = new_test_manager().await;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock WHEP server");
        let addr = listener.local_addr().expect("local addr");
        let post_count = Arc::new(AtomicUsize::new(0));
        let post_count_srv = post_count.clone();
        let up_clone = upstream.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept POST");
            post_count_srv.fetch_add(1, Ordering::SeqCst);
            let (_post_line, _post_auth, offer_sdp) = read_http_request(&mut sock).await;
            let offer = RTCSessionDescription::offer(offer_sdp).expect("parse offer");
            let (answer, _) = up_clone
                .subscribe("cascade-pull-idem-up".to_string(), offer, None)
                .await
                .expect("upstream subscribe");
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/up/idem\r\n\
                 Content-Type: application/sdp\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                answer.sdp.len(),
                answer.sdp
            );
            sock.write_all(resp.as_bytes()).await.expect("write 201");
        });

        downstream
            .cascade_pull(
                "cascade-pull-idem-down".to_string(),
                format!("http://{addr}/whep/up"),
                Some("pull-s3cret".to_string()),
            )
            .await?;
        downstream
            .cascade_pull(
                "cascade-pull-idem-down".to_string(),
                format!("whep://pull-s3cret@{addr}/whep/up"),
                None,
            )
            .await?;

        let _ = server.await;
        assert_eq!(post_count.load(Ordering::SeqCst), 1);
        assert_eq!(downstream.cascade_manager.lock_count(), 0);

        down_cancel.cancel();
        up_cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn cascade_push_waits_for_delayed_h264_track_instead_of_defaulting_to_vp8() -> Result<()>
    {
        use rtc::rtp::header::Header;
        use rtc::rtp::packet::Packet;

        let (upstream, up_cancel) = new_test_manager().await;
        let (downstream, down_cancel) = new_test_manager().await;
        let (pub_peer, pub_track) =
            attach_connected_h264_publisher(&upstream, "cascade-push-h264-up").await?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock WHIP server");
        let addr = listener.local_addr().expect("local addr");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let down_clone = downstream.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept POST");
            let (_post_line, _post_auth, offer_sdp) = read_http_request(&mut sock).await;
            let offer = RTCSessionDescription::offer(offer_sdp.clone()).expect("parse offer");
            let (answer, _) = down_clone
                .publish_with_owner("cascade-push-h264-down".to_string(), offer, None)
                .await
                .expect("downstream publish");
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/down/h264\r\n\
                 Content-Type: application/sdp\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                answer.sdp.len(),
                answer.sdp
            );
            sock.write_all(resp.as_bytes()).await.expect("write 201");
            let _ = tx.send(offer_sdp);
        });

        // Delay the first H.264 RTP packet until after cascade_push begins.
        let delayed_track = pub_track.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = delayed_track
                .write_rtp(Packet::new(
                    Header::default()
                        .with_version(2)
                        .with_payload_type(102)
                        .with_sequence_number(1)
                        .with_timestamp(3000)
                        .with_ssrc(0x4264_0001),
                    vec![0x65, 0x88].into(),
                ))
                .await;
        });

        let _session = upstream
            .cascade_push(
                "cascade-push-h264-up".to_string(),
                format!("http://{addr}/whip/down"),
                None,
            )
            .await?;
        let cascade_offer_sdp = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("timed out waiting for cascade offer")
            .expect("offer channel closed");
        let _ = server.await;

        let first_video_rtpmap = cascade_offer_sdp
            .lines()
            .find(|line| line.starts_with("a=rtpmap:") && line.contains("/90000"))
            .expect("cascade offer must carry a video rtpmap");
        assert!(
            first_video_rtpmap.contains("H264/90000"),
            "cascade offer must negotiate H264 after waiting for real track, got {first_video_rtpmap}:\n{cascade_offer_sdp}"
        );

        let _ = pub_peer.close().await;
        up_cancel.cancel();
        down_cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_completed_wish_holds_lock_until_remote_delete() {
        use std::task::{Context, Waker};

        // select! randomly chooses between ready branches, so exercise the
        // completed-while-cancelled race more than once.
        for attempt in 0..16 {
            let root_cancel = CancellationToken::new();
            let manager = CascadeManager::new(root_cancel.clone());
            let epoch = StreamCascadeEpoch::new(1, &root_cancel);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let answer = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
            RTCSessionDescription::answer(answer.to_string()).expect("valid test answer");
            let (post_tx, post_rx) = tokio::sync::oneshot::channel();
            let (delete_tx, delete_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut sock).await;
                let response = format!(
                    "HTTP/1.1 201 Created\r\nLocation: /session/repro\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    answer.len(),
                    answer
                );
                sock.write_all(response.as_bytes()).await.unwrap();
                drop(sock);
                let _ = post_tx.send(());

                let (mut sock, _) = listener.accept().await.unwrap();
                let (request, _, _) = read_http_request(&mut sock).await;
                assert!(request.starts_with("DELETE /session/repro "));
                let _ = delete_tx.send(());
                let _ = release_rx.await;
                sock.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            });

            let key = CascadeLockKey::Push {
                stream: format!("repro-{attempt}"),
                canonical_dst: format!("http://{addr}/whip/down"),
            };
            let guard = PendingLockSlot::acquire(&manager.inner.locks, key)
                .lock_owned()
                .await;
            let client = Client::new(format!("http://{addr}/whip/down"), None);
            let mut wish = Box::pin(manager.run_cancellable_wish(
                &epoch,
                client,
                "offer".to_string(),
                guard,
                None,
            ));
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            assert!(wish.as_mut().poll(&mut cx).is_pending());
            let _ = post_rx.await;

            // Let the spawned wish task finish, then cancel before polling the
            // select again so join_res can observe an already-cancelled epoch.
            tokio::time::sleep(Duration::from_millis(20)).await;
            epoch.cancel.cancel();
            assert!(matches!(
                wish.as_mut().poll(&mut cx),
                std::task::Poll::Ready(Err(_))
            ));
            tokio::time::timeout(Duration::from_secs(5), delete_rx)
                .await
                .expect("DELETE not started")
                .unwrap();
            let locks_while_delete_blocked = manager.lock_count();

            let _ = release_tx.send(());
            let _ = server.await;
            tokio::time::timeout(Duration::from_secs(5), async {
                while manager.lock_count() != 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("lock must be pruned after DELETE completes");
            root_cancel.cancel();
            assert_eq!(
                locks_while_delete_blocked, 1,
                "attempt {attempt}: per-key lock was released before DELETE completed"
            );
        }
    }

    #[tokio::test]
    async fn pending_remote_session_holds_lock_until_orphan_delete_on_post_wish_failure() {
        let root_cancel = CancellationToken::new();
        let manager = CascadeManager::new(root_cancel.clone());
        let epoch = Arc::new(StreamCascadeEpoch::new(1, &root_cancel));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let answer = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
        let (delete_tx, delete_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let response = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/orphan-post-wish\r\n\
                 Content-Type: application/sdp\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                answer.len(),
                answer
            );
            sock.write_all(response.as_bytes()).await.unwrap();
            drop(sock);

            let (mut sock, _) = listener.accept().await.unwrap();
            let (request, _, _) = read_http_request(&mut sock).await;
            assert!(request.starts_with("DELETE /session/orphan-post-wish "));
            let _ = delete_tx.send(());
            let _ = release_rx.await;
            sock.write_all(
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        });

        let dst = format!("http://{addr}/whip/down");
        let key = CascadeLockKey::Push {
            stream: "orphan-post-wish".to_string(),
            canonical_dst: dst.clone(),
        };
        let guard = PendingLockSlot::acquire(&manager.inner.locks, key)
            .lock_owned()
            .await;
        let client = Client::new(dst.clone(), None);
        let (mut pending, _) = manager
            .run_cancellable_wish(&epoch, client, "offer".to_string(), guard, Some(&dst))
            .await
            .expect("wish should succeed");

        epoch.close_and_take_clients();
        let (_state_tx, state_rx) = watch::channel(RTCPeerConnectionState::New);
        let link = ActiveCascadeLink {
            session_id: "sess-1".to_string(),
            canonical_endpoint: dst.clone(),
            session_cancel: CancellationToken::new(),
            state_rx,
        };
        assert!(
            epoch
                .try_register_link(CascadeLinkKind::Push(dst), link, &mut pending)
                .is_none()
        );
        assert_eq!(manager.lock_count(), 1);
        drop(pending);

        tokio::time::timeout(Duration::from_secs(5), delete_rx)
            .await
            .expect("orphan DELETE not started")
            .unwrap();
        assert_eq!(
            manager.lock_count(),
            1,
            "lock must stay held while post-wish orphan DELETE is in flight"
        );

        let _ = release_tx.send(());
        let _ = server.await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while manager.lock_count() != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("lock must be pruned after orphan DELETE completes");
        root_cancel.cancel();
    }

    #[tokio::test]
    async fn disconnected_link_recovering_before_eviction_stays_idempotent() -> Result<()> {
        struct NoopHandler;
        #[async_trait::async_trait]
        impl webrtc::peer_connection::PeerConnectionEventHandler for NoopHandler {}

        let (manager, cancel) = new_test_manager().await;
        let _pub_peer = attach_datachannel_publisher(&manager, "recover-stream").await?;
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        let sub_peer: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_handler(Arc::new(NoopHandler))
                .with_udp_addrs(vec!["127.0.0.1:0".parse::<std::net::SocketAddr>().unwrap()])
                .with_configuration(RTCConfigurationBuilder::new().build())
                .build()
                .await?,
        );
        let _dc = sub_peer.create_data_channel("probe", None).await?;
        let sub_offer = sub_peer.create_offer(None).await?;
        sub_peer.set_local_description(sub_offer.clone()).await?;
        let (_answer, sub_id) = manager
            .subscribe("recover-stream".to_string(), sub_offer, None)
            .await?;

        let infos = manager.info(vec!["recover-stream".to_string()]).await;
        let pub_id = infos[0].publish.sessions[0].id.clone();
        let (forward, epoch) = manager
            .get_forward_with_cascade_epoch("recover-stream")
            .await
            .expect("forward and epoch exist");

        let pull_endpoint = "http://127.0.0.1:7777/whep/cam";
        let push_endpoint = "http://127.0.0.1:7777/whip/down";
        let (_pull_tx, pull_rx) = watch::channel(RTCPeerConnectionState::Disconnected);
        let (_push_tx, push_rx) = watch::channel(RTCPeerConnectionState::Disconnected);
        {
            let mut state = epoch.state.lock().expect("cascade epoch state poisoned");
            state.pull = Some(ActiveCascadeLink {
                session_id: pub_id.clone(),
                canonical_endpoint: pull_endpoint.to_string(),
                session_cancel: CancellationToken::new(),
                state_rx: pull_rx,
            });
            state.pushes.insert(
                push_endpoint.to_string(),
                ActiveCascadeLink {
                    session_id: sub_id.clone(),
                    canonical_endpoint: push_endpoint.to_string(),
                    session_cancel: CancellationToken::new(),
                    state_rx: push_rx,
                },
            );
        }

        assert!(matches!(
            resolve_existing_link(&epoch, &forward, &CascadeLinkKind::Pull, pull_endpoint).await,
            ExistingLink::Healthy(ref id) if id == &pub_id
        ));
        assert!(matches!(
            resolve_existing_link(
                &epoch,
                &forward,
                &CascadeLinkKind::Pull,
                "http://127.0.0.1:8888/whep/other"
            )
            .await,
            ExistingLink::Conflict
        ));
        assert!(matches!(
            resolve_existing_link(
                &epoch,
                &forward,
                &CascadeLinkKind::Push(push_endpoint.to_string()),
                push_endpoint
            )
            .await,
            ExistingLink::Healthy(ref id) if id == &sub_id
        ));

        let ghost_endpoint = "http://127.0.0.1:7777/whip/ghost";
        let (_ghost_tx, ghost_rx) = watch::channel(RTCPeerConnectionState::Disconnected);
        epoch
            .state
            .lock()
            .expect("cascade epoch state poisoned")
            .pushes
            .insert(
                ghost_endpoint.to_string(),
                ActiveCascadeLink {
                    session_id: "ghost-session".to_string(),
                    canonical_endpoint: ghost_endpoint.to_string(),
                    session_cancel: CancellationToken::new(),
                    state_rx: ghost_rx,
                },
            );
        assert!(matches!(
            resolve_existing_link(
                &epoch,
                &forward,
                &CascadeLinkKind::Push(ghost_endpoint.to_string()),
                ghost_endpoint
            )
            .await,
            ExistingLink::Vacant
        ));

        let _ = sub_peer.close().await;
        cancel.cancel();
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_deletes_active_sessions_and_rejects_new_epochs_before_root_cancel()
    -> Result<()> {
        let (upstream, up_cancel) = new_test_manager().await;
        let (downstream, down_cancel) = new_test_manager().await;
        let _pub_peer = attach_datachannel_publisher(&upstream, "cascade-shutdown-up").await?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock WHIP server");
        let addr = listener.local_addr().expect("local addr");
        let (delete_tx, delete_rx) = tokio::sync::oneshot::channel();
        let down_clone = downstream.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept POST");
            let (_post_line, _post_auth, offer_sdp) = read_http_request(&mut sock).await;
            let offer = RTCSessionDescription::offer(offer_sdp).expect("parse offer");
            let (answer, _) = down_clone
                .publish_with_owner("cascade-shutdown-down".to_string(), offer, None)
                .await
                .expect("downstream publish");
            let resp = format!(
                "HTTP/1.1 201 Created\r\nLocation: /session/down/shutdown\r\n\
                 Content-Type: application/sdp\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{}",
                answer.sdp.len(),
                answer.sdp
            );
            sock.write_all(resp.as_bytes()).await.expect("write 201");
            drop(sock);

            let (mut sock, _) = listener.accept().await.expect("accept DELETE");
            let (delete_line, _, _) = read_http_request(&mut sock).await;
            sock.write_all(
                b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .expect("write 204");
            drop(sock);
            let _ = delete_tx.send(delete_line);
        });

        let dst = format!("http://{addr}/whip/down");
        upstream
            .cascade_push("cascade-shutdown-up".to_string(), dst.clone(), None)
            .await?;

        // Shutdown CascadeManager while root_cancel (up_cancel) is still active.
        upstream.cascade_manager.shutdown().await;
        assert!(!up_cancel.is_cancelled());
        let delete_line = tokio::time::timeout(Duration::from_secs(5), delete_rx)
            .await
            .expect("timed out waiting for shutdown DELETE")
            .expect("mock server channel closed");
        let _ = server.await;
        assert!(
            delete_line.starts_with("DELETE /session/down/shutdown "),
            "unexpected DELETE line: {delete_line}"
        );
        assert_eq!(upstream.cascade_manager.epoch_count(), 0);

        let err = upstream
            .cascade_push("cascade-shutdown-up".to_string(), dst, None)
            .await
            .expect_err("cascade_push after shutdown must fail");
        assert!(
            matches!(err, AppError::Throw(ref msg) if msg.contains("stream closed")),
            "unexpected error: {err:?}"
        );
        assert_eq!(upstream.cascade_manager.epoch_count(), 0);
        assert_eq!(upstream.cascade_manager.lock_count(), 0);

        up_cancel.cancel();
        down_cancel.cancel();
        Ok(())
    }
}
