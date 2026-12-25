use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Error, Result, anyhow};
use http::header;
use serde::{Deserialize, Serialize};
use tracing::{debug, error, trace, warn};

use api::response::Stream;

use crate::config::UpdateMode;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Server {
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub url: String,
    #[serde(default = "u16_max_value")]
    pub sub_max: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Node {
    pub token: String,
    pub kind: NodeKind,
    pub url: String,
    pub mode: UpdateMode,
    /// Liveman-side per-stream subscriber capacity from `[[nodes]] sub_max`
    /// (`None` = unlimited).
    pub sub_max: Option<u16>,
    /// Whether the node is currently reachable: poll-mode nodes are marked
    /// by their `/api/streams/` poll result, SSE nodes by their stream
    /// connection, and net4mqtt nodes by discovery presence.
    pub online: bool,
    pub accepting: bool,
    pub max_peer_connections: Option<u32>,
    pub last_seen_at: Option<i64>,

    streams: Vec<Stream>,
    /// Round-trip of the last successful node contact: the poll RTT for
    /// poll-mode nodes, the SSE connect handshake RTT for SSE nodes, or
    /// the `/api/info` fetch RTT whenever the build info is refreshed.
    pub duration: Option<Duration>,
    /// Build/version info fetched from the node's `GET /api/info` by
    /// `tick::node_info_check`; `None` until the first successful fetch.
    pub info: Option<api::response::ServerInfo>,
    /// When `info` was last fetched. Cleared on offline transitions so a
    /// node that restarts (possibly into a new build) is re-fetched on its
    /// next contact instead of waiting out the refresh TTL.
    #[serde(skip)]
    pub info_fetched_at: Option<Instant>,
    /// Set only after an authoritative stream snapshot has been applied.
    /// Stored as a monotonic `Instant` so clock skew or NTP steps never
    /// distort snapshot age calculations.
    #[serde(skip)]
    snapshot_received_at: Option<Instant>,
}

impl Default for Node {
    fn default() -> Self {
        Self {
            token: String::new(),
            kind: NodeKind::default(),
            url: String::new(),
            mode: UpdateMode::default(),
            sub_max: None,
            online: false,
            accepting: true,
            max_peer_connections: None,
            last_seen_at: None,
            streams: Vec::new(),
            duration: None,
            info: None,
            info_fetched_at: None,
            snapshot_received_at: None,
        }
    }
}

impl Node {
    pub fn new(token: String, kind: NodeKind, url: String, mode: UpdateMode) -> Self {
        Self {
            token,
            kind,
            url,
            mode,
            ..Default::default()
        }
    }

    pub fn peer_connection_count(&self) -> u32 {
        self.streams
            .iter()
            .flat_map(|stream| {
                stream
                    .publish
                    .sessions
                    .iter()
                    .chain(&stream.subscribe.sessions)
            })
            .filter(|session| session.state != api::response::RTCPeerConnectionState::Closed)
            .count() as u32
    }

    pub fn active_stream_count(&self) -> u32 {
        self.streams
            .iter()
            .filter(|stream| {
                stream
                    .publish
                    .sessions
                    .iter()
                    .chain(&stream.subscribe.sessions)
                    .any(|session| session.state != api::response::RTCPeerConnectionState::Closed)
            })
            .count() as u32
    }

    pub fn ingress_bps(&self) -> u64 {
        self.streams
            .iter()
            .map(|stream| stream.stats.publish.bitrate)
            .sum()
    }

    pub fn egress_bps(&self) -> u64 {
        self.streams
            .iter()
            .map(|stream| stream.stats.subscribe.bitrate)
            .sum()
    }
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    #[default]
    #[serde(rename = "static")]
    Static,
    #[serde(rename = "manual")]
    Manual,
    #[serde(rename = "net4mqtt")]
    Net4mqtt,
}

impl From<Server> for (String, Node) {
    fn from(s: Server) -> Self {
        (
            s.alias,
            Node {
                token: s.token,
                url: s.url,
                ..Default::default()
            },
        )
    }
}

impl From<(String, Node)> for Server {
    fn from(r: (String, Node)) -> Self {
        let (k, v) = r;
        Self {
            alias: k,
            token: v.token,
            url: v.url,
            sub_max: v.sub_max.unwrap_or(u16::MAX),
        }
    }
}

impl Default for Server {
    fn default() -> Self {
        Server {
            alias: String::default(),
            token: String::default(),
            url: String::default(),
            sub_max: u16::MAX,
        }
    }
}

impl Hash for Server {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.alias.hash(state);
    }
}

fn u16_max_value() -> u16 {
    u16::MAX
}

/// How long an unconfirmed eager WHEP record (`pending_subs`) keeps counting
/// against capacity: comfortably longer than one SSE/stats snapshot cadence,
/// so a record whose confirmation never arrives (dead session) eventually
/// stops blocking capacity.
const PENDING_SUB_TTL: Duration = Duration::from_secs(10);

