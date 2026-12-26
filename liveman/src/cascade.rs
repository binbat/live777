use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;
use tracing::{error, info};
use url::Url;

use api::response::{RTCPeerConnectionState, Stream};
use auth::{Keys, claims::Claims};

use crate::config::{CascadeMode, Config, UpdateMode};
use crate::error::AppError;
use crate::node::client::{CascadeIssueError, NodeClient};
use crate::node::{NodeHandle, NodeRegistry};
use crate::result::Result;
use crate::service::cluster_state::{CascadeIntentRecord, ClusterState};

const CASCADE_RETRY_INITIAL: Duration = Duration::from_secs(5);
const CASCADE_RETRY_MAX: Duration = Duration::from_secs(60);
const SUPERVISOR_TICK: Duration = Duration::from_millis(500);
const INTENT_SYNC_INTERVAL: Duration = Duration::from_secs(2);
const DESTINATION_WAIT_TIMEOUT: Duration = Duration::from_secs(3);

/// Snapshot of a durable cascade intent together with its local health flag so
/// rollback after a failed `DELETE /api/streams/{stream}` does not reset
/// `was_healthy` to `false`.
#[derive(Clone, Debug)]
pub(crate) struct SavedCascadeIntent {
    pub record: crate::service::cluster_state::CascadeIntentRecord,
    pub was_healthy: bool,
}

/// A desired inter-node cascade hop keyed by `(stream, dst)`.
#[derive(Debug, Clone)]
pub(crate) struct CascadeTrack {
    pub stream: String,
    pub src: String,
    pub dst: String,
    pub persistent: bool,
    pub synced_generation: Option<String>,
    pub subs_closed: bool,
    pub attempts: u32,
    pub next_attempt: Instant,
    pub idle_since: Option<Instant>,
    pub was_healthy: bool,
}

impl CascadeTrack {
    fn new(stream: String, src: String, dst: String) -> Self {
        Self {
            stream,
            src,
            dst,
            persistent: false,
            synced_generation: None,
            subs_closed: false,
            attempts: 0,
            next_attempt: Instant::now(),
            idle_since: None,
            was_healthy: false,
        }
    }

    fn with_shared(mut self, persistent: bool, generation: String) -> Self {
        self.persistent = persistent;
        self.synced_generation = Some(generation);
        self
    }

    fn key(&self) -> (String, String) {
        (self.stream.clone(), self.dst.clone())
    }

    fn same_revision(&self, other: &Self) -> bool {
        self.src == other.src && self.synced_generation == other.synced_generation
    }
}

struct CoordinatorInner {
    config: Config,
    registry: NodeRegistry,
    client: NodeClient,
    cluster: ClusterState,
    intents: RwLock<HashMap<(String, String), CascadeTrack>>,
    notify: Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
pub(crate) struct CascadeCoordinator {
    inner: Arc<CoordinatorInner>,
}

enum IntentOutcome {
    Keep,
    Dropped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CascadeUrlForm {
    Pinned,
    Direct,
}

impl CascadeCoordinator {
    pub(crate) fn new(
        config: Config,
        registry: NodeRegistry,
        client: NodeClient,
        cluster: ClusterState,
    ) -> Self {
        Self {
            inner: Arc::new(CoordinatorInner {
                config,
                registry,
                client,
                cluster,
                intents: RwLock::new(HashMap::new()),
                notify: Arc::new(tokio::sync::Notify::new()),
            }),
        }
    }

    pub(crate) fn spawn_loops(&self, cancel: CancellationToken) {
        let supervisor = self.clone();
        let supervisor_cancel = cancel.clone();
        tokio::spawn(async move {
            supervisor.run_supervisor(supervisor_cancel).await;
        });

        let reconciler = self.clone();
        tokio::spawn(async move {
            reconciler.run_reconciler(cancel).await;
        });
    }

    pub(crate) async fn put_explicit_intent(
        &self,
        stream: String,
        source_node: String,
        destination_node: String,
        persistent: Option<bool>,
    ) -> Result<()> {
        if source_node == destination_node {
            return Err(AppError::BadRequest(
                "source and destination nodes must differ".to_string(),
            ));
        }
        self.wait_nodes_online(&[&source_node, &destination_node])
            .await?;

        let generation = self
            .inner
            .cluster
            .put_cascade_intent(&stream, &source_node, &destination_node, persistent)
            .await?;
        self.upsert_local_intent(
            stream,
            source_node,
            destination_node,
            persistent,
            generation,
        );
        self.inner.notify.notify_one();
        Ok(())
    }

    pub(crate) async fn delete_explicit_intent(
        &self,
        stream: &str,
        destination_node: &str,
    ) -> Result<()> {
        self.inner
            .registry
            .node(destination_node)
            .ok_or(AppError::UnknownNode)?;
        self.inner
            .registry
            .ensure_poll_fresh(&self.inner.client)
            .await;

        let previous_local = self.get_intent(stream, destination_node);
        let record = self
            .inner
            .cluster
            .cascade_intent(stream, destination_node)
            .await?;
        let track = match (record, previous_local.clone()) {
            (Some(record), _) => {
                CascadeTrack::new(record.stream, record.source_node, record.destination_node)
                    .with_shared(record.persistent, record.generation)
            }
            (None, Some(local)) => {
                if local.synced_generation.is_some() {
                    self.remove_local_if_current(&local);
                    return Ok(());
                }
                local
            }
            (None, None) => return Ok(()),
        };

        let online_streams = self.inner.registry.online_streams_by_node();
        let has_viewers = has_active_viewers(&online_streams, destination_node, stream)
            || self
                .inner
                .registry
                .pending_sub_count(destination_node, stream)
                > 0;
        if has_viewers {
            if let Some(expected) = track.synced_generation.as_deref() {
                match self
                    .inner
                    .cluster
                    .set_cascade_persistent(stream, destination_node, false, Some(expected))
                    .await?
                {
                    Some(new_generation) => {
                        let mut intents = self.inner.intents.write().unwrap();
                        match intents.get_mut(&track.key()) {
                            Some(local)
                                if local.same_revision(&track)
                                    || previous_local
                                        .as_ref()
                                        .is_some_and(|prev| local.same_revision(prev)) =>
                            {
                                if local.src != track.src {
                                    local.src = track.src.clone();
                                    local.subs_closed = false;
                                    local.was_healthy = false;
                                    local.attempts = 0;
                                    local.next_attempt = Instant::now();
                                }
                                local.persistent = false;
                                local.idle_since = None;
                                local.synced_generation = Some(new_generation);
                            }
                            None => {
                                intents.insert(
                                    track.key(),
                                    CascadeTrack::new(
                                        track.stream.clone(),
                                        track.src.clone(),
                                        track.dst.clone(),
                                    )
                                    .with_shared(false, new_generation),
                                );
                            }
                            Some(_) => {}
                        }
                    }
                    None => {
                        self.resync_local_on_cas_miss(
                            stream,
                            destination_node,
                            &track,
                            previous_local.as_ref(),
                        )
                        .await;
                    }
                }
            } else if let Some(local) = self
                .inner
                .intents
                .write()
                .unwrap()
                .get_mut(&track.key())
                .filter(|local| local.same_revision(&track))
            {
                local.persistent = false;
            }
            return Ok(());
        }

        if track.synced_generation.is_some()
            && !self
                .inner
                .cluster
                .remove_cascade_intent_if_unmodified(
                    stream,
                    destination_node,
                    track.synced_generation.as_deref(),
                    false,
                )
                .await?
        {
            self.resync_local_on_cas_miss(
                stream,
                destination_node,
                &track,
                previous_local.as_ref(),
            )
            .await;
            return Ok(());
        }
        self.remove_local_if_current_or_previous(&track, previous_local.as_ref());
        let map_server: HashMap<String, NodeHandle> = self
            .inner
            .registry
            .nodes()
            .into_iter()
            .map(|n| (n.alias.clone(), n))
            .collect();
        let map_url_server = self.inner.registry.nodes_by_origin_url();
        self.teardown_hop(&track, false, &map_server, &map_url_server)
            .await;
        Ok(())
    }

