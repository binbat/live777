pub mod client;
pub mod collector;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use tracing::{debug, error, warn};

use api::response::{RTCPeerConnectionState, ServerInfo, Stats, StatsScope, Stream, StreamStats};

use crate::config::UpdateMode;
use client::{NodeClient, ProbeStreamsOutcome};

/// How long eager stream/subscription overlays survive while awaiting
/// confirmation from a node snapshot.
const PENDING_OVERLAY_TTL: Duration = Duration::from_secs(10);

/// Minimum interval between poll-mode `/api/streams/` refreshes triggered by
/// background collectors or explicit `ensure_poll_fresh` calls.
const POLL_FRESH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum NodeKind {
    #[default]
    #[serde(rename = "static")]
    Static,
    #[serde(rename = "net4mqtt")]
    Net4mqtt,
}

/// Effective or overridden per-node capacity scheduling policy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodePolicy {
    #[serde(default, alias = "pub_max")]
    pub pub_max: Option<u16>,
    #[serde(default, alias = "sub_max")]
    pub sub_max: Option<u16>,
}

#[derive(Debug, Clone)]
pub(crate) struct NodeSpec {
    pub token: String,
    pub kind: NodeKind,
    pub url: String,
    pub mode: UpdateMode,
    pub pub_max: Option<u16>,
    pub sub_max: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NodeHandle {
    pub alias: String,
    pub token: String,
    pub url: String,
    pub kind: NodeKind,
    pub mode: UpdateMode,
    pub pub_max: u16,
    pub sub_max: u16,
    pub online: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct NodeDashboardView {
    pub handle: NodeHandle,
    pub duration: Option<Duration>,
    pub info: Option<ServerInfo>,
}

#[derive(Debug, Clone)]
pub(crate) struct AuthoritativeSnapshot {
    pub alias: String,
    pub active_paths: HashSet<String>,
    pub age: Duration,
}

struct NodeEntry {
    token: String,
    kind: NodeKind,
    url: String,
    mode: UpdateMode,
    base_policy: NodePolicy,
    override_policy: Option<NodePolicy>,
    online: bool,
    streams: Vec<Stream>,
    duration: Option<Duration>,
    info: Option<ServerInfo>,
    info_fetched_at: Option<Instant>,
    /// Set only after an authoritative stream snapshot has been applied.
    /// Monotonic `Instant` avoids clock skew / NTP step distortion.
    snapshot_received_at: Option<Instant>,
}

impl NodeEntry {
    fn from_spec(spec: NodeSpec) -> Self {
        Self {
            token: spec.token,
            kind: spec.kind,
            url: spec.url.trim_end_matches('/').to_string(),
            mode: spec.mode,
            base_policy: NodePolicy {
                pub_max: spec.pub_max,
                sub_max: spec.sub_max,
            },
            override_policy: None,
            online: false,
            streams: Vec::new(),
            duration: None,
            info: None,
            info_fetched_at: None,
            snapshot_received_at: None,
        }
    }

    fn effective_policy(&self) -> NodePolicy {
        self.override_policy.unwrap_or(self.base_policy)
    }

    fn handle(&self, alias: &str) -> NodeHandle {
        let policy = self.effective_policy();
        NodeHandle {
            alias: alias.to_string(),
            token: self.token.clone(),
            url: self.url.clone(),
            kind: self.kind,
            mode: self.mode,
            pub_max: policy.pub_max.unwrap_or(u16::MAX),
            sub_max: policy.sub_max.unwrap_or(u16::MAX),
            online: self.online,
        }
    }

    fn dashboard_view(&self, alias: &str) -> NodeDashboardView {
        NodeDashboardView {
            handle: self.handle(alias),
            duration: self.duration,
            info: self.info.clone(),
        }
    }
}

struct PendingSub {
    alias: String,
    stream: String,
    recorded_at: Instant,
}

#[derive(Clone, Copy)]
pub(crate) enum EagerStreamKind {
    Create,
    Whip,
    Whep,
    Source,
}

impl EagerStreamKind {
    fn has_media_source(self) -> bool {
        matches!(self, Self::Whip | Self::Source)
    }
}

struct PendingStream {
    recorded_at: Instant,
    has_media_source: bool,
}

#[derive(Default)]
struct RegistryState {
    nodes: HashMap<String, NodeEntry>,
    /// Optimistic `(stream, alias) -> PendingStream` overlays written right after
    /// stream creation, WHIP/WHEP or runtime source creation before the next snapshot arrives.
    pending_streams: HashMap<(String, String), PendingStream>,
    /// Optimistic `session_path -> PendingSub` overlays for WHEP capacity
    /// accounting inside one snapshot window.
    pending_subs: HashMap<String, PendingSub>,
}

struct NodeRegistryInner {
    state: RwLock<RegistryState>,
    poll_gate: tokio::sync::Mutex<Instant>,
    change_tx: tokio::sync::watch::Sender<u64>,
    info_notify: Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
pub(crate) struct NodeRegistry {
    inner: Arc<NodeRegistryInner>,
}

impl Default for NodeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeRegistry {
    pub(crate) fn new() -> Self {
        let (change_tx, _) = tokio::sync::watch::channel(0);
        Self {
            inner: Arc::new(NodeRegistryInner {
                state: RwLock::new(RegistryState::default()),
                // Backdated so the first `ensure_poll_fresh` runs immediately.
                poll_gate: tokio::sync::Mutex::new(Instant::now() - Duration::from_secs(10)),
                change_tx,
                info_notify: Arc::new(tokio::sync::Notify::new()),
            }),
        }
    }

    pub(crate) fn upsert_node(&self, alias: String, spec: NodeSpec) {
        {
            let mut state = self.inner.state.write().unwrap();
            if let Some(entry) = state.nodes.get_mut(&alias) {
                entry.token = spec.token;
                entry.kind = spec.kind;
                entry.url = spec.url.trim_end_matches('/').to_string();
                entry.mode = spec.mode;
                entry.base_policy = NodePolicy {
                    pub_max: spec.pub_max,
                    sub_max: spec.sub_max,
                };
            } else {
                state.nodes.insert(alias, NodeEntry::from_spec(spec));
            }
        }
        self.notify_change();
    }

    #[cfg(feature = "net4mqtt")]
    pub(crate) fn remove_node(&self, alias: &str) {
        let changed = {
            let mut state = self.inner.state.write().unwrap();
            let removed = state.nodes.remove(alias).is_some();
            state.pending_streams.retain(|(_, a), _| a != alias);
            state.pending_subs.retain(|_, sub| sub.alias != alias);
            removed
        };
        if changed {
            self.notify_change();
        }
    }

    pub(crate) fn set_online(&self, alias: &str, online: bool, rtt: Option<Duration>) {
        let (changed, need_info) = {
            let mut state = self.inner.state.write().unwrap();
            let Some(node) = state.nodes.get_mut(alias) else {
                return;
            };
            let was_online = node.online;
            node.online = online;
            if online {
                if let Some(rtt) = rtt {
                    node.duration = Some(rtt);
                }
            } else {
                // Force a build-info refetch and clear snapshot authority on
                // disconnect so a restarted node cannot serve stale state.
                node.info_fetched_at = None;
                node.snapshot_received_at = None;
            }
            (
                was_online != online,
                !was_online && online && node.info_fetched_at.is_none(),
            )
        };
        if need_info {
            self.inner.info_notify.notify_one();
        }
        if changed {
            self.notify_change();
        }
    }

    pub(crate) fn touch_keepalive(&self, alias: &str) {
        let (changed, need_info) = {
            let mut state = self.inner.state.write().unwrap();
            let Some(node) = state.nodes.get_mut(alias) else {
                return;
            };
            let was_online = node.online;
            node.online = true;
            // Keepalive proves connectivity, not snapshot freshness; only an
            // applied stream snapshot may advance `snapshot_received_at`.
            (
                was_online != node.online,
                !was_online && node.info_fetched_at.is_none(),
            )
        };
        if need_info {
            self.inner.info_notify.notify_one();
        }
        if changed {
            self.notify_change();
        }
    }

    pub(crate) fn invalidate_snapshot(&self, alias: &str) {
        if let Some(node) = self.inner.state.write().unwrap().nodes.get_mut(alias) {
            node.snapshot_received_at = None;
        }
    }

    pub(crate) fn effective_policy(&self, alias: &str) -> Option<NodePolicy> {
        self.inner
            .state
            .read()
            .unwrap()
            .nodes
            .get(alias)
            .map(NodeEntry::effective_policy)
    }

    pub(crate) fn set_policy_override(
        &self,
        alias: &str,
        policy: Option<NodePolicy>,
    ) -> Result<NodePolicy> {
        let (effective, changed) = {
            let mut state = self.inner.state.write().unwrap();
            let node = state
                .nodes
                .get_mut(alias)
                .ok_or_else(|| anyhow!("node not found"))?;
            let changed = node.override_policy != policy;
            node.override_policy = policy;
            (node.effective_policy(), changed)
        };
        if changed {
            self.notify_change();
        }
        Ok(effective)
    }

    pub(crate) fn apply_policies(&self, policies: HashMap<String, NodePolicy>) {
        let changed = {
            let mut state = self.inner.state.write().unwrap();
            let mut changed = false;
            for (alias, node) in &mut state.nodes {
                let next = policies.get(alias).copied();
                if node.override_policy != next {
                    node.override_policy = next;
                    changed = true;
                }
            }
            changed
        };
        if changed {
            self.notify_change();
        }
    }

    pub(crate) fn set_info(&self, alias: &str, info: ServerInfo, rtt: Duration) {
        let changed = {
            let mut state = self.inner.state.write().unwrap();
            let Some(node) = state.nodes.get_mut(alias) else {
                return;
            };
            let changed = node.info.as_ref() != Some(&info) || node.duration.is_none();
            node.info = Some(info);
            node.info_fetched_at = Some(Instant::now());
            node.duration = Some(rtt);
            changed
        };
        if changed {
            self.notify_change();
        }
    }

    pub(crate) fn apply_snapshot(&self, alias: &str, streams: Vec<Stream>) -> Result<()> {
        {
            let mut state = self.inner.state.write().unwrap();
            if !state.nodes.contains_key(alias) {
                return Err(anyhow!("node not found"));
            }
            let confirmed_streams: HashSet<String> = streams.iter().map(|s| s.id.clone()).collect();
            let confirmed_subs: HashSet<String> = streams
                .iter()
                .flat_map(|s| {
                    s.subscribe
                        .sessions
                        .iter()
                        .map(|x| api::path::session(&s.id, &x.id))
                })
                .collect();

            state.pending_streams.retain(|(stream_id, a), pending| {
                pending.recorded_at.elapsed() < PENDING_OVERLAY_TTL
                    && (a != alias || !confirmed_streams.contains(stream_id))
            });
            state.pending_subs.retain(|key, sub| {
                sub.recorded_at.elapsed() < PENDING_OVERLAY_TTL
                    && (sub.alias != alias || !confirmed_subs.contains(key))
            });

            let node = state.nodes.get_mut(alias).unwrap();
            node.streams = streams;
            node.snapshot_received_at = Some(Instant::now());
        }
        self.notify_change();
        Ok(())
    }

    pub(crate) fn register_eager_stream(&self, alias: &str, stream: &str, kind: EagerStreamKind) {
        {
            let mut state = self.inner.state.write().unwrap();
            state
                .pending_streams
                .retain(|_, pending| pending.recorded_at.elapsed() < PENDING_OVERLAY_TTL);
            let has_media_source = kind.has_media_source();
            state
                .pending_streams
                .entry((stream.to_string(), alias.to_string()))
                .and_modify(|pending| {
                    pending.recorded_at = Instant::now();
                    pending.has_media_source |= has_media_source;
                })
                .or_insert(PendingStream {
                    recorded_at: Instant::now(),
                    has_media_source,
                });
        }
        self.notify_change();
    }

    pub(crate) fn remove_eager_stream(&self, alias: &str, stream: &str) {
        let removed = {
            let mut state = self.inner.state.write().unwrap();
            state
                .pending_streams
                .remove(&(stream.to_string(), alias.to_string()))
                .is_some()
        };
        if removed {
            self.notify_change();
        }
    }

    pub(crate) fn remove_stream(&self, alias: &str, stream: &str) {
        let removed = {
            let mut state = self.inner.state.write().unwrap();
            let pending_removed = state
                .pending_streams
                .remove(&(stream.to_string(), alias.to_string()))
                .is_some();
            let snapshot_removed = state.nodes.get_mut(alias).is_some_and(|node| {
                let previous_len = node.streams.len();
                node.streams.retain(|info| info.id != stream);
                previous_len != node.streams.len()
            });
            pending_removed || snapshot_removed
        };
        if removed {
            self.notify_change();
        }
    }

    pub(crate) fn register_pending_sub(&self, session_path: String, alias: &str, stream: &str) {
        let mut state = self.inner.state.write().unwrap();
        state
            .pending_subs
            .retain(|_, sub| sub.recorded_at.elapsed() < PENDING_OVERLAY_TTL);
        state.pending_subs.insert(
            session_path,
            PendingSub {
                alias: alias.to_string(),
                stream: stream.to_string(),
                recorded_at: Instant::now(),
            },
        );
    }

    pub(crate) fn remove_pending_sub(&self, session_path: &str) {
        self.inner
            .state
            .write()
            .unwrap()
            .pending_subs
            .remove(session_path);
    }

    pub(crate) fn remove_pending_subs_for_node_stream(&self, alias: &str, stream: &str) {
        self.inner
            .state
            .write()
            .unwrap()
            .pending_subs
            .retain(|_, sub| !(sub.alias == alias && sub.stream == stream));
    }

    pub(crate) fn pending_sub_count(&self, alias: &str, stream: &str) -> usize {
        self.inner
            .state
            .read()
            .unwrap()
            .pending_subs
            .values()
            .filter(|sub| {
                sub.alias == alias
                    && sub.stream == stream
                    && sub.recorded_at.elapsed() < PENDING_OVERLAY_TTL
            })
            .count()
    }

    pub(crate) fn node(&self, alias: &str) -> Option<NodeHandle> {
        self.inner
            .state
            .read()
            .unwrap()
            .nodes
            .get(alias)
            .map(|entry| entry.handle(alias))
    }

    pub(crate) fn nodes(&self) -> Vec<NodeHandle> {
        let mut nodes: Vec<NodeHandle> = self
            .inner
            .state
            .read()
            .unwrap()
            .nodes
            .iter()
            .map(|(alias, entry)| entry.handle(alias))
            .collect();
        nodes.sort_by(|a, b| a.alias.cmp(&b.alias));
        nodes
    }

    pub(crate) fn online_nodes(&self) -> Vec<NodeHandle> {
        let mut nodes: Vec<NodeHandle> = self
            .inner
            .state
            .read()
            .unwrap()
            .nodes
            .iter()
            .filter(|(_, entry)| entry.online)
            .map(|(alias, entry)| entry.handle(alias))
            .collect();
        nodes.sort_by(|a, b| a.alias.cmp(&b.alias));
        nodes
    }

    pub(crate) fn active_pub_count_excluding(&self, alias: &str, exclude_stream: &str) -> usize {
        let state = self.inner.state.read().unwrap();
        let Some(entry) = state.nodes.get(alias) else {
            return 0;
        };
        let mut active: HashSet<&str> = HashSet::new();
        if entry.online {
            for info in &entry.streams {
                if info.id == exclude_stream {
                    continue;
                }
                let has_publisher = info
                    .publish
                    .sessions
                    .iter()
                    .any(|session| session.state != RTCPeerConnectionState::Closed);
                if info.provisioned || has_publisher {
                    active.insert(info.id.as_str());
                }
            }
        }
        for ((s, a), pending) in &state.pending_streams {
            if a != alias
                || s == exclude_stream
                || pending.recorded_at.elapsed() >= PENDING_OVERLAY_TTL
            {
                continue;
            }
            let is_empty_shell =
                entry
                    .streams
                    .iter()
                    .find(|info| info.id == *s)
                    .is_some_and(|info| {
                        !info.provisioned
                            && !info
                                .publish
                                .sessions
                                .iter()
                                .any(|session| session.state != RTCPeerConnectionState::Closed)
                    });
            if !is_empty_shell || pending.has_media_source {
                active.insert(s.as_str());
            }
        }
        active.len()
    }

    pub(crate) fn dashboard_nodes(&self) -> Vec<NodeDashboardView> {
        let mut nodes: Vec<NodeDashboardView> = self
            .inner
            .state
            .read()
            .unwrap()
            .nodes
            .iter()
            .map(|(alias, entry)| entry.dashboard_view(alias))
            .collect();
        nodes.sort_by(|a, b| a.handle.alias.cmp(&b.handle.alias));
        nodes
    }

    pub(crate) fn stale_info_nodes(&self, ttl: Duration) -> Vec<NodeHandle> {
        self.inner
            .state
            .read()
            .unwrap()
            .nodes
            .iter()
            .filter(|(_, entry)| {
                entry.online
                    && entry
                        .info_fetched_at
                        .map(|at| at.elapsed() >= ttl)
                        .unwrap_or(true)
            })
            .map(|(alias, entry)| entry.handle(alias))
            .collect()
    }

    pub(crate) fn nodes_by_origin_url(&self) -> HashMap<String, NodeHandle> {
        self.inner
            .state
            .read()
            .unwrap()
            .nodes
            .iter()
            .map(|(alias, entry)| (entry.url.clone(), entry.handle(alias)))
            .collect()
    }

    pub(crate) fn online_node_streams(&self, alias: &str) -> Option<Vec<Stream>> {
        self.inner
            .state
            .read()
            .unwrap()
            .nodes
            .get(alias)
            .filter(|entry| entry.online)
            .map(|entry| entry.streams.clone())
    }

    /// Streams for every currently online node. Offline nodes are omitted so
    /// routing and cascade reconciliation never observe frozen pre-crash
    /// `Connected` sessions.
    pub(crate) fn online_streams_by_node(&self) -> HashMap<String, Vec<Stream>> {
        self.inner
            .state
            .read()
            .unwrap()
            .nodes
            .iter()
            .filter(|(_, entry)| entry.online)
            .map(|(alias, entry)| (alias.clone(), entry.streams.clone()))
            .collect()
    }

    pub(crate) fn has_authoritative_snapshot(&self, alias: &str) -> bool {
        self.inner
            .state
            .read()
            .unwrap()
            .nodes
            .get(alias)
            .is_some_and(|entry| entry.online && entry.snapshot_received_at.is_some())
    }

    pub(crate) fn authoritative_session_snapshots(&self) -> Vec<AuthoritativeSnapshot> {
        self.inner
            .state
            .read()
            .unwrap()
            .nodes
            .iter()
            .filter_map(|(alias, entry)| {
                let received_at = entry
                    .online
                    .then_some(entry.snapshot_received_at)
                    .flatten()?;
                let active_paths = entry
                    .streams
                    .iter()
                    .flat_map(|stream| {
                        stream
                            .subscribe
                            .sessions
                            .iter()
                            .chain(&stream.publish.sessions)
                            .filter(|session| session.state != RTCPeerConnectionState::Closed)
                            .map(|session| api::path::session(&stream.id, &session.id))
                    })
                    .collect();
                Some(AuthoritativeSnapshot {
                    alias: alias.clone(),
                    active_paths,
                    age: received_at.elapsed(),
                })
            })
            .collect()
    }

    pub(crate) fn stream_hosts(&self, stream: &str) -> Vec<NodeHandle> {
        let state = self.inner.state.read().unwrap();
        let mut aliases: HashSet<String> = HashSet::new();
        for (alias, entry) in &state.nodes {
            if entry.online && entry.streams.iter().any(|s| s.id == stream) {
                aliases.insert(alias.clone());
            }
        }
        for ((s, alias), pending) in &state.pending_streams {
            if s == stream
                && pending.recorded_at.elapsed() < PENDING_OVERLAY_TTL
                && state.nodes.get(alias).is_some_and(|n| n.online)
            {
                aliases.insert(alias.clone());
            }
        }
        let mut hosts: Vec<NodeHandle> = aliases
            .into_iter()
            .filter_map(|alias| state.nodes.get(&alias).map(|entry| entry.handle(&alias)))
            .collect();
        hosts.sort_by(|a, b| a.alias.cmp(&b.alias));
        hosts
    }

    pub(crate) fn stream_session_host(
        &self,
        stream: &str,
        session: &str,
        allowed_nodes: &[String],
    ) -> Option<NodeHandle> {
        let state = self.inner.state.read().unwrap();
        let mut aliases: Vec<(&String, &NodeEntry)> = state
            .nodes
            .iter()
            .filter(|(alias, entry)| {
                entry.online && (allowed_nodes.is_empty() || allowed_nodes.contains(alias))
            })
            .collect();
        aliases.sort_by_key(|(a, _)| *a);
        aliases.into_iter().find_map(|(alias, entry)| {
            let found = entry.streams.iter().any(|s| {
                s.id == stream
                    && s.publish
                        .sessions
                        .iter()
                        .chain(&s.subscribe.sessions)
                        .any(|sess| {
                            sess.id == session && sess.state != RTCPeerConnectionState::Closed
                        })
            });
            found.then(|| entry.handle(alias))
        })
    }

    /// Registered node aliases known to host `stream`, including currently
    /// offline nodes whose cached snapshot or unexpired eager overlay still
    /// carries `stream`.
    pub(crate) fn known_stream_aliases(&self, stream: &str) -> Vec<String> {
        let state = self.inner.state.read().unwrap();
        let mut aliases: HashSet<String> = HashSet::new();
        for (alias, entry) in &state.nodes {
            if entry.streams.iter().any(|s| s.id == stream) {
                aliases.insert(alias.clone());
            }
        }
        for ((s, alias), pending) in &state.pending_streams {
            if s == stream
                && pending.recorded_at.elapsed() < PENDING_OVERLAY_TTL
                && state.nodes.contains_key(alias)
            {
                aliases.insert(alias.clone());
            }
        }
        let mut sorted: Vec<String> = aliases.into_iter().collect();
        sorted.sort();
        sorted
    }

    /// Online nodes hosting `stream` excluding publisher-less, non-provisioned
    /// cascade shells so a replacement WHIP publish is not trapped on an empty
    /// shell. Eagerly registered hosts not yet present in `node.streams` stay
    /// eligible.
    pub(crate) fn active_or_provisioned_stream_hosts(&self, stream: &str) -> Vec<NodeHandle> {
        self.active_or_provisioned_stream_hosts_impl(stream, false)
    }

    /// Active or provisioned hosts that can source media. Stream creation and
    /// WHEP overlays do not prove a media source exists; WHIP and runtime source
    /// overlays remain valid until a snapshot confirms them.
    pub(crate) fn active_or_provisioned_media_hosts(&self, stream: &str) -> Vec<NodeHandle> {
        self.active_or_provisioned_stream_hosts_impl(stream, true)
    }

    fn active_or_provisioned_stream_hosts_impl(
        &self,
        stream: &str,
        require_media_source: bool,
    ) -> Vec<NodeHandle> {
        let state = self.inner.state.read().unwrap();
        let mut aliases: HashSet<String> = HashSet::new();
        for (alias, entry) in &state.nodes {
            if !entry.online {
                continue;
            }
            if let Some(info) = entry.streams.iter().find(|s| s.id == stream) {
                let has_publisher = info
                    .publish
                    .sessions
                    .iter()
                    .any(|session| session.state != RTCPeerConnectionState::Closed);
                if info.provisioned || has_publisher {
                    aliases.insert(alias.clone());
                }
            }
        }
        for ((s, alias), pending) in &state.pending_streams {
            if s != stream
                || pending.recorded_at.elapsed() >= PENDING_OVERLAY_TTL
                || (require_media_source && !pending.has_media_source)
            {
                continue;
            }
            let Some(entry) = state.nodes.get(alias).filter(|n| n.online) else {
                continue;
            };
            let is_empty_shell = entry
                .streams
                .iter()
                .find(|info| info.id == stream)
                .is_some_and(|info| {
                    !info.provisioned
                        && !info
                            .publish
                            .sessions
                            .iter()
                            .any(|session| session.state != RTCPeerConnectionState::Closed)
                });
            if !is_empty_shell || pending.has_media_source {
                aliases.insert(alias.clone());
            }
        }
        let mut hosts: Vec<NodeHandle> = aliases
            .into_iter()
            .filter_map(|alias| state.nodes.get(&alias).map(|entry| entry.handle(&alias)))
            .collect();
        hosts.sort_by(|a, b| a.alias.cmp(&b.alias));
        hosts
    }

    pub(crate) fn online_stream_host_map(&self) -> HashMap<String, Vec<String>> {
        let state = self.inner.state.read().unwrap();
        let mut map: HashMap<String, HashSet<String>> = HashMap::new();
        for (alias, entry) in &state.nodes {
            if !entry.online {
                continue;
            }
            for stream in &entry.streams {
                map.entry(stream.id.clone())
                    .or_default()
                    .insert(alias.clone());
            }
        }
        for ((stream, alias), pending) in &state.pending_streams {
            if pending.recorded_at.elapsed() < PENDING_OVERLAY_TTL
                && state.nodes.get(alias).is_some_and(|n| n.online)
            {
                map.entry(stream.clone()).or_default().insert(alias.clone());
            }
        }
        map.into_iter()
            .map(|(stream, aliases)| {
                let mut sorted: Vec<String> = aliases.into_iter().collect();
                sorted.sort();
                (stream, sorted)
            })
            .collect()
    }

    pub(crate) fn stream_by_node(
        &self,
        stream_id: &str,
        filter_nodes: &[String],
    ) -> HashMap<String, Stream> {
        let state = self.inner.state.read().unwrap();
        let mut result = HashMap::new();
        for (alias, entry) in &state.nodes {
            if !entry.online {
                continue;
            }
            if !filter_nodes.is_empty() && !filter_nodes.contains(alias) {
                continue;
            }
            if let Some(stream) = entry.streams.iter().find(|s| s.id == stream_id) {
                result.insert(alias.clone(), stream.clone());
            }
        }
        result
    }

    pub(crate) fn merged_streams(&self, filter_nodes: &[String]) -> Vec<Stream> {
        let state = self.inner.state.read().unwrap();
        let mut aliases: Vec<&String> = state
            .nodes
            .iter()
            .filter(|(alias, entry)| {
                entry.online && (filter_nodes.is_empty() || filter_nodes.contains(*alias))
            })
            .map(|(alias, _)| alias)
            .collect();
        aliases.sort();

        let mut merged: HashMap<String, Stream> = HashMap::new();
        for alias in aliases {
            let entry = &state.nodes[alias];
            for s in &entry.streams {
                let updated = match merged.get(&s.id) {
                    Some(existing) => Stream {
                        id: s.id.clone(),
                        created_at: existing.created_at.min(s.created_at),
                        publish: api::response::PubSub {
                            leave_at: merge_leave_at(existing.publish.leave_at, s.publish.leave_at),
                            sessions: {
                                let mut sessions = existing.publish.sessions.clone();
                                sessions.extend(s.publish.sessions.clone());
                                sessions
                            },
                        },
                        subscribe: api::response::PubSub {
                            leave_at: merge_leave_at(
                                existing.subscribe.leave_at,
                                s.subscribe.leave_at,
                            ),
                            sessions: {
                                let mut sessions = existing.subscribe.sessions.clone();
                                sessions.extend(s.subscribe.sessions.clone());
                                sessions
                            },
                        },
                        codecs: vec![],
                        provisioned: existing.provisioned || s.provisioned,
                        on_demand: existing.on_demand || s.on_demand,
                        stats: StreamStats {
                            publish: merge_stats(&existing.stats.publish, &s.stats.publish),
                            subscribe: merge_stats(&existing.stats.subscribe, &s.stats.subscribe),
                        },
                        stats_scope: StatsScope::ClusterNodeWork,
                        cables: if existing.cables.is_empty() {
                            s.cables.clone()
                        } else {
                            existing.cables.clone()
                        },
                    },
                    None => {
                        let mut stream = s.clone();
                        stream.stats_scope = StatsScope::Node;
                        stream
                    }
                };
                merged.insert(s.id.clone(), updated);
            }
        }

        let mut result: Vec<Stream> = merged.into_values().collect();
        result.sort_by(|a, b| a.id.cmp(&b.id));
        for stream in &mut result {
            stream.publish.sessions.sort_by(|a, b| a.id.cmp(&b.id));
            stream.subscribe.sessions.sort_by(|a, b| a.id.cmp(&b.id));
        }
        result
    }

    pub(crate) fn change_subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.change_tx.subscribe()
    }

    pub(crate) fn info_notify_waiter(&self) -> Arc<tokio::sync::Notify> {
        self.inner.info_notify.clone()
    }

    pub(crate) async fn ensure_poll_fresh(&self, client: &NodeClient) {
        let poll_nodes: Vec<NodeHandle> = {
            let state = self.inner.state.read().unwrap();
            let nodes: Vec<NodeHandle> = state
                .nodes
                .iter()
                .filter(|(_, entry)| {
                    entry.kind != NodeKind::Net4mqtt && entry.mode == UpdateMode::Poll
                })
                .map(|(alias, entry)| entry.handle(alias))
                .collect();
            if nodes.is_empty() {
                return;
            }
            nodes
        };

        {
            let mut last = self.inner.poll_gate.lock().await;
            if last.elapsed() < POLL_FRESH_INTERVAL {
                return;
            }
            *last = Instant::now();
        }

        let start = Instant::now();
        let handles: Vec<_> = poll_nodes
            .into_iter()
            .map(|node| {
                let client = client.clone();
                tokio::spawn(async move {
                    let outcome = client.probe_streams(&node).await;
                    (node.alias, outcome)
                })
            })
            .collect();

        for handle in handles {
            let Ok((alias, outcome)) = handle.await else {
                continue;
            };
            match outcome {
                ProbeStreamsOutcome::Ok(streams, rtt) => {
                    self.set_online(&alias, true, Some(rtt));
                    if let Err(err) = self.apply_snapshot(&alias, streams) {
                        error!(alias, error = ?err, "failed to apply poll snapshot");
                    }
                }
                ProbeStreamsOutcome::InvalidBody(rtt, err) => {
                    self.set_online(&alias, true, Some(rtt));
                    self.invalidate_snapshot(&alias);
                    warn!(alias, error = ?err, "poll snapshot parse failed");
                }
                ProbeStreamsOutcome::Unreachable(err) => {
                    debug!(alias, error = ?err, "poll node unreachable");
                    self.set_online(&alias, false, None);
                }
            }
        }

        let elapsed = start.elapsed();
        if elapsed > Duration::from_secs(1) {
            warn!(?elapsed, "poll refresh duration");
        } else {
            debug!(?elapsed, "poll refresh duration");
        }
    }

    pub(crate) async fn refresh_single_node_snapshot(
        &self,
        client: &NodeClient,
        alias: &str,
    ) -> Result<Option<AuthoritativeSnapshot>> {
        let Some(node) = self.node(alias).filter(|n| n.online) else {
            return Ok(None);
        };
        match client.probe_streams(&node).await {
            ProbeStreamsOutcome::Ok(streams, rtt) => {
                self.set_online(alias, true, Some(rtt));
                self.apply_snapshot(alias, streams)?;
                Ok(self
                    .authoritative_session_snapshots()
                    .into_iter()
                    .find(|snap| snap.alias == alias))
            }
            ProbeStreamsOutcome::InvalidBody(_, err) => {
                self.invalidate_snapshot(alias);
                Err(err)
            }
            ProbeStreamsOutcome::Unreachable(err) => Err(err),
        }
    }

    fn notify_change(&self) {
        self.inner.change_tx.send_modify(|v| *v += 1);
    }
}

fn merge_stats(a: &Stats, b: &Stats) -> Stats {
    Stats {
        bytes: a.bytes + b.bytes,
        packets: a.packets + b.packets,
        bitrate: a.bitrate + b.bitrate,
    }
}

fn merge_leave_at(a: i64, b: i64) -> i64 {
    if a == 0 || b == 0 { 0 } else { a.max(b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_spec(url: &str, mode: UpdateMode) -> NodeSpec {
        NodeSpec {
            token: "tok".into(),
            kind: NodeKind::Static,
            url: url.into(),
            mode,
            pub_max: None,
            sub_max: None,
        }
    }

    #[tokio::test]
    async fn pending_overlays_expire_and_clear_on_snapshot_confirmation() {
        let registry = NodeRegistry::new();
        registry.upsert_node(
            "node-a".into(),
            test_spec("http://127.0.0.1:7780", UpdateMode::Sse),
        );
        registry.set_online("node-a", true, None);
        registry.register_pending_sub("/session/s/old".into(), "node-a", "s");
        registry.register_eager_stream("node-a", "s", EagerStreamKind::Create);
        registry
            .inner
            .state
            .write()
            .unwrap()
            .pending_subs
            .get_mut("/session/s/old")
            .unwrap()
            .recorded_at = Instant::now() - PENDING_OVERLAY_TTL - Duration::from_secs(1);

        registry.register_pending_sub("/session/s/new".into(), "node-a", "s");
        assert_eq!(registry.pending_sub_count("node-a", "s"), 1);
        assert_eq!(registry.stream_hosts("s").len(), 1);

        registry
            .inner
            .state
            .write()
            .unwrap()
            .pending_subs
            .get_mut("/session/s/new")
            .unwrap()
            .recorded_at = Instant::now() - PENDING_OVERLAY_TTL - Duration::from_secs(1);
        registry.apply_snapshot("node-a", Vec::new()).unwrap();
        assert_eq!(registry.pending_sub_count("node-a", "s"), 0);
        // A fresh eager stream survives an unrelated empty snapshot until it expires or is confirmed.
        assert_eq!(registry.stream_hosts("s").len(), 1);

        registry
            .inner
            .state
            .write()
            .unwrap()
            .pending_streams
            .insert(
                ("s".to_string(), "node-a".to_string()),
                PendingStream {
                    recorded_at: Instant::now() - PENDING_OVERLAY_TTL - Duration::from_secs(1),
                    has_media_source: false,
                },
            );
        registry.apply_snapshot("node-a", Vec::new()).unwrap();
        assert!(registry.stream_hosts("s").is_empty());
        assert!(
            registry
                .inner
                .state
                .read()
                .unwrap()
                .pending_streams
                .is_empty()
        );

        registry.register_eager_stream("node-a", "s", EagerStreamKind::Create);
        let confirmed_stream: Stream = serde_json::from_value(serde_json::json!({
            "id": "s",
            "createdAt": 0,
            "publish": { "leaveAt": 0, "sessions": [] },
            "subscribe": { "leaveAt": 0, "sessions": [] },
            "codecs": []
        }))
        .unwrap();
        registry
            .apply_snapshot("node-a", vec![confirmed_stream])
            .unwrap();
        assert!(
            registry
                .inner
                .state
                .read()
                .unwrap()
                .pending_streams
                .is_empty()
        );
    }

    #[test]
    fn keepalive_preserves_snapshot_age_and_invalidation_clears_authority() {
        let registry = NodeRegistry::new();
        registry.upsert_node(
            "node-a".into(),
            test_spec("http://127.0.0.1:7780", UpdateMode::Sse),
        );
        registry.set_online("node-a", true, None);
        assert!(registry.authoritative_session_snapshots().is_empty());

        registry.apply_snapshot("node-a", Vec::new()).unwrap();
        let old_instant = Instant::now() - Duration::from_secs(60);
        registry
            .inner
            .state
            .write()
            .unwrap()
            .nodes
            .get_mut("node-a")
            .unwrap()
            .snapshot_received_at = Some(old_instant);

        registry.touch_keepalive("node-a");
        let snapshots = registry.authoritative_session_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert!(snapshots[0].age >= Duration::from_secs(60));

        registry.invalidate_snapshot("node-a");
        assert!(registry.authoritative_session_snapshots().is_empty());
    }

    #[tokio::test]
    async fn refresh_single_node_snapshot_updates_authority() {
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

        let registry = NodeRegistry::new();
        let client = NodeClient::new(reqwest::Client::new(), reqwest::Client::new());
        registry.upsert_node(
            "node-a".into(),
            test_spec(&format!("http://{addr}"), UpdateMode::Sse),
        );
        registry.set_online("node-a", true, None);
        let snap = registry
            .refresh_single_node_snapshot(&client, "node-a")
            .await
            .unwrap()
            .unwrap();
        server.abort();

        assert!(snap.active_paths.is_empty());
        assert!(snap.age < Duration::from_secs(5));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn active_host_queries_skip_shells_and_track_eager_media_sources() {
        let registry = NodeRegistry::new();
        for alias in ["shell", "provisioned", "live", "eager"] {
            registry.upsert_node(
                alias.into(),
                test_spec(&format!("http://127.0.0.1:7780/{alias}"), UpdateMode::Sse),
            );
            registry.set_online(alias, true, None);
        }
        let make_stream = |provisioned: bool, with_pub: bool| -> Stream {
            let sessions = if with_pub {
                serde_json::json!([{
                    "id": "pub-1",
                    "createdAt": 0,
                    "leaveAt": 0,
                    "state": "connected",
                    "hasDataChannel": false,
                    "stats": { "bytes": 0, "packets": 0, "bitrate": 0 }
                }])
            } else {
                serde_json::json!([])
            };
            serde_json::from_value(serde_json::json!({
                "id": "cam",
                "createdAt": 0,
                "provisioned": provisioned,
                "publish": { "leaveAt": 0, "sessions": sessions },
                "subscribe": { "leaveAt": 0, "sessions": [] },
                "codecs": []
            }))
            .unwrap()
        };
        registry
            .apply_snapshot("shell", vec![make_stream(false, false)])
            .unwrap();
        registry
            .apply_snapshot("provisioned", vec![make_stream(true, false)])
            .unwrap();
        registry
            .apply_snapshot("live", vec![make_stream(false, true)])
            .unwrap();
        registry.apply_snapshot("eager", vec![]).unwrap();
        registry.register_eager_stream("eager", "cam", EagerStreamKind::Whip);

        let hosts: Vec<String> = registry
            .active_or_provisioned_stream_hosts("cam")
            .into_iter()
            .map(|h| h.alias)
            .collect();
        assert_eq!(hosts, vec!["eager", "live", "provisioned"]);

        for (alias, kind) in [
            ("created", EagerStreamKind::Create),
            ("viewer", EagerStreamKind::Whep),
            ("sourced", EagerStreamKind::Source),
        ] {
            registry.upsert_node(
                alias.into(),
                test_spec(&format!("http://127.0.0.1:7780/{alias}"), UpdateMode::Sse),
            );
            registry.set_online(alias, true, None);
            registry.apply_snapshot(alias, vec![]).unwrap();
            registry.register_eager_stream(alias, "cam", kind);
        }
        let media_hosts = |registry: &NodeRegistry| {
            registry
                .active_or_provisioned_media_hosts("cam")
                .into_iter()
                .map(|host| host.alias)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            media_hosts(&registry),
            vec!["eager", "live", "provisioned", "sourced"]
        );

        registry.register_eager_stream("eager", "cam", EagerStreamKind::Whep);
        assert_eq!(
            media_hosts(&registry),
            vec!["eager", "live", "provisioned", "sourced"]
        );

        assert_eq!(registry.active_pub_count_excluding("shell", "other"), 0);
        registry.register_eager_stream("shell", "cam", EagerStreamKind::Whip);
        assert_eq!(registry.active_pub_count_excluding("shell", "other"), 1);
        assert_eq!(
            media_hosts(&registry),
            vec!["eager", "live", "provisioned", "shell", "sourced"]
        );
        let stream_hosts: Vec<String> = registry
            .active_or_provisioned_stream_hosts("cam")
            .into_iter()
            .map(|host| host.alias)
            .collect();
        assert_eq!(
            stream_hosts,
            vec![
                "created",
                "eager",
                "live",
                "provisioned",
                "shell",
                "sourced",
                "viewer"
            ]
        );
    }

    #[test]
    fn remove_eager_stream_preserves_snapshot_and_active_session_paths() {
        let registry = NodeRegistry::new();
        registry.upsert_node(
            "node-a".into(),
            test_spec("http://127.0.0.1:7780", UpdateMode::Sse),
        );
        registry.set_online("node-a", true, None);
        let cam: Stream = serde_json::from_value(serde_json::json!({
            "id": "cam",
            "createdAt": 1,
            "publish": { "leaveAt": 0, "sessions": [] },
            "subscribe": {
                "leaveAt": 0,
                "sessions": [{
                    "id": "sub-1",
                    "createdAt": 1,
                    "leaveAt": 0,
                    "state": "connected",
                    "hasDataChannel": false,
                    "stats": { "bytes": 0, "packets": 0, "bitrate": 0 }
                }]
            },
            "codecs": []
        }))
        .unwrap();
        registry.apply_snapshot("node-a", vec![cam]).unwrap();
        registry.register_eager_stream("node-a", "cam", EagerStreamKind::Whip);

        registry.remove_eager_stream("node-a", "cam");
        assert!(
            registry
                .inner
                .state
                .read()
                .unwrap()
                .pending_streams
                .is_empty()
        );
        let online_hosts: Vec<String> = registry
            .stream_hosts("cam")
            .into_iter()
            .map(|h| h.alias)
            .collect();
        assert_eq!(online_hosts, vec!["node-a"]);
        let snapshots = registry.authoritative_session_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert!(snapshots[0].active_paths.contains("/session/cam/sub-1"));

        registry.set_online("node-a", false, None);
        assert!(registry.stream_hosts("cam").is_empty());
        assert_eq!(registry.known_stream_aliases("cam"), vec!["node-a"]);

        registry.set_online("node-a", true, None);
        registry.register_eager_stream("node-a", "cam", EagerStreamKind::Whip);
        registry.remove_stream("node-a", "cam");
        assert!(registry.stream_hosts("cam").is_empty());
        assert!(registry.known_stream_aliases("cam").is_empty());
    }
}