/// Eager WHEP session records awaiting snapshot confirmation:
/// session path -> (alias, stream, recorded at).
type PendingSubs = Arc<RwLock<HashMap<String, (String, String, Instant)>>>;

#[derive(Clone)]
pub struct Storage {
    list: Arc<RwLock<HashMap<String, Node>>>,
    /// Last poll-mode refresh. Shared across clones (axum hands every
    /// request a fresh `Storage` clone) so the throttle actually throttles.
    time: Arc<std::sync::Mutex<Instant>>,
    client: reqwest::Client,
    stream: Arc<RwLock<HashMap<String, Vec<String>>>>,
    /// WHEP sessions recorded eagerly on the proxy path but not yet
    /// confirmed by a node snapshot: session path -> (alias, stream, when).
    /// Capacity accounting overlays these on the snapshot-stale subscribe
    /// counts so a burst of viewers inside one snapshot window cannot
    /// oversubscribe a capped node. An entry is dropped once a snapshot
    /// confirms it (the snapshot counts it authoritatively), on
    /// `session_remove`, or when it ages past `PENDING_SUB_TTL` — a fresh
    /// unconfirmed entry must survive *stale* snapshot applies (a stats-tick
    /// snapshot generated just before the session existed would otherwise
    /// erase the record and reopen the oversubscribe window).
    pending_subs: PendingSubs,
    update_lock: Arc<tokio::sync::Mutex<()>>,
    /// Desired cascade hops, keyed by stream. The supervisor
    /// (`route::cascade::cascade_supervisor`) converges the actual hop to
    /// each intent and the reaper (`tick::cascade_check`) tears intents
    /// down; inserts notify `cascade_notify` so the first establishment
    /// attempt is immediate instead of waiting for a tick.
    cascade_intents: Arc<RwLock<HashMap<String, CascadeIntent>>>,
    cascade_notify: Arc<tokio::sync::Notify>,
    /// Wakes `tick::node_info_check` when a node comes online without a
    /// fresh build-info fetch, so the dashboard shows its version
    /// immediately instead of waiting for a tick.
    info_notify: Arc<tokio::sync::Notify>,
    /// Bumped on every mutation that can change the merged streams view
    /// (snapshot applies, eager stream-index writes). The browser-facing
    /// SSE handler (`route::stream::sse`) subscribes to it; a `watch` keeps
    /// bursts coalesced into a single wakeup instead of queueing per write.
    change_version: Arc<tokio::sync::watch::Sender<u64>>,
}

/// A desired inter-node cascade hop for one stream. Nodes are referenced by
/// alias and resolved fresh on every supervisor pass, so node re-registration
/// (changed URL/token) does not strand the intent.
#[derive(Debug, Clone)]
pub struct CascadeIntent {
    pub stream: String,
    pub src: String,
    pub dst: String,
    /// Whether the one-time `close_other_sub` cleanup already ran for this
    /// hop. Runs once per intent, right after the hop first establishes.
    pub subs_closed: bool,
    /// Consecutive issue attempts since the hop was last seen healthy; drives
    /// the retry backoff.
    pub attempts: u32,
    /// Earliest time the next (re)issue is allowed.
    pub next_attempt: Instant,
    /// Since when the destination has had no viewers, maintained by the idle
    /// reaper (`tick::cascade_check`). While set, the supervisor does not
    /// re-establish a dead hop — nobody is watching — which prevents a
    /// create/destroy thrash loop with the destination's auto_delete_whep.
    /// Once it exceeds `cascade.maximum_idle_time` the intent is torn down.
    pub idle_since: Option<Instant>,
    /// Whether the hop was ever seen healthy. Once healthy, a later death
    /// with no viewers watching must not be re-established (the hop dying
    /// dropped everyone); the gate keys off this rather than `attempts`,
    /// because a healthy observation resets the attempt counter.
    pub was_healthy: bool,
}

impl CascadeIntent {
    pub fn new(stream: String, src: String, dst: String) -> Self {
        Self {
            stream,
            src,
            dst,
            subs_closed: false,
            attempts: 0,
            next_attempt: Instant::now(),
            idle_since: None,
            was_healthy: false,
        }
    }
}