    /// Give the supervisor a bounded window to materialize an explicit or
    /// auto-allocated destination stream before returning a transient 404.
    pub(crate) async fn wait_for_destination_stream(&self, stream: &str, destination: &str) {
        let local = self.get_intent(stream, destination);
        match self.inner.cluster.cascade_intent(stream, destination).await {
            Ok(Some(record)) => {
                let needs_sync = local.as_ref().is_none_or(|intent| {
                    intent.src != record.source_node
                        || intent.persistent != record.persistent
                        || intent.synced_generation.as_deref() != Some(record.generation.as_str())
                });
                if needs_sync {
                    self.sync_local_intent(
                        record.stream,
                        record.source_node,
                        record.destination_node,
                        record.persistent,
                        record.generation,
                    );
                    self.inner.notify.notify_one();
                }
            }
            Ok(None) => {
                if let Some(local) = local
                    && local.synced_generation.is_some()
                {
                    self.remove_local_if_current(&local);
                }
                return;
            }
            Err(error) => {
                error!(
                    ?error,
                    stream, destination, "failed to load shared cascade intent before wait"
                );
                if local.is_none() {
                    return;
                }
            }
        }

        let mut changes = self.inner.registry.change_subscribe();
        let deadline = tokio::time::Instant::now() + DESTINATION_WAIT_TIMEOUT;
        loop {
            let Some(intent) = self.get_intent(stream, destination) else {
                return;
            };
            let (Some(src), Some(dst)) = (
                self.inner.registry.node(&intent.src),
                self.inner.registry.node(destination),
            ) else {
                return;
            };
            if src.mode == UpdateMode::Poll || dst.mode == UpdateMode::Poll {
                self.inner
                    .registry
                    .ensure_poll_fresh(&self.inner.client)
                    .await;
            }
            let ready = self
                .hop_health(&self.inner.config.cascade.mode, &src, &dst, stream)
                .0;
            if ready || tokio::time::Instant::now() >= deadline {
                return;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let wait = remaining.min(Duration::from_millis(50));
            tokio::select! {
                _ = changes.changed() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    pub(crate) async fn allocate_destination(
        &self,
        current_hosts: &[NodeHandle],
        source_hosts: &[NodeHandle],
        stream: &str,
    ) -> Result<NodeHandle> {
        crate::sync_node_policies(&self.inner.cluster, &self.inner.registry).await;
        if let Err(error) = self.sync_from_cluster().await {
            error!(
                ?error,
                "failed to sync shared cascade intents before placement"
            );
        }
        self.inner
            .registry
            .ensure_poll_fresh(&self.inner.client)
            .await;

        let hosting: HashSet<&str> = current_hosts.iter().map(|n| n.alias.as_str()).collect();
        let mut reusable: Vec<CascadeTrack> = self
            .inner
            .intents
            .read()
            .unwrap()
            .values()
            .filter(|track| {
                track.stream == stream
                    && !hosting.contains(track.dst.as_str())
                    && self
                        .inner
                        .registry
                        .node(&track.dst)
                        .is_some_and(|n| n.online && n.sub_max > 0)
            })
            .cloned()
            .collect();
        reusable.sort_by(|a, b| a.dst.cmp(&b.dst));
        if let Some(track) = reusable.into_iter().next() {
            let generation = self
                .inner
                .cluster
                .put_cascade_intent(stream, &track.src, &track.dst, None)
                .await?;
            self.mark_demand(stream, &track.dst, generation);
            return self
                .inner
                .registry
                .node(&track.dst)
                .ok_or(AppError::NoAvailableNode);
        }

        let src = source_hosts.first().ok_or(AppError::NoAvailableNode)?;
        let online = self.inner.registry.online_nodes();
        let dst = pick_cascade_target(&online, &hosting).ok_or(AppError::NoAvailableNode)?;

        info!(
            stream,
            source = %src.alias,
            destination = %dst.alias,
            "cascade intent allocated"
        );
        let generation = self
            .inner
            .cluster
            .put_cascade_intent(stream, &src.alias, &dst.alias, None)
            .await?;
        self.upsert_local_intent(
            stream.to_string(),
            src.alias.clone(),
            dst.alias.clone(),
            None,
            generation,
        );
        self.inner.notify.notify_one();
        Ok(dst)
    }

    pub(crate) async fn remove_all_for_stream(&self, stream: &str) -> Result<()> {
        self.inner
            .cluster
            .remove_cascade_intents_for_stream(stream)
            .await?;
        self.inner
            .intents
            .write()
            .unwrap()
            .retain(|(s, _), _| s != stream);
        Ok(())
    }

    pub(crate) async fn intents_for_stream(&self, stream: &str) -> Result<Vec<SavedCascadeIntent>> {
        let local: HashMap<(String, String), (String, bool)> = self
            .inner
            .intents
            .read()
            .unwrap()
            .iter()
            .filter(|((s, _), _)| s == stream)
            .map(|(key, track)| (key.clone(), (track.src.clone(), track.was_healthy)))
            .collect();
        Ok(self
            .inner
            .cluster
            .cascade_intents()
            .await?
            .into_iter()
            .filter(|record| record.stream == stream)
            .map(|record| {
                let was_healthy = local
                    .get(&(record.stream.clone(), record.destination_node.clone()))
                    .is_some_and(|(src, healthy)| src == &record.source_node && *healthy);
                SavedCascadeIntent {
                    record,
                    was_healthy,
                }
            })
            .collect())
    }

    pub(crate) async fn restore_intents(&self, saved: Vec<SavedCascadeIntent>) -> Result<()> {
        if saved.is_empty() {
            return Ok(());
        }
        for SavedCascadeIntent {
            record,
            was_healthy,
        } in saved
        {
            if let Some(current) = self
                .inner
                .cluster
                .cascade_intent(&record.stream, &record.destination_node)
                .await?
            {
                self.sync_local_intent(
                    current.stream,
                    current.source_node,
                    current.destination_node,
                    current.persistent,
                    current.generation,
                );
                continue;
            }
            let generation = self
                .inner
                .cluster
                .put_cascade_intent(
                    &record.stream,
                    &record.source_node,
                    &record.destination_node,
                    Some(record.persistent),
                )
                .await?;
            let key = (record.stream.clone(), record.destination_node.clone());
            let source_node = record.source_node.clone();
            self.upsert_local_intent(
                record.stream,
                record.source_node,
                record.destination_node,
                Some(record.persistent),
                generation,
            );
            if was_healthy
                && let Some(track) = self.inner.intents.write().unwrap().get_mut(&key)
                && track.src == source_node
            {
                track.was_healthy = true;
            }
        }
        self.inner.notify.notify_one();
        Ok(())
    }

    pub(crate) fn internal_cascade_token(&self, stream: &str) -> Option<String> {
        if !self.inner.config.auth.secret.is_empty() {
            let now_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let ttl_secs = crate::service::cluster_state::SESSION_ROUTE_TTL_SECS.max(24 * 60 * 60);
            let claims = Claims {
                id: stream.to_string(),
                exp: now_secs.saturating_add(ttl_secs),
                // Write scope (`w` = 2) allows POST /api/whip/{alias}/{stream}
                // and PATCH/DELETE /session/{stream}/{session} without admin.
                mode: 2,
                // Stable subject so renewed cascade JWTs keep the same owner key.
                sub: Some(format!("liveman-cascade:{stream}")),
            };
            match Keys::new(self.inner.config.auth.secret.as_bytes()).token(claims) {
                Ok(token) => return Some(token),
                Err(error) => error!(?error, "failed to mint internal cascade JWT"),
            }
        }
        self.inner.config.auth.tokens.first().cloned()
    }

    async fn wait_nodes_online(&self, aliases: &[&str]) -> Result<()> {
        self.inner
            .registry
            .ensure_poll_fresh(&self.inner.client)
            .await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            let mut waiting_sse = false;
            let mut unhealthy = false;
            for alias in aliases {
                let Some(node) = self.inner.registry.node(alias) else {
                    return Err(AppError::UnknownNode);
                };
                if !node.online {
                    if node.mode == UpdateMode::Sse {
                        waiting_sse = true;
                    } else {
                        unhealthy = true;
                    }
                }
            }
            if !waiting_sse && !unhealthy {
                return Ok(());
            }
            if unhealthy || tokio::time::Instant::now() >= deadline {
                return Err(AppError::NodeUnhealthy);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn sync_from_cluster(&self) -> Result<()> {
        let records = self.inner.cluster.cascade_intents().await?;
        let mut active_keys = HashSet::with_capacity(records.len());
        let mut intents = self.inner.intents.write().unwrap();
        for record in records {
            let key = (record.stream.clone(), record.destination_node.clone());
            active_keys.insert(key.clone());
            match intents.get_mut(&key) {
                Some(track) => {
                    let generation_changed =
                        track.synced_generation.as_deref() != Some(record.generation.as_str());
                    if track.src != record.source_node {
                        track.src = record.source_node;
                        track.subs_closed = false;
                        track.was_healthy = false;
                        track.attempts = 0;
                        track.next_attempt = Instant::now();
                    }
                    if generation_changed || record.persistent {
                        track.idle_since = None;
                    }
                    track.persistent = record.persistent;
                    track.synced_generation = Some(record.generation);
                }
                None => {
                    intents.insert(
                        key,
                        CascadeTrack::new(
                            record.stream,
                            record.source_node,
                            record.destination_node,
                        )
                        .with_shared(record.persistent, record.generation),
                    );
                }
            }
        }
        // Only drop entries that were previously confirmed in DB; local-only
        // tracks not yet inserted would never exist here anyway.
        intents.retain(|key, track| track.synced_generation.is_none() || active_keys.contains(key));
        Ok(())
    }

    fn upsert_local_intent(
        &self,
        stream: String,
        src: String,
        dst: String,
        persistent: Option<bool>,
        generation: String,
    ) {
        let mut intents = self.inner.intents.write().unwrap();
        let key = (stream.clone(), dst.clone());
        match intents.get_mut(&key) {
            Some(track) => {
                let generation_changed =
                    track.synced_generation.as_deref() != Some(generation.as_str());
                if track.src != src {
                    track.src = src;
                    track.subs_closed = false;
                    track.was_healthy = false;
                    track.attempts = 0;
                    track.next_attempt = Instant::now();
                }
                if let Some(flag) = persistent {
                    track.persistent = flag;
                }
                if generation_changed || track.persistent {
                    track.idle_since = None;
                }
                track.synced_generation = Some(generation);
            }
            None => {
                let mut track = CascadeTrack::new(stream, src, dst)
                    .with_shared(persistent.unwrap_or(false), generation);
                if track.persistent {
                    track.idle_since = None;
                }
                intents.insert(key, track);
            }
        }
    }

    fn sync_local_intent(
        &self,
        stream: String,
        src: String,
        dst: String,
        persistent: bool,
        generation: String,
    ) {
        self.upsert_local_intent(stream, src, dst, Some(persistent), generation);
    }

    fn mark_demand(&self, stream: &str, dst: &str, generation: String) {
        if let Some(track) = self
            .inner
            .intents
            .write()
            .unwrap()
            .get_mut(&(stream.to_string(), dst.to_string()))
        {
            track.idle_since = None;
            track.was_healthy = false;
            track.next_attempt = Instant::now();
            track.synced_generation = Some(generation);
        }
        self.inner.notify.notify_one();
    }

    fn snapshot_intents(&self) -> Vec<CascadeTrack> {
        self.inner
            .intents
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }

    fn get_intent(&self, stream: &str, dst: &str) -> Option<CascadeTrack> {
        self.inner
            .intents
            .read()
            .unwrap()
            .get(&(stream.to_string(), dst.to_string()))
            .cloned()
    }

    fn update_supervisor_progress(&self, next: &CascadeTrack) {
        if let Some(track) = self
            .inner
            .intents
            .write()
            .unwrap()
            .get_mut(&next.key())
            .filter(|track| track.same_revision(next))
        {
            track.subs_closed = next.subs_closed;
            track.attempts = next.attempts;
            track.next_attempt = next.next_attempt;
            track.was_healthy = next.was_healthy;
        }
    }

    fn update_idle(&self, next: &CascadeTrack) {
        if let Some(track) = self
            .inner
            .intents
            .write()
            .unwrap()
            .get_mut(&next.key())
            .filter(|track| track.same_revision(next))
        {
            track.idle_since = next.idle_since;
        }
    }

    fn advance_local_intent_if_current(
        &self,
        expected: &CascadeTrack,
        fresh: &CascadeIntentRecord,
    ) -> bool {
        let mut intents = self.inner.intents.write().unwrap();
        let Some(local) = intents.get_mut(&expected.key()) else {
            return false;
        };
        let matches_fresh = local.src == fresh.source_node
            && local.synced_generation.as_deref() == Some(fresh.generation.as_str());
        if !local.same_revision(expected) && !matches_fresh {
            return false;
        }
        let generation_changed =
            local.synced_generation.as_deref() != Some(fresh.generation.as_str());
        if local.src != fresh.source_node {
            local.src = fresh.source_node.clone();
            local.subs_closed = false;
            local.was_healthy = false;
            local.attempts = 0;
            local.next_attempt = Instant::now();
        }
        if generation_changed || fresh.persistent {
            local.idle_since = None;
        }
        local.persistent = fresh.persistent;
        local.synced_generation = Some(fresh.generation.clone());
        true
    }

    fn remove_local_if_current(&self, expected: &CascadeTrack) {
        self.remove_local_if_current_or_previous(expected, None);
    }

    fn remove_local_if_current_or_previous(
        &self,
        expected: &CascadeTrack,
        previous: Option<&CascadeTrack>,
    ) {
        let mut intents = self.inner.intents.write().unwrap();
        if intents.get(&expected.key()).is_some_and(|track| {
            track.same_revision(expected) || previous.is_some_and(|prev| track.same_revision(prev))
        }) {
            intents.remove(&expected.key());
        }
    }

    async fn resync_local_on_cas_miss(
        &self,
        stream: &str,
        destination_node: &str,
        track: &CascadeTrack,
        previous_local: Option<&CascadeTrack>,
    ) {
        match self
            .inner
            .cluster
            .cascade_intent(stream, destination_node)
            .await
        {
            Ok(Some(fresh)) => self.sync_local_intent(
                fresh.stream,
                fresh.source_node,
                fresh.destination_node,
                fresh.persistent,
                fresh.generation,
            ),
            Ok(None) => self.remove_local_if_current_or_previous(track, previous_local),
            Err(error) => error!(?error, "failed to re-sync concurrent cascade intent"),
        }
    }

    async fn remove_shared_if_unmodified(
        &self,
        track: &CascadeTrack,
        require_not_persistent: bool,
    ) -> bool {
        match self
            .inner
            .cluster
            .remove_cascade_intent_if_unmodified(
                &track.stream,
                &track.dst,
                track.synced_generation.as_deref(),
                require_not_persistent,
            )
            .await
        {
            Ok(true) => {
                self.remove_local_if_current(track);
                true
            }
            Ok(false) => {
                self.resync_local_on_cas_miss(&track.stream, &track.dst, track, None)
                    .await;
                false
            }
            Err(error) => {
                error!(?error, "failed to remove shared cascade intent");
                false
            }
        }
    }

    async fn run_supervisor(&self, cancel: CancellationToken) {
        let mut last_sync = Instant::now() - INTENT_SYNC_INTERVAL;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = self.inner.notify.notified() => {}
                _ = tokio::time::sleep(SUPERVISOR_TICK) => {}
            }
            if last_sync.elapsed() >= INTENT_SYNC_INTERVAL {
                if let Err(error) = self.sync_from_cluster().await {
                    error!(?error, "failed to sync shared cascade intents");
                }
                last_sync = Instant::now();
            }

            let mut set = tokio::task::JoinSet::new();
            for track in self.snapshot_intents() {
                let coordinator = self.clone();
                set.spawn(async move {
                    let mut track = track;
                    let outcome = coordinator.supervise_intent(&mut track).await;
                    (track, outcome)
                });
            }
            loop {
                let joined = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        set.abort_all();
                        return;
                    }
                    joined = set.join_next() => joined,
                };
                let Some(joined) = joined else {
                    break;
                };
                let Ok((track, outcome)) = joined else {
                    continue;
                };
                match outcome {
                    IntentOutcome::Keep => self.update_supervisor_progress(&track),
                    IntentOutcome::Dropped => {
                        let _ = self.remove_shared_if_unmodified(&track, false).await;
                    }
                }
            }
        }
    }

    fn hop_health(
        &self,
        mode: &CascadeMode,
        src: &NodeHandle,
        dst: &NodeHandle,
        stream: &str,
    ) -> (bool, bool) {
        let online_streams = self.inner.registry.online_streams_by_node();
        let has_viewers = has_active_viewers(&online_streams, &dst.alias, stream);
        let destination_stream = online_streams
            .get(&dst.alias)
            .and_then(|streams| streams.iter().find(|info| info.id == stream));
        let connected_publishers: Vec<_> = destination_stream
            .into_iter()
            .flat_map(|info| info.publish.sessions.iter())
            .filter(|session| session.state == RTCPeerConnectionState::Connected)
            .collect();
        let map_server: HashMap<String, NodeHandle> = self
            .inner
            .registry
            .nodes()
            .into_iter()
            .map(|node| (node.alias.clone(), node))
            .collect();
        let map_url_server = self.inner.registry.nodes_by_origin_url();

        let healthy = match mode {
            CascadeMode::Pull => connected_publishers.iter().any(|publish| {
                publish
                    .cascade
                    .as_ref()
                    .and_then(|cascade| cascade.source_url.as_deref())
                    .and_then(|url| resolve_cascade_target(url, &map_server, &map_url_server))
                    .is_some_and(|(source, source_stream, _)| {
                        source.alias == src.alias && source_stream == stream
                    })
            }),
            CascadeMode::Push => {
                let publisher_ids: HashSet<&str> = connected_publishers
                    .iter()
                    .map(|publish| publish.id.as_str())
                    .collect();
                online_streams
                    .get(&src.alias)
                    .and_then(|streams| streams.iter().find(|info| info.id == stream))
                    .into_iter()
                    .flat_map(|info| info.subscribe.sessions.iter())
                    .filter(|session| session.state == RTCPeerConnectionState::Connected)
                    .any(|session| {
                        let Some(cascade) = session.cascade.as_ref() else {
                            return false;
                        };
                        let is_current_hop = cascade
                            .target_url
                            .as_deref()
                            .and_then(|url| {
                                resolve_cascade_target(url, &map_server, &map_url_server)
                            })
                            .is_some_and(|(destination, target_stream, form)| {
                                destination.alias == dst.alias
                                    && target_stream == stream
                                    && form == CascadeUrlForm::Pinned
                            });
                        is_current_hop
                            && cascade
                                .session_url
                                .as_deref()
                                .and_then(hop_session_id)
                                .is_some_and(|id| publisher_ids.contains(id.as_str()))
                    })
            }
        };
        (healthy, has_viewers)
    }

    async fn on_hop_healthy(&self, track: &mut CascadeTrack, src: &NodeHandle, dst: &NodeHandle) {
        track.attempts = 0;
        track.next_attempt = Instant::now();
        track.was_healthy = true;
        if !track.subs_closed && self.inner.config.cascade.close_other_sub {
            match self.inner.config.cascade.mode {
                CascadeMode::Pull => {
                    if let Some(hops) = self
                        .collect_pull_hop_sessions_on_source(src, dst, &track.stream)
                        .await
                    {
                        self.close_other_sub(src, &track.stream, &hops).await;
                        track.subs_closed = true;
                    }
                }
                CascadeMode::Push => {
                    self.close_other_sub(src, &track.stream, &HashSet::new())
                        .await;
                    track.subs_closed = true;
                }
            }
        }
    }

    async fn supervise_intent(&self, track: &mut CascadeTrack) -> IntentOutcome {
        let (Some(src), Some(dst)) = (
            self.inner.registry.node(&track.src),
            self.inner.registry.node(&track.dst),
        ) else {
            info!(
                stream = %track.stream,
                src = %track.src,
                dst = %track.dst,
                "cascade intent dropped (node gone)"
            );
            return IntentOutcome::Dropped;
        };

        let (healthy, mut has_viewers) =
            self.hop_health(&self.inner.config.cascade.mode, &src, &dst, &track.stream);

        if healthy {
            self.on_hop_healthy(track, &src, &dst).await;
            return IntentOutcome::Keep;
        }

        if track.was_healthy && !has_viewers && !track.persistent {
            return IntentOutcome::Keep;
        }
        if Instant::now() < track.next_attempt {
            return IntentOutcome::Keep;
        }

        // Re-check durable intent right before issuing a hop so a peer replica
        // cannot re-create a cascade deleted within the last sync interval.
        let mut src = src;
        if track.synced_generation.is_some() {
            let previous_revision = track.clone();
            match self
                .inner
                .cluster
                .cascade_intent(&track.stream, &track.dst)
                .await
            {
                Ok(None) => return IntentOutcome::Dropped,
                Ok(Some(fresh)) => {
                    let src_changed = track.src != fresh.source_node;
                    let generation_changed =
                        track.synced_generation.as_deref() != Some(fresh.generation.as_str());
                    if (src_changed || generation_changed || track.persistent != fresh.persistent)
                        && !self.advance_local_intent_if_current(&previous_revision, &fresh)
                    {
                        return IntentOutcome::Keep;
                    }
                    track.persistent = fresh.persistent;
                    track.synced_generation = Some(fresh.generation);
                    if src_changed {
                        track.src = fresh.source_node;
                        track.subs_closed = false;
                        track.was_healthy = false;
                        track.attempts = 0;
                        let Some(next_src) = self.inner.registry.node(&track.src) else {
                            return IntentOutcome::Dropped;
                        };
                        src = next_src;
                        let (rechecked_healthy, rechecked_viewers) = self.hop_health(
                            &self.inner.config.cascade.mode,
                            &src,
                            &dst,
                            &track.stream,
                        );
                        has_viewers = rechecked_viewers;
                        if rechecked_healthy {
                            self.on_hop_healthy(track, &src, &dst).await;
                            return IntentOutcome::Keep;
                        }
                    }
                    if track.was_healthy && !has_viewers && !track.persistent {
                        return IntentOutcome::Keep;
                    }
                }
                Err(error) => {
                    error!(
                        ?error,
                        stream = %track.stream,
                        dst = %track.dst,
                        "failed to verify cascade intent before issue"
                    );
                    return IntentOutcome::Keep;
                }
            }
        }

        let mode = self.inner.config.cascade.mode.clone();
        let result = match mode {
            CascadeMode::Push => {
                self.inner
                    .client
                    .issue_cascade_push(
                        &src,
                        &dst.alias,
                        &track.stream,
                        &self.inner.config.http.public,
                        self.internal_cascade_token(&track.stream),
                    )
                    .await
            }
            CascadeMode::Pull => {
                self.inner
                    .client
                    .issue_cascade_pull(&src, &dst, &track.stream)
                    .await
            }
        };
        match result {
            Ok(()) => {
                track.attempts += 1;
                track.next_attempt = Instant::now() + retry_delay(track.attempts);
                info!(
                    ?mode,
                    stream = %track.stream,
                    src = %track.src,
                    dst = %track.dst,
                    attempt = track.attempts,
                    "cascade issued"
                );
            }
            Err(error) if issue_error_is_terminal(&error, track.was_healthy) => {
                info!(
                    stream = %track.stream,
                    src = %track.src,
                    dst = %track.dst,
                    "cascade intent completed (source stream gone)"
                );
                return IntentOutcome::Dropped;
            }
            Err(error) => {
                track.attempts += 1;
                track.next_attempt = Instant::now() + retry_delay(track.attempts);
                error!(
                    ?mode,
                    stream = %track.stream,
                    src = %track.src,
                    dst = %track.dst,
                    %error,
                    retry_in = ?retry_delay(track.attempts),
                    "cascade issue error"
                );
            }
        }
        IntentOutcome::Keep
    }

    async fn run_reconciler(&self, cancel: CancellationToken) {
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(
                    self.inner.config.cascade.check_tick_time.0,
                )) => {}
            }
            let _ = self.reconcile_once().await;
        }
    }

