use serde::{Deserialize, Serialize};
use std::{env, net::SocketAddr, str::FromStr};

use iceserver::IceServer;

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
pub struct Config {
    #[cfg(feature = "usage")]
    #[serde(default)]
    pub usage: crate::usage::Config,
    #[serde(default)]
    pub http: Http,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default)]
    pub log: Log,
    #[serde(default)]
    pub liveion: Vec<Node>,
    #[serde(default)]
    pub cascade: Cascade,
    #[serde(default)]
    pub extra_ice: ExtraIce,

    #[cfg(feature = "net4mqtt")]
    #[serde(default)]
    pub net4mqtt: Option<Net4mqtt>,

    #[serde(default)]
    pub nodes: Vec<Node>,

    /// Policy rules for nodes without an explicit `[[nodes]]` entry —
    /// primarily dynamically discovered (net4mqtt) nodes. Matched by glob
    /// on the node alias; first match wins.
    #[serde(default)]
    pub node_rules: Vec<NodeRule>,

    // Database for recording index (stream-date to mpd_path mapping)
    #[serde(default)]
    pub database: Database,

    /// Lifecycle policy for replicated Liveman routing and leader lease state.
    #[serde(default)]
    pub cluster_state: ClusterState,

    #[serde(default)]
    pub playback: Playback,

    /// Auto recording configuration (Liveman-driven)
    #[serde(default)]
    pub auto_record: AutoRecord,

    /// Recording index sync from liveion
    #[serde(default)]
    pub record_sync: RecordSync,

    #[cfg(feature = "recorder")]
    #[serde(default)]
    pub recorder: Recorder,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Database {
    #[serde(default = "default_database_url")]
    pub url: String,
    #[serde(default = "default_database_max_connections")]
    pub max_connections: u32,
    #[serde(default = "default_database_connect_timeout")]
    pub connect_timeout: u64,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field(
                "url",
                &crate::service::database::redact_database_url(&self.url),
            )
            .field("max_connections", &self.max_connections)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClusterState {
    #[serde(default = "default_session_route_ttl_secs")]
    pub session_route_ttl_secs: u64,
    #[serde(default = "default_cluster_cleanup_interval_secs")]
    pub cleanup_interval_secs: u64,
    #[serde(default = "default_cluster_cleanup_batch_size")]
    pub cleanup_batch_size: u64,
    #[serde(default = "default_leader_lease_ttl_secs")]
    pub leader_lease_ttl_secs: u64,
}

impl Default for ClusterState {
    fn default() -> Self {
        Self {
            session_route_ttl_secs: default_session_route_ttl_secs(),
            cleanup_interval_secs: default_cluster_cleanup_interval_secs(),
            cleanup_batch_size: default_cluster_cleanup_batch_size(),
            leader_lease_ttl_secs: default_leader_lease_ttl_secs(),
        }
    }
}

fn default_session_route_ttl_secs() -> u64 {
    7 * 24 * 60 * 60
}

fn default_cluster_cleanup_interval_secs() -> u64 {
    60
}

fn default_cluster_cleanup_batch_size() -> u64 {
    500
}

fn default_leader_lease_ttl_secs() -> u64 {
    30
}

impl Default for Database {
    fn default() -> Self {
        Self {
            url: default_database_url(),
            max_connections: default_database_max_connections(),
            connect_timeout: default_database_connect_timeout(),
        }
    }
}

fn default_database_url() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "sqlite://./liveman.db".to_string())
}

fn default_database_max_connections() -> u32 {
    10
}

fn default_database_connect_timeout() -> u64 {
    30
}

#[derive(Debug, Copy, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    #[default]
    Poll,
    Sse,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Node {
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub mode: UpdateMode,
    /// Per-node active published/provisioned stream capacity used by WHIP
    /// routing and `POST /api/streams/{stream}` placement. `None` means
    /// unlimited; `0` prevents new unpinned publishes (relay-only / drained).
    #[serde(default)]
    pub pub_max: Option<u16>,
    /// Per-stream subscriber capacity used by WHEP routing and cascade
    /// target selection. `None` (or an absent entry) means unlimited.
    /// This is a liveman-side scheduling policy: liveion does not enforce
    /// it and no longer carries `each_stream_max_sub` for liveman's sake.
    #[serde(default)]
    pub sub_max: Option<u16>,
}