impl Storage {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            list: Arc::new(RwLock::new(HashMap::new())),
            // Backdated so the first poll-mode refresh runs immediately
            // instead of waiting out a full throttle window.
            time: Arc::new(std::sync::Mutex::new(
                Instant::now() - Duration::from_secs(4),
            )),
            client,
            stream: Arc::new(RwLock::new(HashMap::new())),
            pending_subs: Arc::new(RwLock::new(HashMap::new())),
            update_lock: Arc::new(tokio::sync::Mutex::new(())),
            cascade_intents: Arc::new(RwLock::new(HashMap::new())),
            cascade_notify: Arc::new(tokio::sync::Notify::new()),
            info_notify: Arc::new(tokio::sync::Notify::new()),
            change_version: Arc::new(tokio::sync::watch::channel(0).0),
        }
    }

    pub fn get_map_nodes_mut(&self) -> Arc<RwLock<HashMap<String, Node>>> {
        self.list.clone()
    }

    pub fn get_map_nodes(&self) -> HashMap<String, Node> {
        //self.list.read().unwrap_or_default().clone()
        self.list.read().unwrap().clone()
    }

    pub fn get_cluster(&self) -> Vec<Server> {
        self.list
            .read()
            .unwrap()
            .clone()
            .into_iter()
            .map(|x| x.into())
            .collect()
    }

    pub fn get_map_server(&self) -> HashMap<String, Server> {
        self.list
            .read()
            .unwrap()
            .clone()
            .into_iter()
            .map(|(k, v)| (k.clone(), (k, v).into()))
            .collect()
    }

    pub fn server_by_alias(&self, alias: &str) -> Result<Server> {
        let node = self
            .list
            .read()
            .map_err(|error| anyhow!("{error:?}"))?
            .get(alias)
            .cloned()
            .ok_or_else(|| anyhow!("node not found"))?;
        Ok((alias.to_string(), node).into())
    }

    /// Drop offline nodes from a routing candidate list (`Node::online` is
    /// maintained by poll/SSE/net4mqtt contact health). Candidates built
    /// from snapshots keep stale entries after a node departs; picking one
    /// only produces proxy errors and permanently failing cascade intents.
    pub fn filter_online(&self, servers: &mut Vec<Server>) {
        let nodes = self.list.read().unwrap();
        servers.retain(|s| nodes.get(&s.alias).map(|n| n.online).unwrap_or(false));
    }

    /// Drop draining nodes from unpinned placement/cascade candidate lists.
    /// Explicitly pinned routes bypass this filter so existing sessions keep
    /// working while a node drains.
    pub fn filter_accepting(&self, servers: &mut Vec<Server>) {
        let nodes = self.list.read().unwrap();
        servers.retain(|s| nodes.get(&s.alias).is_some_and(|n| n.accepting));
    }

    /// Drop nodes whose latest snapshot shows `stream` as a publisher-less,
    /// non-provisioned cascade shell (so a replacement WHIP publish is not
    /// trapped on an empty shell). Nodes absent from `node.streams` stay
    /// eligible to preserve eager `stream_put` registrations before the next
    /// snapshot arrives.
    pub fn retain_active_or_provisioned_hosts(&self, servers: &mut Vec<Server>, stream: &str) {
        let nodes = self.list.read().unwrap();
        servers.retain(|server| {
            let Some(node) = nodes.get(&server.alias) else {
                return false;
            };
            let Some(info) = node.streams.iter().find(|info| info.id == stream) else {
                return true;
            };
            info.provisioned
                || info
                    .publish
                    .sessions
                    .iter()
                    .any(|session| session.state != api::response::RTCPeerConnectionState::Closed)
        });
    }

    pub async fn nodes(&mut self) -> Vec<Server> {
        self.update().await;
        self.get_cluster()
    }

    pub async fn update_snapshot(&self, alias: &str, streams: Vec<Stream>) -> Result<()> {
        let _guard = self.update_lock.lock().await;
        Self::apply_snapshot_body(&self.list, &self.stream, &self.pending_subs, alias, streams)?;
        self.notify_change();
        Ok(())
    }

    fn apply_snapshot_body(
        list: &Arc<RwLock<HashMap<String, Node>>>,
        stream: &Arc<RwLock<HashMap<String, Vec<String>>>>,
        pending_subs: &PendingSubs,
        alias: &str,
        streams: Vec<Stream>,
    ) -> Result<()> {
        // Hold both indexes at once with a consistent lock order
        // (list -> stream) so the snapshot is applied atomically
        // relative to other snapshot updates. These are std::sync::RwLock guards
        // held for short in-memory operations only; they never cross an await.
        let mut list = list.write().map_err(|e| anyhow!("{:?}", e))?;
        let mut stream_map = stream.write().map_err(|e| anyhow!("{:?}", e))?;

        // Remove stale alias references contributed by this node.
        for aliases in stream_map.values_mut() {
            aliases.retain(|a| a != alias);
        }
        stream_map.retain(|_, aliases| !aliases.is_empty());

        // The snapshot is authoritative for what it contains: eager WHEP
        // records it confirms are now counted by the snapshot itself.
        // Fresh unconfirmed entries are newer than this snapshot and keep
        // counting; entries older than the TTL would never be confirmed.
        let confirmed: HashSet<String> = streams
            .iter()
            .flat_map(|s| {
                s.subscribe
                    .sessions
                    .iter()
                    .map(|x| api::path::session(&s.id, &x.id))
            })
            .collect();
        pending_subs
            .write()
            .map_err(|e| anyhow!("{:?}", e))?
            .retain(|key, (a, _, at)| {
                at.elapsed() < PENDING_SUB_TTL && (a != alias || !confirmed.contains(key))
            });

        // Update the node's stream list.
        let node = list
            .get_mut(alias)
            .ok_or_else(|| anyhow!("node not found"))?;
        node.streams = streams.clone();
        node.snapshot_received_at = Some(Instant::now());

        // Rebuild stream index for the new snapshot.
        for stream in streams {
            stream_map
                .entry(stream.id.clone())
                .or_default()
                .push(alias.to_string());
        }

        Ok(())
    }

    /// Return the routable sessions and monotonic snapshot age from each node
    /// for which this replica has received an authoritative snapshot while the
    /// node is online.
    pub fn authoritative_session_snapshots(&self) -> Vec<(String, HashSet<String>, Duration)> {
        self.list
            .read()
            .unwrap()
            .iter()
            .filter_map(|(alias, node)| {
                let received_at = node.online.then_some(node.snapshot_received_at).flatten()?;
                let paths = node
                    .streams
                    .iter()
                    .flat_map(|stream| {
                        stream
                            .subscribe
                            .sessions
                            .iter()
                            .chain(&stream.publish.sessions)
                            .filter(|session| {
                                session.state != api::response::RTCPeerConnectionState::Closed
                            })
                            .map(|session| api::path::session(&stream.id, &session.id))
                    })
                    .collect();
                Some((alias.clone(), paths, received_at.elapsed()))
            })
            .collect()
    }

    pub async fn info_get(&mut self, alias: String) -> Result<Vec<Stream>, Error> {
        self.update().await;
        match self.list.read().unwrap().get(&alias) {
            Some(node) => Ok(node.streams.clone()),
            None => Err(anyhow!("node not found")),
        }
    }

    pub async fn info_raw_all(&mut self) -> Result<HashMap<String, Vec<Stream>>, Error> {
        self.update().await;
        Ok(self
            .list
            .read()
            .unwrap()
            .clone()
            .into_iter()
            .map(|(k, v)| (k.clone(), v.streams.clone()))
            .collect())
    }

    // Serialize with snapshot updates so proxy writes are not interleaved
    // with apply_snapshot_body rebuilding the stream/session indexes.
    pub async fn stream_put(&self, stream: String, alias: String) -> Result<()> {
        let _guard = self.update_lock.lock().await;
        let mut ctx = self.stream.write().map_err(|e| anyhow!("{:?}", e))?;
        let mut arr = ctx.get(&stream).cloned().unwrap_or(Vec::new());
        if !arr.contains(&alias) {
            arr.push(alias);
        }
        ctx.insert(stream, arr);
        drop(ctx);
        self.notify_change();
        Ok(())
    }

    // Counterpart of `stream_put` (e.g. a deleted runtime source): drop the
    // eagerly-registered alias so routing converges before the next snapshot.
    pub async fn stream_remove(&self, stream: &str, alias: &str) -> Result<()> {
        let _guard = self.update_lock.lock().await;
        let mut ctx = self.stream.write().map_err(|e| anyhow!("{:?}", e))?;
        if let Some(arr) = ctx.get_mut(stream) {
            arr.retain(|a| a != alias);
            if arr.is_empty() {
                ctx.remove(stream);
            }
        }
        drop(ctx);
        self.notify_change();
        Ok(())
    }

    pub async fn stream_get(&mut self, stream: String) -> Result<Vec<Server>, Error> {
        self.update().await;

        let streams = self
            .stream
            .read()
            .map_err(|e| anyhow!("{:?}", e))?
            .get(&stream)
            .cloned()
            .unwrap_or(vec![]);

        let nodes = self.get_map_nodes();

        let mut result: Vec<Server> = vec![];
        for alias in streams {
            // Offline nodes keep their last snapshot in the index; routing a
            // viewer there only produces a proxy error, so leave them out.
            if let Some(n) = nodes.get(&alias)
                && n.online
            {
                result.push((alias, n.clone()).into());
            }
        }
        Ok(result)
    }

    pub async fn stream_all(&mut self) -> HashMap<String, Vec<String>> {
        self.update().await;
        self.stream.read().unwrap().clone()
    }

    // Serialize with snapshot updates so pending_subs removals are not
    // interleaved with apply_snapshot_body.
    pub async fn session_remove(&self, session: &str) -> Result<()> {
        let _guard = self.update_lock.lock().await;
        self.pending_subs
            .write()
            .map_err(|e| anyhow!("{:?}", e))?
            .remove(session);
        Ok(())
    }

    /// Record an eagerly-proxied WHEP session for capacity accounting (see
    /// `pending_subs`).
    pub fn pending_sub_add(&self, session: String, alias: String, stream: String) {
        let mut pending = self.pending_subs.write().unwrap();
        pending.retain(|_, (_, _, at)| at.elapsed() < PENDING_SUB_TTL);
        pending.insert(session, (alias, stream, Instant::now()));
    }

    pub fn pending_subs_remove_for_stream_on_node(&self, alias: &str, stream: &str) {
        self.pending_subs
            .write()
            .unwrap()
            .retain(|_, (a, s, _)| !(a == alias && s == stream));
    }

    /// Unconfirmed WHEP sessions currently counted against (alias, stream).
    pub fn pending_sub_count(&self, alias: &str, stream: &str) -> usize {
        self.pending_subs
            .read()
            .unwrap()
            .values()
            .filter(|(a, s, at)| a == alias && s == stream && at.elapsed() < PENDING_SUB_TTL)
            .count()
    }

    /// Insert or replace the cascade intent for a stream and wake the
    /// supervisor, so the first establishment attempt is immediate.
    pub fn cascade_intent_insert(&self, intent: CascadeIntent) {
        self.cascade_intents
            .write()
            .unwrap()
            .insert(intent.stream.clone(), intent);
        self.cascade_notify.notify_one();
    }

    /// Write back supervisor-side progress (backoff, subs_closed) without
    /// waking the supervisor. Compare-and-store: if the intent was removed
    /// after the supervisor snapshotted it (idle teardown, node gone), the
    /// write-back is dropped instead of resurrecting the intent.
    pub fn cascade_intent_update(&self, intent: CascadeIntent) {
        if let Some(slot) = self
            .cascade_intents
            .write()
            .unwrap()
            .get_mut(&intent.stream)
        {
            *slot = intent;
        }
    }

    pub fn cascade_intent_get(&self, stream: &str) -> Option<CascadeIntent> {
        self.cascade_intents.read().unwrap().get(stream).cloned()
    }

    pub fn cascade_intent_remove(&self, stream: &str) -> Option<CascadeIntent> {
        self.cascade_intents.write().unwrap().remove(stream)
    }

    /// Mark demand on an existing intent: a viewer just arrived for its
    /// stream. Reopens the no-viewers gates (idle mark, `was_healthy`) and
    /// allows an immediate (re)issue — without this, a dead hop whose
    /// destination stream is also gone (e.g. the destination restarted with
    /// `auto_create_whep = false`, so the viewer's WHEP keeps 404ing) would
    /// wait out the idle reaper before anyone rebuilt it.
    pub fn cascade_intent_demand(&self, stream: &str) {
        let mut intents = self.cascade_intents.write().unwrap();
        if let Some(intent) = intents.get_mut(stream) {
            intent.idle_since = None;
            intent.was_healthy = false;
            intent.next_attempt = Instant::now();
        }
        drop(intents);
        self.cascade_notify.notify_one();
    }

    pub fn cascade_intents(&self) -> Vec<CascadeIntent> {
        self.cascade_intents
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }

    pub fn cascade_notify_waiter(&self) -> Arc<tokio::sync::Notify> {
        self.cascade_notify.clone()
    }

    /// Mark a node's reachability, and on success remember the contact RTT
    /// for the dashboard.
    pub fn node_set_online(&self, alias: &str, online: bool, rtt: Option<Duration>) {
        let mut need_info = false;
        if let Some(node) = self.list.write().unwrap().get_mut(alias) {
            let was_online = node.online;
            node.online = online;
            if online && let Some(rtt) = rtt {
                node.duration = Some(rtt);
            }
            if online {
                node.last_seen_at = Some(now_millis());
            } else {
                // Force a re-fetch on the next contact: a node that
                // restarted may come back running a different build. The
                // last known info is kept for display while offline.
                node.info_fetched_at = None;
                node.snapshot_received_at = None;
            }
            need_info = !was_online && online && node.info_fetched_at.is_none();
        }
        if need_info {
            self.info_notify.notify_one();
        }
    }

    pub fn node_touch_keepalive(&self, alias: &str) {
        let mut need_info = false;
        if let Some(node) = self.list.write().unwrap().get_mut(alias) {
            let was_online = node.online;
            node.online = true;
            node.last_seen_at = Some(now_millis());
            // Keepalive proves connectivity, not snapshot freshness; only an
            // applied stream snapshot may advance snapshot_received_at.
            need_info = !was_online && node.info_fetched_at.is_none();
        }
        if need_info {
            self.info_notify.notify_one();
        }
    }

    pub fn node_invalidate_snapshot(&self, alias: &str) {
        if let Some(node) = self.list.write().unwrap().get_mut(alias) {
            node.snapshot_received_at = None;
        }
    }

    /// Fetch a fresh `/api/streams/` snapshot from a single online node and
    /// apply it to storage, returning its authoritative active session paths
    /// and new monotonic age.
    pub async fn refresh_single_node_snapshot(
        &self,
        alias: &str,
    ) -> Result<Option<(HashSet<String>, Duration)>> {
        let (url, token) = {
            let list = self.list.read().map_err(|e| anyhow!("{:?}", e))?;
            let Some(node) = list.get(alias).filter(|node| node.online) else {
                return Ok(None);
            };
            (node.url.clone(), node.token.clone())
        };
        let resp = self
            .client
            .get(format!(
                "{}{}",
                url.trim_end_matches('/'),
                api::path::streams("")
            ))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!(
                "node {} snapshot refresh returned status {}",
                alias,
                resp.status()
            ));
        }
        let body = resp.text().await?;
        let streams: Vec<Stream> = serde_json::from_str(&body)?;
        self.update_snapshot(alias, streams).await?;
        Ok(self
            .authoritative_session_snapshots()
            .into_iter()
            .find(|(node_alias, _, _)| node_alias == alias)
            .map(|(_, paths, age)| (paths, age)))
    }

    pub fn node_set_accepting(&self, alias: &str, accepting: bool) -> Result<Node> {
        let mut nodes = self.list.write().map_err(|e| anyhow!("{:?}", e))?;
        let node = nodes
            .get_mut(alias)
            .ok_or_else(|| anyhow!("node not found"))?;
        let changed = node.accepting != accepting;
        node.accepting = accepting;
        let result = node.clone();
        drop(nodes);
        if changed {
            self.notify_change();
        }
        Ok(result)
    }

    /// Cache a node's `GET /api/info` response for the dashboard. The
    /// fetch doubles as a contact RTT sample — for SSE and net4mqtt nodes
    /// (no poll to measure one from) it is the only periodic RTT source.
    pub fn node_set_info(&self, alias: &str, info: api::response::ServerInfo, rtt: Duration) {
        if let Some(node) = self.list.write().unwrap().get_mut(alias) {
            node.info = Some(info);
            node.info_fetched_at = Some(Instant::now());
            node.duration = Some(rtt);
        }
    }

    pub fn info_notify_waiter(&self) -> Arc<tokio::sync::Notify> {
        self.info_notify.clone()
    }

    /// Signal that the merged streams view may have changed. Cheap even in
    /// bursts: receivers coalesce versions, and the SSE consumer dedups on
    /// the serialized payload, so a false positive costs one view rebuild.
    fn notify_change(&self) {
        self.change_version.send_modify(|v| *v += 1);
    }

    pub fn change_subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.change_version.subscribe()
    }

    async fn update(&mut self) {
        // Throttle check: acquire lock only for the fast in-memory guard,
        // then release before making any HTTP requests so that concurrent
        // snapshot updates (SSE / xdata) are not blocked.
        {
            let update_lock = self.update_lock.clone();
            let _guard = update_lock.lock().await;
            let mut time = self.time.lock().unwrap();
            if time.elapsed() < Duration::from_secs(3) {
                return;
            }
            *time = Instant::now();
        }

        let start = Instant::now();
        let poll_nodes: Vec<(String, Node)> = self
            .get_map_nodes()
            .into_iter()
            .filter(|(_, node)| node.kind != NodeKind::Net4mqtt && node.mode == UpdateMode::Poll)
            .collect();
        let mut requests = Vec::new();

        for (alias, node) in poll_nodes {
            requests.push((
                alias,
                self.client
                    .get(format!(
                        "{}{}",
                        node.url.trim_end_matches('/'),
                        api::path::streams("")
                    ))
                    .header(header::AUTHORIZATION, format!("Bearer {}", node.token))
                    .send(),
            ));
        }

        // Response bodies are read inside the spawned tasks so the lock
        // below covers only the fast in-memory snapshot-apply step.
        let handles = requests
            .into_iter()
            .map(|(alias, value)| {
                tokio::spawn(async move {
                    let res = value.await;
                    let elapsed = start.elapsed();
                    let body = match res {
                        Ok(res) => res.text().await.map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    (alias, elapsed, body)
                })
            })
            .collect::<Vec<_>>();

        let duration = start.elapsed();

        if duration > Duration::from_secs(1) {
            warn!("update duration: {:?}", duration);
        } else {
            debug!("update duration: {:?}", duration);
        }

        // Re-acquire the lock only for the fast in-memory snapshot-apply
        // step so that snapshot writes are serialized.
        let update_lock = self.update_lock.clone();
        let _guard = update_lock.lock().await;

        for handle in handles {
            let Ok((alias, duration, body)) = handle.await else {
                continue;
            };
            match body {
                Ok(body) => {
                    // Any HTTP response means the node is reachable, even an
                    // error status (auth mismatch, 500) — the snapshot simply
                    // stays stale then.
                    self.node_set_online(&alias, true, Some(duration));

                    match serde_json::from_str::<Vec<Stream>>(&body) {
                        Ok(streams) => {
                            trace!("{:?}", streams.clone());
                            if let Err(e) = Self::apply_snapshot_body(
                                &self.list,
                                &self.stream,
                                &self.pending_subs,
                                &alias,
                                streams,
                            ) {
                                error!("{}: apply snapshot error: {:?}", alias, e);
                            }
                        }
                        Err(e) => error!("Error: {:?}", e),
                    };
                }
                Err(e) => {
                    error!("{}: spend time: [{:?}] Error: {:?}", alias, duration, e);
                    self.node_set_online(&alias, false, None);
                }
            }
        }
        self.notify_change();
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_pending_subscription_reclaims_expired_unconfirmed_sessions() {
        let storage = Storage::new(reqwest::Client::new());
        storage.pending_sub_add("old".into(), "offline-node".into(), "stream-a".into());
        storage
            .pending_subs
            .write()
            .unwrap()
            .get_mut("old")
            .unwrap()
            .2 = Instant::now() - PENDING_SUB_TTL - Duration::from_secs(1);

        storage.pending_sub_add("new".into(), "online-node".into(), "stream-b".into());
        assert_eq!(storage.pending_sub_count("online-node", "stream-b"), 1);
        assert_eq!(storage.pending_subs.read().unwrap().len(), 1);

        storage
            .pending_subs
            .write()
            .unwrap()
            .get_mut("new")
            .unwrap()
            .2 = Instant::now() - PENDING_SUB_TTL - Duration::from_secs(1);
        storage.get_map_nodes_mut().write().unwrap().insert(
            "online-node".into(),
            Node::new(
                String::new(),
                NodeKind::Static,
                "http://127.0.0.1:7780".into(),
                UpdateMode::Sse,
            ),
        );
        storage
            .update_snapshot("online-node", Vec::new())
            .await
            .unwrap();
        assert!(storage.pending_subs.read().unwrap().is_empty());
    }

    #[test]
    fn server_sub_max_comes_from_node_config() {
        let mut limited = Node::new(
            String::new(),
            NodeKind::Static,
            "http://127.0.0.1:7780".to_string(),
            UpdateMode::Poll,
        );
        limited.sub_max = Some(1);
        let server: Server = ("edge0".to_string(), limited).into();
        assert_eq!(server.sub_max, 1);

        let unlimited = Node::new(
            String::new(),
            NodeKind::Static,
            "http://127.0.0.1:7782".to_string(),
            UpdateMode::Poll,
        );
        let server: Server = ("cloud".to_string(), unlimited).into();
        assert_eq!(server.sub_max, u16::MAX);
    }

    #[test]
    fn filter_accepting_skips_draining_nodes() {
        let storage = Storage::new(reqwest::Client::new());
        {
            let nodes = storage.get_map_nodes_mut();
            let mut map = nodes.write().unwrap();
            map.insert(
                "accepting".to_string(),
                Node::new(
                    String::new(),
                    NodeKind::Static,
                    "http://127.0.0.1:7780".to_string(),
                    UpdateMode::Poll,
                ),
            );
            let mut draining = Node::new(
                String::new(),
                NodeKind::Static,
                "http://127.0.0.1:7781".to_string(),
                UpdateMode::Poll,
            );
            draining.accepting = false;
            map.insert("draining".to_string(), draining);
        }

        let mut servers = storage.get_cluster();
        assert_eq!(servers.len(), 2);
        storage.filter_accepting(&mut servers);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].alias, "accepting");
    }

    #[tokio::test]
    async fn authoritative_snapshots_require_snapshot_and_current_liveness() {
        let storage = Storage::new(reqwest::Client::new());
        storage.get_map_nodes_mut().write().unwrap().insert(
            "node-a".to_string(),
            Node::new(
                String::new(),
                NodeKind::Static,
                "http://127.0.0.1:7780".to_string(),
                UpdateMode::Sse,
            ),
        );
        storage.node_set_online("node-a", true, None);
        assert!(storage.authoritative_session_snapshots().is_empty());

        storage.update_snapshot("node-a", Vec::new()).await.unwrap();
        let snapshots = storage.authoritative_session_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].0, "node-a");
        assert!(snapshots[0].1.is_empty());
        assert!(snapshots[0].2 < Duration::from_secs(5));

        storage.node_set_online("node-a", false, None);
        assert!(storage.authoritative_session_snapshots().is_empty());
    }

    #[tokio::test]
    async fn keepalive_does_not_refresh_authoritative_snapshot_age() {
        let storage = Storage::new(reqwest::Client::new());
        storage.get_map_nodes_mut().write().unwrap().insert(
            "node-a".into(),
            Node::new(
                String::new(),
                NodeKind::Static,
                "http://127.0.0.1:7780".into(),
                UpdateMode::Sse,
            ),
        );
        storage.node_set_online("node-a", true, None);
        storage.update_snapshot("node-a", Vec::new()).await.unwrap();
        let snapshot_received_at = Instant::now() - Duration::from_secs(60);
        storage
            .get_map_nodes_mut()
            .write()
            .unwrap()
            .get_mut("node-a")
            .unwrap()
            .snapshot_received_at = Some(snapshot_received_at);

        storage.node_touch_keepalive("node-a");

        let node = storage.get_map_nodes().get("node-a").cloned().unwrap();
        assert_eq!(node.snapshot_received_at, Some(snapshot_received_at));
        let snapshots = storage.authoritative_session_snapshots();
        assert!(snapshots[0].2 >= Duration::from_secs(60));
    }

    #[tokio::test]
    async fn invalidate_snapshot_and_refresh_single_node_snapshot() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_handler = hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route(
                    "/api/streams/",
                    axum::routing::get(move || {
                        let hits = hits_handler.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            axum::Json(Vec::<Stream>::new())
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let storage = Storage::new(reqwest::Client::new());
        storage.get_map_nodes_mut().write().unwrap().insert(
            "node-a".into(),
            Node::new(
                "tok".into(),
                NodeKind::Static,
                format!("http://{addr}"),
                UpdateMode::Sse,
            ),
        );
        storage.node_set_online("node-a", true, None);
        storage.update_snapshot("node-a", Vec::new()).await.unwrap();
        assert_eq!(storage.authoritative_session_snapshots().len(), 1);

        storage.node_invalidate_snapshot("node-a");
        assert!(storage.authoritative_session_snapshots().is_empty());

        let (paths, age) = storage
            .refresh_single_node_snapshot("node-a")
            .await
            .unwrap()
            .unwrap();
        server.abort();
        assert!(paths.is_empty());
        assert!(age < Duration::from_secs(5));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(storage.authoritative_session_snapshots().len(), 1);
    }

    #[tokio::test]
    async fn retain_active_or_provisioned_hosts_drops_only_empty_cascade_shells() {
        let storage = Storage::new(reqwest::Client::new());
        {
            let nodes = storage.get_map_nodes_mut();
            let mut map = nodes.write().unwrap();
            for alias in ["shell", "provisioned", "live", "eager"] {
                map.insert(
                    alias.to_string(),
                    Node::new(
                        String::new(),
                        NodeKind::Static,
                        format!("http://127.0.0.1:7780/{alias}"),
                        UpdateMode::Sse,
                    ),
                );
            }
        }
        let shell_stream: Stream = serde_json::from_value(serde_json::json!({
            "id": "cam",
            "createdAt": 0,
            "provisioned": false,
            "publish": { "leaveAt": 0, "sessions": [] },
            "subscribe": { "leaveAt": 0, "sessions": [] },
            "codecs": []
        }))
        .unwrap();
        let provisioned_stream: Stream = serde_json::from_value(serde_json::json!({
            "id": "cam",
            "createdAt": 0,
            "provisioned": true,
            "publish": { "leaveAt": 0, "sessions": [] },
            "subscribe": { "leaveAt": 0, "sessions": [] },
            "codecs": []
        }))
        .unwrap();
        let live_stream: Stream = serde_json::from_value(serde_json::json!({
            "id": "cam",
            "createdAt": 0,
            "provisioned": false,
            "publish": {
                "leaveAt": 0,
                "sessions": [{
                    "id": "pub-1",
                    "createdAt": 0,
                    "leaveAt": 0,
                    "state": "connected",
                    "hasDataChannel": false,
                    "stats": { "bytes": 0, "packets": 0, "bitrate": 0 }
                }]
            },
            "subscribe": { "leaveAt": 0, "sessions": [] },
            "codecs": []
        }))
        .unwrap();
        storage
            .update_snapshot("shell", vec![shell_stream])
            .await
            .unwrap();
        storage
            .update_snapshot("provisioned", vec![provisioned_stream])
            .await
            .unwrap();
        storage
            .update_snapshot("live", vec![live_stream])
            .await
            .unwrap();
        storage.update_snapshot("eager", vec![]).await.unwrap();

        let mut servers = vec![
            Server {
                alias: "shell".into(),
                ..Default::default()
            },
            Server {
                alias: "provisioned".into(),
                ..Default::default()
            },
            Server {
                alias: "live".into(),
                ..Default::default()
            },
            Server {
                alias: "eager".into(),
                ..Default::default()
            },
        ];
        storage.retain_active_or_provisioned_hosts(&mut servers, "cam");
        let aliases: Vec<_> = servers.into_iter().map(|s| s.alias).collect();
        assert_eq!(aliases, vec!["provisioned", "live", "eager"]);
    }
}