    pub(crate) async fn reconcile_once(&self) -> Result<()> {
        self.sync_from_cluster().await?;
        self.inner
            .registry
            .ensure_poll_fresh(&self.inner.client)
            .await;

        let online_streams = self.inner.registry.online_streams_by_node();
        if online_streams.is_empty() {
            return Ok(());
        }

        let map_server: HashMap<String, NodeHandle> = self
            .inner
            .registry
            .nodes()
            .into_iter()
            .map(|n| (n.alias.clone(), n))
            .collect();
        let map_url_server = self.inner.registry.nodes_by_origin_url();

        for mut track in self.snapshot_intents() {
            let src_authoritative = self.inner.registry.has_authoritative_snapshot(&track.src);
            let src_hosts = online_streams
                .get(&track.src)
                .is_some_and(|streams| streams.iter().any(|s| s.id == track.stream));
            let has_viewers = has_active_viewers(&online_streams, &track.dst, &track.stream);
            if track.persistent || has_viewers {
                track.idle_since = None;
            } else if track.idle_since.is_none() {
                track.idle_since = Some(Instant::now());
            }
            let idle_expired = track.idle_since.is_some_and(|t| {
                t.elapsed().as_millis() as u64 >= self.inner.config.cascade.maximum_idle_time
            });
            let missing_source = src_authoritative && !src_hosts && track.was_healthy;
            if missing_source || idle_expired {
                if self
                    .remove_shared_if_unmodified(&track, !missing_source)
                    .await
                {
                    self.teardown_hop(&track, missing_source, &map_server, &map_url_server)
                        .await;
                }
            } else {
                self.update_idle(&track);
            }
        }

        // Adopt untracked live hops with viewers; reap idle, stale-source, or
        // sourceless hops. Draining destinations remain tracked under their
        // own `(stream, dst)` key until their viewers leave naturally.
        for (alias, streams) in &online_streams {
            let Some(node) = map_server.get(alias) else {
                continue;
            };
            for stream_info in streams {
                for sub in &stream_info.subscribe.sessions {
                    if sub.state == RTCPeerConnectionState::Closed {
                        continue;
                    }
                    let Some(target_url) =
                        sub.cascade.as_ref().and_then(|c| c.target_url.as_deref())
                    else {
                        continue;
                    };
                    let Some((dst, stream, form)) =
                        resolve_cascade_target(target_url, &map_server, &map_url_server)
                    else {
                        continue;
                    };
                    if form != CascadeUrlForm::Pinned {
                        continue;
                    }
                    if let Some(intent) = self.get_intent(&stream, &dst.alias) {
                        if intent.src == *alias {
                            continue;
                        }
                    } else if let Ok(Some(shared)) =
                        self.inner.cluster.cascade_intent(&stream, &dst.alias).await
                    {
                        self.sync_local_intent(
                            shared.stream,
                            shared.source_node.clone(),
                            shared.destination_node,
                            shared.persistent,
                            shared.generation,
                        );
                        if shared.source_node == *alias {
                            continue;
                        }
                    } else if has_active_viewers(&online_streams, &dst.alias, &stream) {
                        info!(
                            stream,
                            src = %alias,
                            dst = %dst.alias,
                            "adopt untracked push cascade"
                        );
                        if let Ok(generation) = self
                            .inner
                            .cluster
                            .put_cascade_intent(&stream, alias, &dst.alias, None)
                            .await
                        {
                            let mut track =
                                CascadeTrack::new(stream, alias.clone(), dst.alias.clone())
                                    .with_shared(false, generation);
                            track.subs_closed = true;
                            track.was_healthy = true;
                            self.inner
                                .intents
                                .write()
                                .unwrap()
                                .insert(track.key(), track);
                        }
                        continue;
                    }
                    info!(
                        src = %alias,
                        stream = %stream_info.id,
                        session = %sub.id,
                        "reap untracked or stale push cascade"
                    );
                    if let Err(e) = self
                        .inner
                        .client
                        .delete_session(node, &stream_info.id, &sub.id)
                        .await
                    {
                        error!(error = ?e, "cascade push session delete error");
                    }
                }

                for publish in &stream_info.publish.sessions {
                    if publish.state == RTCPeerConnectionState::Closed {
                        continue;
                    }
                    let Some(source_url) = publish
                        .cascade
                        .as_ref()
                        .and_then(|c| c.source_url.as_deref())
                    else {
                        continue;
                    };
                    let Some((src, stream, _)) =
                        resolve_cascade_target(source_url, &map_server, &map_url_server)
                    else {
                        continue;
                    };
                    let src_authoritative =
                        self.inner.registry.has_authoritative_snapshot(&src.alias);
                    let src_stream_present = online_streams
                        .get(&src.alias)
                        .is_some_and(|s| s.iter().any(|info| info.id == stream));

                    if let Some(intent) = self.get_intent(&stream, alias) {
                        if intent.src == src.alias {
                            continue;
                        }
                    } else if let Ok(Some(shared)) =
                        self.inner.cluster.cascade_intent(&stream, alias).await
                    {
                        self.sync_local_intent(
                            shared.stream,
                            shared.source_node.clone(),
                            shared.destination_node,
                            shared.persistent,
                            shared.generation,
                        );
                        if shared.source_node == src.alias {
                            continue;
                        }
                    } else if src_stream_present
                        && has_active_viewers(&online_streams, alias, &stream)
                    {
                        info!(
                            stream,
                            src = %src.alias,
                            dst = %alias,
                            "adopt untracked pull cascade"
                        );
                        if let Ok(generation) = self
                            .inner
                            .cluster
                            .put_cascade_intent(&stream, &src.alias, alias, None)
                            .await
                        {
                            let mut track =
                                CascadeTrack::new(stream, src.alias.clone(), alias.clone())
                                    .with_shared(false, generation);
                            track.subs_closed = true;
                            track.was_healthy = true;
                            self.inner
                                .intents
                                .write()
                                .unwrap()
                                .insert(track.key(), track);
                        }
                        continue;
                    }
                    info!(
                        dst = %alias,
                        stream = %stream_info.id,
                        session = %publish.id,
                        "reap untracked or stale pull cascade"
                    );
                    if let Err(e) = self
                        .inner
                        .client
                        .delete_session(node, &stream_info.id, &publish.id)
                        .await
                    {
                        error!(error = ?e, "cascade pull session delete error");
                    }
                    if src_authoritative && !src_stream_present {
                        let _ = self.inner.client.delete_stream(node, &stream_info.id).await;
                    } else {
                        self.delete_stream_if_idle(node, &stream_info.id, &publish.id)
                            .await;
                    }
                }
            }
        }

        Ok(())
    }