/// Policy rule applied to nodes whose alias matches `pattern` (glob) and
/// that carry no explicit `[[nodes]]` limit — primarily dynamically
/// discovered (net4mqtt) nodes. First match wins.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NodeRule {
    /// Glob matched against the node alias, e.g. `edge-*`.
    pub pattern: String,
    #[serde(default)]
    pub pub_max: Option<u16>,
    #[serde(default)]
    pub sub_max: Option<u16>,
}

#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct ExtraIce {
    #[serde(default)]
    pub override_upstream_ice_servers: bool,
    #[serde(default)]
    pub ice_servers: Vec<IceServer>,
    #[serde(default)]
    pub coturn: Option<Coturn>,
    #[serde(default)]
    pub cloudflare: Option<Cloudflare>,
}

#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Coturn {
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub secret: String,
    #[serde(default = "default_extra_ttl")]
    pub ttl: u64,
}

#[derive(Default, Debug, Clone, Deserialize, Serialize)]
pub struct Cloudflare {
    #[serde(default)]
    pub key_id: String,
    #[serde(default)]
    pub api_token: String,
    #[serde(default = "default_extra_ttl")]
    pub ttl: u64,
}

fn default_extra_ttl() -> u64 {
    60 * 60
}

#[cfg(feature = "net4mqtt")]
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Net4mqtt {
    #[serde(default)]
    pub mqtt_url: String,
    #[serde(default)]
    pub alias: String,
    #[serde(default = "default_net4mqtt_listen")]
    pub listen: SocketAddr,
    #[serde(default = "default_net4mqtt_domain")]
    pub domain: String,
}

#[cfg(feature = "net4mqtt")]
impl Net4mqtt {
    pub fn validate(&mut self) {
        self.mqtt_url = self.mqtt_url.replace("{alias}", &self.alias)
    }
}

#[cfg(feature = "net4mqtt")]
impl Default for Net4mqtt {
    fn default() -> Self {
        Self {
            mqtt_url: String::new(),
            alias: String::new(),
            listen: default_net4mqtt_listen(),
            domain: default_net4mqtt_domain(),
        }
    }
}

#[cfg(feature = "net4mqtt")]
fn default_net4mqtt_listen() -> SocketAddr {
    SocketAddr::from_str("0.0.0.0:1077").expect("invalid listen socks address")
}