    async fn teardown_hop(
        &self,
        track: &CascadeTrack,
        force_stream_delete: bool,
        map_server: &HashMap<String, NodeHandle>,
        map_url_server: &HashMap<String, NodeHandle>,
    ) {
        info!(
            stream = %track.stream,
            src = %track.src,
            dst = %track.dst,
            force_stream_delete,
            "cascade intent teardown"
        );
        if let Some(src) = map_server.get(&track.src)
            && let Some(streams) = self.inner.registry.online_node_streams(&src.alias)
        {
            for stream_info in streams.iter().filter(|s| s.id == track.stream) {
                for sub in &stream_info.subscribe.sessions {
                    let resolves_here = sub
                        .cascade
                        .as_ref()
                        .and_then(|c| c.target_url.as_deref())
                        .and_then(|url| resolve_cascade_target(url, map_server, map_url_server))
                        .is_some_and(|(node, stream, _)| {
                            node.alias == track.dst && stream == track.stream
                        });
                    if resolves_here {
                        let _ = self
                            .inner
                            .client
                            .delete_session(src, &track.stream, &sub.id)
                            .await;
                    }
                }
            }
        }
        if let Some(dst) = map_server.get(&track.dst) {
            let mut pull_hop_id = None;
            if let Some(streams) = self.inner.registry.online_node_streams(&dst.alias) {
                for stream_info in streams.iter().filter(|s| s.id == track.stream) {
                    for publish in &stream_info.publish.sessions {
                        let resolves_here = publish
                            .cascade
                            .as_ref()
                            .and_then(|c| c.source_url.as_deref())
                            .and_then(|url| resolve_cascade_target(url, map_server, map_url_server))
                            .is_some_and(|(node, stream, _)| {
                                node.alias == track.src && stream == track.stream
                            });
                        if resolves_here {
                            pull_hop_id = Some(publish.id.clone());
                            let _ = self
                                .inner
                                .client
                                .delete_session(dst, &track.stream, &publish.id)
                                .await;
                        }
                    }
                }
            }
            if force_stream_delete {
                let _ = self.inner.client.delete_stream(dst, &track.stream).await;
            } else if let Some(hop_id) = pull_hop_id {
                self.delete_stream_if_idle(dst, &track.stream, &hop_id)
                    .await;
            }
        }
    }

    async fn delete_stream_if_idle(&self, node: &NodeHandle, stream: &str, exclude_session: &str) {
        let Some(streams) = self.inner.registry.online_node_streams(&node.alias) else {
            return;
        };
        let Some(info) = streams.iter().find(|s| s.id == stream) else {
            return;
        };
        let has_pub = info
            .publish
            .sessions
            .iter()
            .any(|p| p.id != exclude_session && p.state != RTCPeerConnectionState::Closed);
        let has_sub = info
            .subscribe
            .sessions
            .iter()
            .any(|s| s.state != RTCPeerConnectionState::Closed);
        if has_pub || has_sub {
            return;
        }
        let _ = self.inner.client.delete_stream(node, stream).await;
    }

    async fn collect_pull_hop_sessions_on_source(
        &self,
        src: &NodeHandle,
        dst: &NodeHandle,
        stream: &str,
    ) -> Option<HashSet<String>> {
        let map_server: HashMap<String, NodeHandle> = self
            .inner
            .registry
            .nodes()
            .into_iter()
            .map(|n| (n.alias.clone(), n))
            .collect();
        let map_url_server = self.inner.registry.nodes_by_origin_url();
        let own_streams = self.inner.client.fetch_streams(dst).await.ok()?;
        let mut hops = HashSet::new();
        for info in own_streams.into_iter().filter(|s| s.id == stream) {
            for publish in info.publish.sessions {
                if publish.state == RTCPeerConnectionState::Closed {
                    continue;
                }
                let Some(cascade) = publish.cascade.as_ref() else {
                    continue;
                };
                let resolves_to_src = cascade
                    .source_url
                    .as_deref()
                    .and_then(|url| resolve_cascade_target(url, &map_server, &map_url_server))
                    .is_some_and(|(resolved_src, resolved_stream, _)| {
                        resolved_src.alias == src.alias && resolved_stream == stream
                    });
                if !resolves_to_src {
                    continue;
                }
                let session_id = cascade.session_url.as_deref().and_then(hop_session_id)?;
                hops.insert(session_id);
            }
        }
        if hops.is_empty() {
            return None;
        }
        let online_streams = self.inner.registry.online_streams_by_node();

        let mut peer_aliases: HashSet<String> = self
            .inner
            .intents
            .read()
            .unwrap()
            .values()
            .filter(|track| {
                track.stream == stream && track.src == src.alias && track.dst != dst.alias
            })
            .map(|track| track.dst.clone())
            .collect();
        for (alias, streams) in &online_streams {
            if alias == &dst.alias || alias == &src.alias {
                continue;
            }
            let has_hop = streams.iter().filter(|s| s.id == stream).any(|info| {
                info.publish.sessions.iter().any(|p| {
                    p.state != RTCPeerConnectionState::Closed
                        && p.cascade
                            .as_ref()
                            .and_then(|c| c.source_url.as_deref())
                            .and_then(|url| {
                                resolve_cascade_target(url, &map_server, &map_url_server)
                            })
                            .is_some_and(|(resolved_src, resolved_stream, _)| {
                                resolved_src.alias == src.alias && resolved_stream == stream
                            })
                })
            });
            if has_hop {
                peer_aliases.insert(alias.clone());
            }
        }

        for peer_alias in peer_aliases {
            let peer = map_server.get(&peer_alias)?;
            if !peer.online {
                continue;
            }
            let sibling_active = self
                .get_intent(stream, &peer_alias)
                .is_some_and(|s| s.attempts > 0 || s.was_healthy || s.persistent)
                || online_streams.get(&peer_alias).is_some_and(|streams| {
                    streams.iter().any(|s| {
                        s.id == stream
                            && s.publish
                                .sessions
                                .iter()
                                .any(|p| p.state != RTCPeerConnectionState::Closed)
                    })
                });
            let peer_streams = match self.inner.client.fetch_streams(peer).await {
                Ok(streams) => streams,
                Err(_) if sibling_active => return None,
                Err(_) => continue,
            };
            let mut resolved_any = false;
            for info in peer_streams.into_iter().filter(|s| s.id == stream) {
                for publish in info.publish.sessions {
                    if publish.state == RTCPeerConnectionState::Closed {
                        continue;
                    }
                    let Some(cascade) = publish.cascade.as_ref() else {
                        continue;
                    };
                    let resolves_to_src = cascade
                        .source_url
                        .as_deref()
                        .and_then(|url| resolve_cascade_target(url, &map_server, &map_url_server))
                        .is_some_and(|(resolved_src, resolved_stream, _)| {
                            resolved_src.alias == src.alias && resolved_stream == stream
                        });
                    if !resolves_to_src {
                        continue;
                    }
                    let session_id = cascade.session_url.as_deref().and_then(hop_session_id)?;
                    hops.insert(session_id);
                    resolved_any = true;
                }
            }
            if !resolved_any && sibling_active {
                return None;
            }
        }

        Some(hops)
    }

    async fn close_other_sub(
        &self,
        src: &NodeHandle,
        stream: &str,
        known_hop_sessions: &HashSet<String>,
    ) {
        let Some(streams) = self.inner.registry.online_node_streams(&src.alias) else {
            return;
        };
        for stream_info in streams.into_iter().filter(|s| s.id == stream) {
            for sub in stream_info.subscribe.sessions {
                let is_hop = sub.cascade.is_some() || known_hop_sessions.contains(sub.id.as_str());
                if is_hop {
                    info!(session = %sub.id, "skipping cascade hop during close_other_sub");
                } else if let Err(error) =
                    self.inner.client.delete_session(src, stream, &sub.id).await
                {
                    error!(?error, session = %sub.id, "cascade close_other_sub error");
                }
            }
        }
    }
}

fn pick_cascade_target(candidates: &[NodeHandle], hosting: &HashSet<&str>) -> Option<NodeHandle> {
    candidates
        .iter()
        .filter(|node| !hosting.contains(node.alias.as_str()) && node.sub_max > 0)
        .max_by(|a, b| a.sub_max.cmp(&b.sub_max).then(a.alias.cmp(&b.alias)))
        .cloned()
}

fn issue_error_is_terminal(error: &CascadeIssueError, was_healthy: bool) -> bool {
    was_healthy && matches!(error, CascadeIssueError::SourceStreamGone)
}

fn retry_delay(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(10);
    (CASCADE_RETRY_INITIAL * 2u32.pow(shift)).min(CASCADE_RETRY_MAX)
}

fn hop_session_id(session_url: &str) -> Option<String> {
    let raw = session_url
        .split('?')
        .next()?
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())?;
    api::path::decode_segment(raw).map(|s| s.into_owned())
}

fn has_active_viewers(nodes: &HashMap<String, Vec<Stream>>, alias: &str, stream: &str) -> bool {
    nodes
        .get(alias)
        .and_then(|streams| streams.iter().find(|s| s.id == stream))
        .is_some_and(|s| {
            s.subscribe
                .sessions
                .iter()
                .any(|x| x.state != RTCPeerConnectionState::Closed)
        })
}