#[cfg(feature = "net4mqtt")]
fn default_net4mqtt_domain() -> String {
    String::from("net4mqtt.local")
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Http {
    #[serde(default = "default_http_listen")]
    pub listen: SocketAddr,
    /// CORS allowed origins: empty (default) disables CORS, `["*"]` allows
    /// any origin, otherwise only the listed origins are allowed.
    #[serde(default)]
    pub cors: api::cors::Cors,
    #[serde(default)]
    pub public: String,
}

impl Http {
    /// Mount path prefix from `http.public` (e.g. `"/liveman"` for
    /// `"https://ice.example:10443/liveman/"`), or `""` when mounted at `/`.
    pub fn public_path_prefix(&self) -> String {
        url::Url::parse(&self.public)
            .ok()
            .map(|parsed| parsed.path().trim_end_matches('/').to_string())
            .unwrap_or_default()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Auth {
    #[serde(default)]
    pub secret: String,
    #[serde(default)]
    pub tokens: Vec<String>,
    #[serde(default)]
    pub accounts: Vec<Account>,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let masked_tokens: Vec<&str> = self
            .tokens
            .iter()
            .map(|token| if token.is_empty() { "" } else { "[redacted]" })
            .collect();
        f.debug_struct("Auth")
            .field(
                "secret",
                &if self.secret.is_empty() {
                    ""
                } else {
                    "[redacted]"
                },
            )
            .field("tokens", &masked_tokens)
            .field("accounts", &self.accounts)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Account")
            .field("username", &self.username)
            .field(
                "password",
                &if self.password.is_empty() {
                    ""
                } else {
                    "[redacted]"
                },
            )
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Log {
    #[serde(default = "default_log_level")]
    pub level: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishLeaveTimeout(pub u64);

impl Default for PublishLeaveTimeout {
    fn default() -> Self {
        PublishLeaveTimeout(15000)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeSyncTickTime(pub u64);

impl Default for NodeSyncTickTime {
    fn default() -> Self {
        NodeSyncTickTime(5000)
    }
}

fn default_http_listen() -> SocketAddr {
    SocketAddr::from_str(&format!(
        "0.0.0.0:{}",
        env::var("PORT").unwrap_or(String::from("8888"))
    ))
    .expect("invalid listen address")
}

impl Default for Http {
    fn default() -> Self {
        Self {
            listen: default_http_listen(),
            public: Default::default(),
            cors: Default::default(),
        }
    }
}

impl Default for Log {
    fn default() -> Self {
        Self {
            level: default_log_level(),
        }
    }
}

fn default_log_level() -> String {
    env::var("LOG_LEVEL").unwrap_or_else(|_| {
        if cfg!(debug_assertions) {
            "debug".to_string()
        } else {
            "info".to_string()
        }
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum CascadeMode {
    #[default]
    Push,
    Pull,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cascade {
    #[serde(default)]
    pub check_tick_time: CheckCascadeTickTime,
    #[serde(default = "default_reforward_maximum_idle_time")]
    pub maximum_idle_time: u64,
    #[serde(default)]
    pub close_other_sub: bool,

    #[serde(default)]
    pub mode: CascadeMode,
}

impl Default for Cascade {
    fn default() -> Self {
        Self {
            check_tick_time: CheckCascadeTickTime::default(),
            maximum_idle_time: default_reforward_maximum_idle_time(),
            close_other_sub: false,
            mode: CascadeMode::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckCascadeTickTime(pub u64);

impl Default for CheckCascadeTickTime {
    fn default() -> Self {
        CheckCascadeTickTime(60 * 1000)
    }
}

impl Config {
    pub fn validate(&mut self) -> anyhow::Result<()> {
        self.http
            .cors
            .validate()
            .map_err(|e| anyhow::anyhow!("http.cors error: {e}"))?;
        if self.http.public.is_empty() {
            self.http.public = format!("http://{}", self.http.listen);
        }
        let parsed_public = url::Url::parse(&self.http.public)
            .map_err(|e| anyhow::anyhow!("invalid http.public URL {:?}: {e}", self.http.public))?;
        anyhow::ensure!(
            matches!(parsed_public.scheme(), "http" | "https"),
            "http.public must use http or https scheme"
        );
        anyhow::ensure!(
            self.cluster_state.session_route_ttl_secs > 0
                && self.cluster_state.session_route_ttl_secs <= 315_360_000,
            "cluster_state.session_route_ttl_secs must be between 1 and 315360000"
        );
        anyhow::ensure!(
            self.cluster_state.cleanup_interval_secs > 0,
            "cluster_state.cleanup_interval_secs must be greater than zero"
        );
        anyhow::ensure!(
            self.cluster_state.cleanup_batch_size > 0,
            "cluster_state.cleanup_batch_size must be greater than zero"
        );
        anyhow::ensure!(
            self.cluster_state.leader_lease_ttl_secs > 0
                && self.cluster_state.leader_lease_ttl_secs <= 86_400,
            "cluster_state.leader_lease_ttl_secs must be between 1 and 86400"
        );
        anyhow::ensure!(
            self.cascade.check_tick_time.0 > 0,
            "cascade.check_tick_time must be greater than zero"
        );
        anyhow::ensure!(
            self.cascade.maximum_idle_time > 0,
            "cascade.maximum_idle_time must be greater than zero"
        );
        for (i, rule) in self.node_rules.iter().enumerate() {
            glob::Pattern::new(&rule.pattern).map_err(|e| {
                anyhow::anyhow!("invalid node_rules pattern {:?}: {}", rule.pattern, e)
            })?;
            if rule.pattern == "*" && i + 1 < self.node_rules.len() {
                tracing::warn!(
                    "node_rules: catch-all pattern \"*\" at index {} shadows all later rules (first match wins)",
                    i
                );
            }
        }
        #[cfg(feature = "net4mqtt")]
        if matches!(self.cascade.mode, CascadeMode::Pull)
            && let Some(net4mqtt) = &self.net4mqtt
        {
            tracing::warn!(
                "cascade.mode = \"pull\" cannot reach net4mqtt-discovered nodes: their *.{} addresses only resolve through liveman's own SOCKS proxy, so a pull cascade sourcing such a node will fail (use \"push\" for NAT-ed nodes)",
                net4mqtt.domain
            );
        }
        Ok(())
    }

    /// Resolve a node's publisher/stream capacity: an explicit `[[nodes]]`
    /// entry's `pub_max` wins; otherwise the first matching `[[node_rules]]`
    /// glob. `None` means unlimited.
    pub fn node_pub_max(&self, alias: &str) -> Option<u16> {
        resolve_pub_max(&self.nodes, &self.node_rules, alias)
    }

    /// Resolve a node's per-stream subscriber capacity: an explicit
    /// `[[nodes]]` entry's `sub_max` wins; otherwise the first matching
    /// `[[node_rules]]` glob. `None` means unlimited.
    pub fn node_sub_max(&self, alias: &str) -> Option<u16> {
        resolve_sub_max(&self.nodes, &self.node_rules, alias)
    }
}

/// Pre-compile `[[node_rules]]` globs for hot paths (net4mqtt discovery
/// resolves a rule on every presence message). Invalid patterns are dropped
/// here; `Config::validate` rejects them earlier, so this is defense in
/// depth.
#[cfg(feature = "net4mqtt")]
pub(crate) fn compile_node_rules(
    rules: &[NodeRule],
) -> Vec<(glob::Pattern, Option<u16>, Option<u16>)> {
    rules
        .iter()
        .filter_map(|r| {
            glob::Pattern::new(&r.pattern)
                .ok()
                .map(|p| (p, r.pub_max, r.sub_max))
        })
        .collect()
}

/// Resolve `(pub_max, sub_max)` with pre-compiled rules (first match wins).
#[cfg(feature = "net4mqtt")]
pub(crate) fn resolve_node_capacity_compiled(
    nodes: &[Node],
    rules: &[(glob::Pattern, Option<u16>, Option<u16>)],
    alias: &str,
) -> (Option<u16>, Option<u16>) {
    let explicit = nodes.iter().find(|n| n.alias == alias);
    let matched = rules.iter().find(|(p, _, _)| p.matches(alias));
    let pub_max = explicit
        .and_then(|n| n.pub_max)
        .or_else(|| matched.and_then(|(_, p, _)| *p));
    let sub_max = explicit
        .and_then(|n| n.sub_max)
        .or_else(|| matched.and_then(|(_, _, s)| *s));
    (pub_max, sub_max)
}

pub(crate) fn resolve_pub_max(nodes: &[Node], rules: &[NodeRule], alias: &str) -> Option<u16> {
    if let Some(pub_max) = nodes
        .iter()
        .find(|n| n.alias == alias)
        .and_then(|n| n.pub_max)
    {
        return Some(pub_max);
    }
    rules
        .iter()
        .find(|rule| {
            glob::Pattern::new(&rule.pattern)
                .map(|p| p.matches(alias))
                .unwrap_or(false)
        })
        .and_then(|rule| rule.pub_max)
}

pub(crate) fn resolve_sub_max(nodes: &[Node], rules: &[NodeRule], alias: &str) -> Option<u16> {
    if let Some(sub_max) = nodes
        .iter()
        .find(|n| n.alias == alias)
        .and_then(|n| n.sub_max)
    {
        return Some(sub_max);
    }
    rules
        .iter()
        .find(|rule| {
            glob::Pattern::new(&rule.pattern)
                .map(|p| p.matches(alias))
                .unwrap_or(false)
        })
        .and_then(|rule| rule.sub_max)
}

fn default_reforward_maximum_idle_time() -> u64 {
    60 * 1000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playback {
    /// Whether to use signed redirects or direct proxy for segment access
    #[serde(default = "default_signed_redirect")]
    pub signed_redirect: bool,

    /// TTL in seconds for signed URLs (only used if signed_redirect is true)
    #[serde(default = "default_signed_ttl_seconds")]
    pub signed_ttl_seconds: u64,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            signed_redirect: default_signed_redirect(),
            signed_ttl_seconds: default_signed_ttl_seconds(),
        }
    }
}

fn default_signed_redirect() -> bool {
    false
}

fn default_signed_ttl_seconds() -> u64 {
    60
}

#[cfg(feature = "recorder")]
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Recorder {
    #[serde(default)]
    pub storage: storage::StorageConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoRecord {
    #[serde(default)]
    pub auto_streams: Vec<String>,
    #[serde(default)]
    pub base_prefix: String,
    #[serde(default = "default_auto_record_tick")]
    pub tick_ms: u64,
    #[serde(default)]
    pub enabled: bool,
    /// Maximum duration in seconds for a single recording before rotation (0 disables auto-rotation)
    #[serde(default = "default_auto_record_max_seconds")]
    pub max_recording_seconds: u64,
}

impl Default for AutoRecord {
    fn default() -> Self {
        Self {
            auto_streams: vec![],
            base_prefix: String::new(),
            tick_ms: 5_000,
            enabled: false,
            max_recording_seconds: default_auto_record_max_seconds(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordSync {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_record_sync_tick")]
    pub tick_ms: u64,
    #[serde(default = "default_record_sync_limit")]
    pub limit: u32,
}

impl Default for RecordSync {
    fn default() -> Self {
        Self {
            enabled: false,
            tick_ms: default_record_sync_tick(),
            limit: default_record_sync_limit(),
        }
    }
}

fn default_record_sync_tick() -> u64 {
    10_000
}

fn default_record_sync_limit() -> u32 {
    200
}

fn default_auto_record_tick() -> u64 {
    5_000
}

fn default_auto_record_max_seconds() -> u64 {
    86_400
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_state_defaults_and_validation() {
        let cfg = ClusterState::default();
        assert_eq!(cfg.session_route_ttl_secs, 604_800);
        assert_eq!(cfg.cleanup_interval_secs, 60);
        assert_eq!(cfg.cleanup_batch_size, 500);
        assert_eq!(cfg.leader_lease_ttl_secs, 30);

        let mut invalid = Config::default();
        invalid.cluster_state.cleanup_batch_size = 0;
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("cleanup_batch_size")
        );

        let mut invalid = Config::default();
        invalid.cluster_state.session_route_ttl_secs = 0;
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("session_route_ttl_secs")
        );

        let mut invalid = Config::default();
        invalid.cluster_state.cleanup_interval_secs = 0;
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("cleanup_interval_secs")
        );

        let mut invalid = Config::default();
        invalid.cluster_state.leader_lease_ttl_secs = 0;
        assert!(
            invalid
                .validate()
                .unwrap_err()
                .to_string()
                .contains("leader_lease_ttl_secs")
        );
    }

    #[test]
    fn omitted_cascade_section_keeps_operational_timeouts_and_rejects_zero() {
        let omitted: Config = toml::from_str("").unwrap();
        let empty: Config = toml::from_str("[cascade]").unwrap();
        for cascade in [omitted.cascade, empty.cascade, Cascade::default()] {
            assert_eq!(cascade.check_tick_time.0, 60_000);
            assert_eq!(cascade.maximum_idle_time, 60_000);
        }

        let mut config = Config::default();
        config.cascade.check_tick_time = CheckCascadeTickTime(0);
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("check_tick_time")
        );
        config.cascade.check_tick_time = CheckCascadeTickTime::default();
        config.cascade.maximum_idle_time = 0;
        assert!(
            config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("maximum_idle_time")
        );
    }

    #[test]
    fn config_debug_redacts_database_and_auth_secrets() {
        let db = Database {
            url: "postgresql://live777:db-supersecret@db.internal:5432/live777".to_string(),
            max_connections: 10,
            connect_timeout: 30,
        };
        let db_dump = format!("{db:?}");
        assert!(db_dump.contains("***"), "expected masked URL: {db_dump}");
        assert!(
            !db_dump.contains("db-supersecret"),
            "database password leaked: {db_dump}"
        );

        let auth = Auth {
            secret: "jwt-supersecret".to_string(),
            tokens: vec!["static-token-secret".to_string(), String::new()],
            accounts: vec![Account {
                username: "admin".to_string(),
                password: "account-password-secret".to_string(),
            }],
        };
        let auth_dump = format!("{auth:?}");
        assert!(auth_dump.contains("[redacted]"));
        assert!(auth_dump.contains("admin"));
        for secret in [
            "jwt-supersecret",
            "static-token-secret",
            "account-password-secret",
        ] {
            assert!(!auth_dump.contains(secret), "secret leaked: {auth_dump}");
        }
    }

    #[test]
    fn node_mode_defaults_to_poll() {
        let node: Node = toml::from_str(
            r#"
            alias = "node-0"
            url = "http://127.0.0.1:7777"
            token = "live777"
        "#,
        )
        .unwrap();
        assert_eq!(node.mode, UpdateMode::Poll);
    }

    #[test]
    fn node_mode_parses_sse() {
        let node: Node = toml::from_str(
            r#"
            alias = "node-0"
            url = "http://127.0.0.1:7777"
            token = "live777"
            mode = "sse"
        "#,
        )
        .unwrap();
        assert_eq!(node.mode, UpdateMode::Sse);
    }

    #[test]
    fn node_sub_max_defaults_to_unlimited() {
        let node: Node = toml::from_str(
            r#"
            alias = "node-0"
            url = "http://127.0.0.1:7777"
        "#,
        )
        .unwrap();
        assert_eq!(node.sub_max, None);
    }

    #[test]
    fn node_sub_max_parses() {
        let node: Node = toml::from_str(
            r#"
            alias = "node-0"
            url = "http://127.0.0.1:7777"
            sub_max = 1
        "#,
        )
        .unwrap();
        assert_eq!(node.sub_max, Some(1));
    }

    #[test]
    fn node_rules_resolve_by_glob_with_explicit_node_winning() {
        let cfg: Config = toml::from_str(
            r#"
            [[nodes]]
            alias = "edge-special"
            sub_max = 7

            [[node_rules]]
            pattern = "edge-*"
            sub_max = 1

            [[node_rules]]
            pattern = "*"
            sub_max = 3
        "#,
        )
        .unwrap();
        assert_eq!(cfg.node_sub_max("edge-special"), Some(7));
        assert_eq!(cfg.node_sub_max("edge-0"), Some(1));
        // First matching rule wins.
        assert_eq!(cfg.node_sub_max("anything-else"), Some(3));
    }

    #[test]
    fn node_rules_unmatched_means_unlimited() {
        let cfg: Config = toml::from_str(
            r#"
            [[node_rules]]
            pattern = "edge-*"
            sub_max = 1
        "#,
        )
        .unwrap();
        assert_eq!(cfg.node_sub_max("cloud"), None);
    }

    #[test]
    fn node_rules_validate_rejects_bad_glob() {
        let mut cfg: Config = toml::from_str(
            r#"
            [[node_rules]]
            pattern = "[unclosed"
        "#,
        )
        .unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn node_pub_max_and_rules_resolve_symmetrically_with_sub_max() {
        let cfg: Config = toml::from_str(
            r#"
            [[nodes]]
            alias = "relay-0"
            url = "http://127.0.0.1:7777"
            pub_max = 0
            sub_max = 10

            [[nodes]]
            alias = "edge-explicit"
            url = "http://127.0.0.1:7778"
            pub_max = 4

            [[node_rules]]
            pattern = "edge-*"
            pub_max = 2
            sub_max = 1

            [[node_rules]]
            pattern = "*"
            pub_max = 0
            sub_max = 0
        "#,
        )
        .unwrap();
        assert_eq!(cfg.node_pub_max("relay-0"), Some(0));
        assert_eq!(cfg.node_sub_max("relay-0"), Some(10));
        assert_eq!(cfg.node_pub_max("edge-explicit"), Some(4));
        assert_eq!(cfg.node_sub_max("edge-explicit"), Some(1));
        assert_eq!(cfg.node_pub_max("edge-1"), Some(2));
        assert_eq!(cfg.node_sub_max("edge-1"), Some(1));
        assert_eq!(cfg.node_pub_max("other"), Some(0));
        assert_eq!(cfg.node_sub_max("other"), Some(0));
    }

    #[test]
    fn http_public_path_prefix_and_validation() {
        let mut default_cfg = Config::default();
        default_cfg.validate().unwrap();
        assert_eq!(default_cfg.http.public_path_prefix(), "");

        let mut root_cfg = Config::default();
        root_cfg.http.public = "https://liveman.example/".to_string();
        root_cfg.validate().unwrap();
        assert_eq!(root_cfg.http.public_path_prefix(), "");

        let mut mounted_cfg = Config::default();
        mounted_cfg.http.public = "https://ice.example:10443/liveman/".to_string();
        mounted_cfg.validate().unwrap();
        assert_eq!(mounted_cfg.http.public_path_prefix(), "/liveman");

        let mut ipv6_cfg = Config::default();
        ipv6_cfg.http.public = "http://[::1]:8888/edge/".to_string();
        ipv6_cfg.validate().unwrap();
        assert_eq!(ipv6_cfg.http.public_path_prefix(), "/edge");

        let mut bad_url = Config::default();
        bad_url.http.public = "not a url".to_string();
        assert!(bad_url.validate().is_err());

        let mut bad_scheme = Config::default();
        bad_scheme.http.public = "ftp://liveman.example/".to_string();
        assert!(bad_scheme.validate().is_err());
    }
}