/// Resolve a cascade `target_url`/`source_url` to its peer node and decoded
/// stream id. Push cascades use liveman's pinned endpoint
/// (`{public}/api/whip/{alias}/{stream}`); direct addresses use origin matching.
pub(crate) fn resolve_cascade_target(
    target_url: &str,
    map_server: &HashMap<String, NodeHandle>,
    map_url_server: &HashMap<String, NodeHandle>,
) -> Option<(NodeHandle, String, CascadeUrlForm)> {
    let url = Url::parse(target_url).ok()?;
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        [.., "api", "whip", alias, stream] => {
            let alias = api::path::decode_segment(alias)?;
            let stream = api::path::decode_segment(stream)?.into_owned();
            map_server
                .get(alias.as_ref())
                .cloned()
                .map(|node| (node, stream, CascadeUrlForm::Pinned))
        }
        _ => {
            let (prefix_len, node) = map_url_server
                .iter()
                .filter_map(|(base, node)| {
                    let base_url = Url::parse(base).ok()?;
                    if base_url.scheme() != url.scheme()
                        || base_url.host_str() != url.host_str()
                        || base_url.port_or_known_default() != url.port_or_known_default()
                    {
                        return None;
                    }
                    let base_segments: Vec<&str> = base_url
                        .path_segments()?
                        .filter(|segment| !segment.is_empty())
                        .collect();
                    if segments.len() != base_segments.len() + 2
                        || segments.get(..base_segments.len())? != base_segments.as_slice()
                    {
                        return None;
                    }
                    Some((base_segments.len(), node.clone()))
                })
                .max_by_key(|(prefix_len, _)| *prefix_len)?;
            if !matches!(segments[prefix_len], "whip" | "whep") {
                return None;
            }
            let stream = api::path::decode_segment(segments[prefix_len + 1])?.into_owned();
            Some((node, stream, CascadeUrlForm::Direct))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::NodeKind;

    fn node(alias: &str, url: &str, sub_max: u16) -> NodeHandle {
        NodeHandle {
            alias: alias.into(),
            token: String::new(),
            url: url.into(),
            kind: NodeKind::Static,
            mode: UpdateMode::Sse,
            pub_max: u16::MAX,
            sub_max,
            online: true,
        }
    }

    fn maps() -> (HashMap<String, NodeHandle>, HashMap<String, NodeHandle>) {
        let cloud = node("cloud", "http://127.0.0.1:7782", u16::MAX);
        (
            HashMap::from([("cloud".into(), cloud.clone())]),
            HashMap::from([(cloud.url.clone(), cloud)]),
        )
    }

    #[test]
    fn pick_target_prefers_largest_sub_max_and_skips_zero() {
        let all = vec![
            node("edge0", "http://127.0.0.1:1", 1),
            node("stranger", "http://127.0.0.1:2", 0),
            node("cloud-a", "http://127.0.0.1:3", 100),
            node("cloud-b", "http://127.0.0.1:4", 100),
        ];
        let hosting = HashSet::from(["edge0"]);
        assert_eq!(
            pick_cascade_target(&all, &hosting).unwrap().alias,
            "cloud-b"
        );

        let only_zero = vec![
            node("edge0", "http://127.0.0.1:1", 1),
            node("stranger", "http://127.0.0.1:2", 0),
        ];
        assert!(pick_cascade_target(&only_zero, &hosting).is_none());
    }

    #[test]
    fn hop_session_id_and_resolve_cascade_target_decode_segments() {
        assert_eq!(
            hop_session_id("http://127.0.0.1:7780/session/cam0/s%251?foo=1"),
            Some("s%1".into())
        );
        assert_eq!(hop_session_id("http://127.0.0.1:7780/"), None);

        let (map_server, map_url_server) = maps();
        let pinned = format!(
            "http://127.0.0.1:8890{}",
            api::path::whip_with_node("%63am1", "cloud")
        );
        let (target, stream, form) =
            resolve_cascade_target(&pinned, &map_server, &map_url_server).unwrap();
        assert_eq!(target.alias, "cloud");
        assert_eq!(stream, "%63am1");
        assert_eq!(form, CascadeUrlForm::Pinned);

        let prefixed = format!(
            "http://127.0.0.1:8890/liveman{}",
            api::path::whip_with_node("%63am1", "cloud")
        );
        let (target, stream, form) =
            resolve_cascade_target(&prefixed, &map_server, &map_url_server).unwrap();
        assert_eq!(target.alias, "cloud");
        assert_eq!(stream, "%63am1");
        assert_eq!(form, CascadeUrlForm::Pinned);

        let direct = resolve_cascade_target(
            "http://127.0.0.1:7782/whep/%2563am1",
            &map_server,
            &map_url_server,
        )
        .unwrap();
        assert_eq!(direct.0.alias, "cloud");
        assert_eq!(direct.1, "%63am1");
        assert_eq!(direct.2, CascadeUrlForm::Direct);

        let prefixed_node = node("prefixed", "http://127.0.0.1:7782/live777", 1);
        let prefixed_url = HashMap::from([(prefixed_node.url.clone(), prefixed_node)]);
        let direct = resolve_cascade_target(
            "http://127.0.0.1:7782/live777/whep/%2563am1",
            &HashMap::new(),
            &prefixed_url,
        )
        .unwrap();
        assert_eq!(direct.0.alias, "prefixed");
        assert_eq!(direct.1, "%63am1");
        assert_eq!(direct.2, CascadeUrlForm::Direct);

        let utf8 = node("edge 0", "http://127.0.0.1:7782", 1);
        let utf8_server = HashMap::from([("edge 0".into(), utf8.clone())]);
        let utf8_url = HashMap::from([(utf8.url.clone(), utf8)]);
        let utf8_target = format!(
            "http://127.0.0.1:8890{}",
            api::path::whip_with_node("摄像头", "edge 0")
        );
        let (target, stream, form) =
            resolve_cascade_target(&utf8_target, &utf8_server, &utf8_url).unwrap();
        assert_eq!(target.alias, "edge 0");
        assert_eq!(stream, "摄像头");
        assert_eq!(form, CascadeUrlForm::Pinned);
    }

    #[test]
    fn retry_delay_doubles_with_cap() {
        assert_eq!(retry_delay(1), CASCADE_RETRY_INITIAL);
        assert_eq!(retry_delay(2), CASCADE_RETRY_INITIAL * 2);
        assert_eq!(retry_delay(100), CASCADE_RETRY_MAX);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn internal_cascade_token_uses_stable_stream_subject_and_write_scope() {
        use axum::{Router, extract::Request, middleware, routing::post};
        use std::sync::{Arc, Mutex};

        let mut config = Config::default();
        config.database.url = "sqlite::memory:".into();
        config.auth.secret = "unit-test-secret".into();
        config.auth.tokens = vec!["static-token".into()];
        let db = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let coordinator = CascadeCoordinator::new(
            config.clone(),
            NodeRegistry::new(),
            NodeClient::new(reqwest::Client::new(), reqwest::Client::new()),
            ClusterState::new(db.connection.clone()),
        );
        let token = coordinator.internal_cascade_token("room-1").unwrap();
        let seen = Arc::new(Mutex::new(None::<Claims>));
        let seen_handler = seen.clone();
        let app = Router::new()
            .route(
                api::path::route::WHIP_WITH_NODE,
                post(move |req: Request| {
                    let seen = seen_handler.clone();
                    async move {
                        *seen.lock().unwrap() = req.extensions().get::<Claims>().cloned();
                        http::StatusCode::OK
                    }
                }),
            )
            .layer(middleware::from_fn(auth::access::access_middleware))
            .layer(middleware::from_fn_with_state(
                auth::AuthState::new(config.auth.secret, config.auth.tokens),
                auth::validate_middleware,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let resp = reqwest::Client::new()
            .post(format!(
                "http://{addr}{}",
                api::path::whip_with_node("room-1", "edge0")
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        server.abort();
        assert_eq!(resp.status(), http::StatusCode::OK);
        let claims = seen.lock().unwrap().clone().unwrap();
        assert_eq!(claims.id, "room-1");
        assert_eq!(claims.mode, 2);
        assert_eq!(claims.sub.as_deref(), Some("liveman-cascade:room-1"));
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn stale_supervisor_results_cannot_delete_or_overwrite_new_generation() {
        let mut config = Config::default();
        config.database.url = "sqlite::memory:".into();
        config.database.max_connections = 1;
        let db = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let cluster = ClusterState::new(db.connection.clone());
        let coordinator = CascadeCoordinator::new(
            config,
            NodeRegistry::new(),
            NodeClient::new(reqwest::Client::new(), reqwest::Client::new()),
            cluster.clone(),
        );
        let generation = cluster
            .put_cascade_intent("room", "new-src", "dst", None)
            .await
            .unwrap();
        let current = CascadeTrack::new("room".into(), "new-src".into(), "dst".into())
            .with_shared(false, generation.clone());
        coordinator
            .inner
            .intents
            .write()
            .unwrap()
            .insert(current.key(), current);

        let mut stale = CascadeTrack::new("room".into(), "old-src".into(), "dst".into())
            .with_shared(false, "stale-generation".into());
        stale.subs_closed = true;
        stale.was_healthy = true;
        stale.attempts = 4;
        stale.idle_since = Some(Instant::now() - Duration::from_secs(60));
        coordinator.update_supervisor_progress(&stale);
        coordinator.update_idle(&stale);

        let current = coordinator.get_intent("room", "dst").unwrap();
        assert_eq!(current.src, "new-src");
        assert_eq!(
            current.synced_generation.as_deref(),
            Some(generation.as_str())
        );
        assert!(!current.subs_closed);
        assert!(!current.was_healthy);
        assert_eq!(current.attempts, 0);
        assert!(current.idle_since.is_none());

        assert!(!coordinator.remove_shared_if_unmodified(&stale, false).await);
        assert!(
            cluster
                .cascade_intent("room", "dst")
                .await
                .unwrap()
                .is_some()
        );
        let current = coordinator.get_intent("room", "dst").unwrap();
        assert_eq!(current.src, "new-src");
        assert_eq!(
            current.synced_generation.as_deref(),
            Some(generation.as_str())
        );
        assert!(!current.subs_closed);
        assert!(!current.was_healthy);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn push_health_does_not_use_previous_source_hop() {
        let session =
            |id: &str, cascade: Option<api::response::CascadeInfo>| api::response::Session {
                id: id.into(),
                created_at: 1,
                leave_at: 0,
                state: RTCPeerConnectionState::Connected,
                cascade,
                has_data_channel: false,
                stats: Default::default(),
            };
        let stream = |publish: Vec<api::response::Session>,
                      subscribe: Vec<api::response::Session>| Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: publish,
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: subscribe,
            },
            codecs: vec![],
            provisioned: false,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        };

        let registry = NodeRegistry::new();
        for (alias, url) in [
            ("old-src", "http://127.0.0.1:7780"),
            ("new-src", "http://127.0.0.1:7781"),
            ("dst", "http://127.0.0.1:7782"),
        ] {
            registry.upsert_node(
                alias.into(),
                crate::node::NodeSpec {
                    token: String::new(),
                    kind: NodeKind::Static,
                    url: url.into(),
                    mode: UpdateMode::Sse,
                    pub_max: None,
                    sub_max: Some(10),
                },
            );
            registry.set_online(alias, true, None);
        }
        let old_hop = api::response::CascadeInfo {
            source_url: None,
            target_url: Some("http://liveman.test/liveman/api/whip/dst/room".into()),
            session_url: Some("http://liveman.test/liveman/session/room/pub-old".into()),
        };
        registry
            .apply_snapshot(
                "old-src",
                vec![stream(vec![], vec![session("old-hop", Some(old_hop))])],
            )
            .unwrap();
        registry
            .apply_snapshot(
                "new-src",
                vec![stream(vec![], vec![session("direct-viewer", None)])],
            )
            .unwrap();
        registry
            .apply_snapshot("dst", vec![stream(vec![session("pub-old", None)], vec![])])
            .unwrap();

        let mut config = Config::default();
        config.database.url = "sqlite::memory:".into();
        config.cascade.mode = CascadeMode::Push;
        config.cascade.close_other_sub = true;
        let db = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let coordinator = CascadeCoordinator::new(
            config,
            registry.clone(),
            NodeClient::new(reqwest::Client::new(), reqwest::Client::new()),
            ClusterState::new(db.connection.clone()),
        );
        let old_src = registry.node("old-src").unwrap();
        let new_src = registry.node("new-src").unwrap();
        let dst = registry.node("dst").unwrap();
        assert!(
            coordinator
                .hop_health(&CascadeMode::Push, &old_src, &dst, "room")
                .0
        );
        assert!(
            !coordinator
                .hop_health(&CascadeMode::Push, &new_src, &dst, "room")
                .0
        );

        let mut track = CascadeTrack::new("room".into(), "new-src".into(), "dst".into())
            .with_shared(false, "generation".into());
        track.next_attempt = Instant::now() + Duration::from_secs(60);
        let outcome = coordinator.supervise_intent(&mut track).await;
        assert!(matches!(outcome, IntentOutcome::Keep));
        assert!(!track.subs_closed);
        assert!(!track.was_healthy);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn multi_destination_tracks_draining_hop_and_spares_sibling_pull_hop() {
        use std::sync::{Arc, Mutex};

        let src_deleted = Arc::new(Mutex::new(Vec::<String>::new()));
        let src_deleted_handler = src_deleted.clone();
        let src_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let src_addr = src_listener.local_addr().unwrap();
        let src_server = tokio::spawn(async move {
            axum::serve(
                src_listener,
                axum::Router::new().route(
                    "/session/room/{session}",
                    axum::routing::delete(
                        move |axum::extract::Path(session): axum::extract::Path<String>| {
                            let deleted = src_deleted_handler.clone();
                            async move {
                                deleted.lock().unwrap().push(session);
                                http::StatusCode::NO_CONTENT
                            }
                        },
                    ),
                ),
            )
            .await
            .unwrap();
        });

        let session =
            |id: &str, cascade: Option<api::response::CascadeInfo>| api::response::Session {
                id: id.into(),
                created_at: 1,
                leave_at: 0,
                state: RTCPeerConnectionState::Connected,
                cascade,
                has_data_channel: false,
                stats: Default::default(),
            };
        let pull_stream = |pub_id: &str, hop_id: &str, viewer_id: Option<&str>| Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session(
                    pub_id,
                    Some(api::response::CascadeInfo {
                        source_url: Some(format!("http://{src_addr}/whep/room")),
                        target_url: None,
                        session_url: Some(format!("http://{src_addr}/session/room/{hop_id}")),
                    }),
                )],
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: viewer_id
                    .map(|v| vec![session(v, None)])
                    .unwrap_or_default(),
            },
            codecs: vec![],
            provisioned: false,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        };

        let old_streams = vec![pull_stream("pub-old", "hop-old", Some("viewer-old"))];
        let old_resp = old_streams.clone();
        let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_addr = old_listener.local_addr().unwrap();
        let old_server = tokio::spawn(async move {
            axum::serve(
                old_listener,
                axum::Router::new().route(
                    "/api/streams/",
                    axum::routing::get(move || {
                        let body = old_resp.clone();
                        async move { axum::Json(body) }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let new_streams = vec![
            pull_stream("pub-stale", "hop-stale", None),
            pull_stream("pub-new", "hop-new", Some("viewer-new")),
        ];
        let new_resp = new_streams.clone();
        let new_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new_addr = new_listener.local_addr().unwrap();
        let new_server = tokio::spawn(async move {
            axum::serve(
                new_listener,
                axum::Router::new().route(
                    "/api/streams/",
                    axum::routing::get(move || {
                        let body = new_resp.clone();
                        async move { axum::Json(body) }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let mut config = Config::default();
        config.database.url = "sqlite::memory:".into();
        config.database.max_connections = 1;
        config.cascade.mode = CascadeMode::Pull;
        config.cascade.close_other_sub = true;
        config.cascade.maximum_idle_time = 0;
        let db = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let registry = NodeRegistry::new();
        for (alias, url, sub_max) in [
            ("src", format!("http://{src_addr}"), Some(10)),
            ("old", format!("http://{old_addr}"), Some(0)),
            ("new", format!("http://{new_addr}"), Some(10)),
        ] {
            registry.upsert_node(
                alias.into(),
                crate::node::NodeSpec {
                    token: String::new(),
                    kind: NodeKind::Static,
                    url,
                    mode: UpdateMode::Sse,
                    pub_max: None,
                    sub_max,
                },
            );
            registry.set_online(alias, true, None);
        }
        registry
            .apply_snapshot(
                "src",
                vec![Stream {
                    id: "room".into(),
                    created_at: 1,
                    publish: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![session("publisher", None)],
                    },
                    subscribe: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![
                            session("direct-viewer", None),
                            session("hop-old", None),
                            session("hop-stale", None),
                            session("hop-new", None),
                        ],
                    },
                    codecs: vec![],
                    provisioned: false,
                    on_demand: false,
                    stats: Default::default(),
                    stats_scope: Default::default(),
                    cables: vec![],
                }],
            )
            .unwrap();
        registry.apply_snapshot("old", old_streams).unwrap();
        registry.apply_snapshot("new", new_streams).unwrap();

        let cluster = ClusterState::new(db.connection.clone());
        let coordinator = CascadeCoordinator::new(
            config,
            registry.clone(),
            NodeClient::new(reqwest::Client::new(), reqwest::Client::new()),
            cluster.clone(),
        );
        coordinator
            .put_explicit_intent("room".into(), "src".into(), "old".into(), Some(false))
            .await
            .unwrap();
        let current_hosts = [registry.node("src").unwrap()];
        let dst = coordinator
            .allocate_destination(&current_hosts, &current_hosts, "room")
            .await
            .unwrap();
        assert_eq!(dst.alias, "new");
        // Both `(room, old)` and `(room, new)` remain tracked simultaneously.
        assert_eq!(cluster.cascade_intents().await.unwrap().len(), 2);

        let mut new_track = coordinator.get_intent("room", "new").unwrap();
        let outcome = coordinator.supervise_intent(&mut new_track).await;
        assert!(matches!(outcome, IntentOutcome::Keep));
        assert!(new_track.subs_closed);
        assert_eq!(
            *src_deleted.lock().unwrap(),
            vec!["direct-viewer".to_string()]
        );

        src_server.abort();
        old_server.abort();
        new_server.abort();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn supervise_intent_syncs_peer_generation_and_preserves_retry_backoff() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let issue_calls = Arc::new(AtomicUsize::new(0));
        let issue_calls_handler = issue_calls.clone();
        let src_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let src_addr = src_listener.local_addr().unwrap();
        let src_server = tokio::spawn(async move {
            axum::serve(
                src_listener,
                axum::Router::new().route(
                    "/api/cascade/room",
                    axum::routing::post(move || {
                        let calls = issue_calls_handler.clone();
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                            http::StatusCode::NO_CONTENT
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let mut config = Config::default();
        config.database.url = "sqlite::memory:".into();
        config.database.max_connections = 1;
        config.cascade.mode = CascadeMode::Pull;
        let db = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let registry = NodeRegistry::new();
        for (alias, url) in [
            ("old-src", format!("http://{src_addr}")),
            ("new-src", "http://127.0.0.1:7781".into()),
            ("dst", format!("http://{src_addr}")),
        ] {
            registry.upsert_node(
                alias.into(),
                crate::node::NodeSpec {
                    token: String::new(),
                    kind: NodeKind::Static,
                    url,
                    mode: UpdateMode::Sse,
                    pub_max: None,
                    sub_max: Some(10),
                },
            );
            registry.set_online(alias, true, None);
        }

        let cluster = ClusterState::new(db.connection.clone());
        let coordinator = CascadeCoordinator::new(
            config,
            registry.clone(),
            NodeClient::new(reqwest::Client::new(), reqwest::Client::new()),
            cluster.clone(),
        );
        let gen_1 = cluster
            .put_cascade_intent("room", "old-src", "dst", Some(false))
            .await
            .unwrap();
        coordinator.sync_local_intent("room".into(), "old-src".into(), "dst".into(), false, gen_1);
        let gen_2 = cluster
            .put_cascade_intent("room", "old-src", "dst", Some(true))
            .await
            .unwrap();

        let mut track = coordinator.get_intent("room", "dst").unwrap();
        let outcome = coordinator.supervise_intent(&mut track).await;
        assert!(matches!(outcome, IntentOutcome::Keep));
        coordinator.update_supervisor_progress(&track);
        assert_eq!(issue_calls.load(Ordering::SeqCst), 1);

        let synced = coordinator.get_intent("room", "dst").unwrap();
        assert_eq!(synced.synced_generation.as_deref(), Some(gen_2.as_str()));
        assert!(synced.persistent);
        assert_eq!(synced.attempts, 1);
        assert!(synced.next_attempt > Instant::now());

        let mut retry_track = synced;
        let second_outcome = coordinator.supervise_intent(&mut retry_track).await;
        assert!(matches!(second_outcome, IntentOutcome::Keep));
        coordinator.update_supervisor_progress(&retry_track);
        assert_eq!(issue_calls.load(Ordering::SeqCst), 1);

        registry
            .apply_snapshot(
                "dst",
                vec![Stream {
                    id: "room".into(),
                    created_at: 1,
                    publish: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![api::response::Session {
                            id: "pub-new".into(),
                            created_at: 1,
                            leave_at: 0,
                            state: RTCPeerConnectionState::Connected,
                            cascade: Some(api::response::CascadeInfo {
                                source_url: Some("http://127.0.0.1:7781/whep/room".into()),
                                target_url: None,
                                session_url: None,
                            }),
                            has_data_channel: false,
                            stats: Default::default(),
                        }],
                    },
                    subscribe: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![],
                    },
                    codecs: vec![],
                    provisioned: false,
                    on_demand: false,
                    stats: Default::default(),
                    stats_scope: Default::default(),
                    cables: vec![],
                }],
            )
            .unwrap();
        let gen_3 = cluster
            .put_cascade_intent("room", "new-src", "dst", Some(true))
            .await
            .unwrap();
        let mut stale_src = coordinator.get_intent("room", "dst").unwrap();
        stale_src.next_attempt = Instant::now();
        let switch_outcome = coordinator.supervise_intent(&mut stale_src).await;
        assert!(matches!(switch_outcome, IntentOutcome::Keep));
        coordinator.update_supervisor_progress(&stale_src);
        assert_eq!(issue_calls.load(Ordering::SeqCst), 1);

        let switched = coordinator.get_intent("room", "dst").unwrap();
        assert_eq!(switched.src, "new-src");
        assert_eq!(switched.synced_generation.as_deref(), Some(gen_3.as_str()));
        assert!(switched.was_healthy);
        assert_eq!(switched.attempts, 0);

        src_server.abort();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn delete_explicit_intent_uses_authoritative_generation_and_tears_down_current_source() {
        use std::sync::{Arc, Mutex};

        let deleted_sessions = Arc::new(Mutex::new(Vec::<String>::new()));
        let deleted_handler = deleted_sessions.clone();
        let dst_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dst_addr = dst_listener.local_addr().unwrap();
        let dst_server = tokio::spawn(async move {
            axum::serve(
                dst_listener,
                axum::Router::new().route(
                    "/session/room/{session}",
                    axum::routing::delete(
                        move |axum::extract::Path(session): axum::extract::Path<String>| {
                            let deleted = deleted_handler.clone();
                            async move {
                                deleted.lock().unwrap().push(session);
                                http::StatusCode::NO_CONTENT
                            }
                        },
                    ),
                ),
            )
            .await
            .unwrap();
        });

        let mut config = Config::default();
        config.database.url = "sqlite::memory:".into();
        config.database.max_connections = 1;
        config.cascade.mode = CascadeMode::Pull;
        let db = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let registry = NodeRegistry::new();
        for (alias, url) in [
            ("old-src", "http://127.0.0.1:7780".into()),
            ("new-src", "http://127.0.0.1:7781".into()),
            ("dst", format!("http://{dst_addr}")),
        ] {
            registry.upsert_node(
                alias.into(),
                crate::node::NodeSpec {
                    token: String::new(),
                    kind: NodeKind::Static,
                    url,
                    mode: UpdateMode::Sse,
                    pub_max: None,
                    sub_max: Some(10),
                },
            );
            registry.set_online(alias, true, None);
        }
        registry
            .apply_snapshot(
                "dst",
                vec![Stream {
                    id: "room".into(),
                    created_at: 1,
                    publish: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![api::response::Session {
                            id: "hop-new".into(),
                            created_at: 1,
                            leave_at: 0,
                            state: RTCPeerConnectionState::Connected,
                            cascade: Some(api::response::CascadeInfo {
                                source_url: Some("http://127.0.0.1:7781/whep/room".into()),
                                target_url: None,
                                session_url: None,
                            }),
                            has_data_channel: false,
                            stats: Default::default(),
                        }],
                    },
                    subscribe: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![],
                    },
                    codecs: vec![],
                    provisioned: false,
                    on_demand: false,
                    stats: Default::default(),
                    stats_scope: Default::default(),
                    cables: vec![],
                }],
            )
            .unwrap();

        let cluster = ClusterState::new(db.connection.clone());
        let coordinator = CascadeCoordinator::new(
            config,
            registry,
            NodeClient::new(reqwest::Client::new(), reqwest::Client::new()),
            cluster.clone(),
        );
        let gen_1 = cluster
            .put_cascade_intent("room", "old-src", "dst", Some(true))
            .await
            .unwrap();
        coordinator.sync_local_intent("room".into(), "old-src".into(), "dst".into(), true, gen_1);
        cluster
            .put_cascade_intent("room", "new-src", "dst", Some(true))
            .await
            .unwrap();

        coordinator
            .delete_explicit_intent("room", "dst")
            .await
            .unwrap();

        assert!(
            cluster
                .cascade_intent("room", "dst")
                .await
                .unwrap()
                .is_none()
        );
        assert!(coordinator.get_intent("room", "dst").is_none());
        assert_eq!(
            *deleted_sessions.lock().unwrap(),
            vec!["hop-new".to_string()]
        );

        dst_server.abort();
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn wait_for_destination_stream_waits_for_current_source_hop() {
        let mut config = Config::default();
        config.database.url = "sqlite::memory:".into();
        config.database.max_connections = 1;
        config.cascade.mode = CascadeMode::Pull;
        let db = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let registry = NodeRegistry::new();
        for (alias, url) in [
            ("old-src", "http://127.0.0.1:7780"),
            ("new-src", "http://127.0.0.1:7781"),
            ("dst", "http://127.0.0.1:7782"),
        ] {
            registry.upsert_node(
                alias.into(),
                crate::node::NodeSpec {
                    token: String::new(),
                    kind: NodeKind::Static,
                    url: url.into(),
                    mode: UpdateMode::Sse,
                    pub_max: None,
                    sub_max: Some(10),
                },
            );
            registry.set_online(alias, true, None);
        }
        let dst_snapshot = |source_url: &str, session_id: &str| {
            vec![Stream {
                id: "room".into(),
                created_at: 1,
                publish: api::response::PubSub {
                    leave_at: 0,
                    sessions: vec![api::response::Session {
                        id: session_id.into(),
                        created_at: 1,
                        leave_at: 0,
                        state: RTCPeerConnectionState::Connected,
                        cascade: Some(api::response::CascadeInfo {
                            source_url: Some(source_url.into()),
                            target_url: None,
                            session_url: None,
                        }),
                        has_data_channel: false,
                        stats: Default::default(),
                    }],
                },
                subscribe: api::response::PubSub {
                    leave_at: 0,
                    sessions: vec![],
                },
                codecs: vec![],
                provisioned: false,
                on_demand: false,
                stats: Default::default(),
                stats_scope: Default::default(),
                cables: vec![],
            }]
        };
        registry
            .apply_snapshot(
                "dst",
                dst_snapshot("http://127.0.0.1:7780/whep/room", "pub-old"),
            )
            .unwrap();

        let cluster = ClusterState::new(db.connection.clone());
        let coordinator = CascadeCoordinator::new(
            config,
            registry.clone(),
            NodeClient::new(reqwest::Client::new(), reqwest::Client::new()),
            cluster.clone(),
        );
        let gen_1 = cluster
            .put_cascade_intent("room", "old-src", "dst", Some(true))
            .await
            .unwrap();
        coordinator.sync_local_intent("room".into(), "old-src".into(), "dst".into(), true, gen_1);
        cluster
            .put_cascade_intent("room", "new-src", "dst", Some(true))
            .await
            .unwrap();

        let waiter = coordinator.clone();
        let mut handle =
            tokio::spawn(async move { waiter.wait_for_destination_stream("room", "dst").await });
        assert!(
            tokio::time::timeout(Duration::from_millis(80), &mut handle)
                .await
                .is_err(),
            "wait_for_destination_stream returned early on stale old-src hop"
        );

        registry
            .apply_snapshot(
                "dst",
                dst_snapshot("http://127.0.0.1:7781/whep/room", "pub-new"),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("wait_for_destination_stream did not complete after new-src hop became healthy")
            .unwrap();
    }
}
