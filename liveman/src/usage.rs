//! Unified node and TURN usage metering and durable replay.
use crate::AppState;
use anyhow::{Context as _, Result, ensure};
use axum::{
    Json, Router,
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use http::StatusCode;
use live777_usage::{Context, Page, Record, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};
pub mod coturn_collector;
mod journal;

use journal::Journal;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub turns: Vec<TurnProvider>,
}
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("turns", &self.turns)
            .finish()
    }
}
/// Provider secrets live in the operator-managed config file, like the
/// `auth.tokens` precedent; they are redacted from Debug output so config
/// dumps and startup logs never print them.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnProvider {
    Coturn {
        id: String,
        urls: Vec<String>,
        secret: String,
    },
    Cloudflare {
        id: String,
        account_id: String,
        key_id: String,
        key_token: String,
        analytics_token: String,
    },
}
impl std::fmt::Debug for TurnProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Coturn { id, urls, .. } => f
                .debug_struct("Coturn")
                .field("id", id)
                .field("urls", urls)
                .field("secret", &"[redacted]")
                .finish(),
            Self::Cloudflare {
                id,
                account_id,
                key_id,
                ..
            } => f
                .debug_struct("Cloudflare")
                .field("id", id)
                .field("account_id", account_id)
                .field("key_id", key_id)
                .field("key_token", &"[redacted]")
                .field("analytics_token", &"[redacted]")
                .finish(),
        }
    }
}
impl TurnProvider {
    fn id(&self) -> &str {
        match self {
            Self::Coturn { id, .. } | Self::Cloudflare { id, .. } => id,
        }
    }
}
fn validate_turn_config(cfg: &Config) -> Result<()> {
    for provider in &cfg.turns {
        ensure!(
            !provider.id().is_empty() && provider.id().len() <= 64,
            "invalid TURN provider id"
        );
        if let TurnProvider::Coturn { urls, .. } = provider {
            ensure!(!urls.is_empty(), "Coturn provider without TURN urls");
        }
    }
    Ok(())
}
#[derive(Clone)]
pub(crate) struct Meter {
    pub journal: Journal,
}
impl Meter {
    /// The usage journal lives in liveman's configured database (the same
    /// Sea-ORM connection the rest of the service uses), so the meter is
    /// always available when the feature is compiled in.
    pub async fn open(cfg: &Config, db: sea_orm::DatabaseConnection) -> Result<Self> {
        validate_turn_config(cfg)?;
        Ok(Self {
            journal: Journal::open(db).await?,
        })
    }
}
#[derive(Serialize, Deserialize)]
struct Scope {
    id: String,
    context: Context,
    provider_id: String,
    started_at_ms: i64,
    expires_at_ms: i64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CredentialsRequest {
    pub context: Context,
    pub provider_id: Option<String>,
    pub ttl: Option<u64>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Credentials {
    pub scope_id: String,
    pub ice_servers: Vec<iceserver::IceServer>,
}
pub(crate) async fn credentials(state: &AppState, r: CredentialsRequest) -> Result<Credentials> {
    r.context.validate()?;
    ensure!(
        !r.context.resource_id.is_empty(),
        "resourceId is required for TURN attribution"
    );
    let meter = &state.usage;
    let id = r.provider_id.context("TURN provider id is required")?;
    let provider = state
        .config
        .usage
        .turns
        .iter()
        .find(|p| p.id() == id)
        .context("unknown TURN provider")?;
    let ttl = r.ttl.unwrap_or(3600).clamp(60, 86400);
    let scope = Scope {
        id: uuid::Uuid::new_v4().to_string(),
        context: r.context,
        provider_id: id.clone(),
        started_at_ms: now_ms(),
        expires_at_ms: now_ms() + ttl as i64 * 1000,
    };
    // Persist attribution BEFORE any credential can leave this service.
    meter
        .journal
        .set_state(
            &format!("turn-scope:{}", scope.id),
            &serde_json::to_string(&scope)?,
        )
        .await?;
    let servers = match provider {
        TurnProvider::Coturn { urls, secret, .. } => {
            let (username, password) = iceserver::coturn::generate_credentials(
                secret.clone(),
                (scope.expires_at_ms / 1000) as u64,
                Some(&scope.id),
            );
            vec![iceserver::format_iceserver(
                urls.clone(),
                username,
                password,
            )]
        }
        TurnProvider::Cloudflare {
            key_id, key_token, ..
        } => {
            let response=state.node_client.request_client().post(format!("https://rtc.live.cloudflare.com/v1/turn/keys/{key_id}/credentials/generate-ice-servers"))
                .bearer_auth(key_token).json(&json!({"ttl":ttl,"customIdentifier":scope.id})).send().await?;
            ensure!(
                response.status().is_success(),
                "TURN credential provider failed"
            );
            response.json::<CredentialsBody>().await?.ice_servers
        }
    };
    let record = Record {
        id: format!("turn-scope:{}", scope.id),
        revision: 1,
        context: scope.context.clone(),
        category: "turn".into(),
        feature: "turn".into(),
        provider: id.clone(),
        model: match provider {
            TurnProvider::Coturn { .. } => "coturn",
            TurnProvider::Cloudflare { .. } => "cloudflare-turn",
        }
        .into(),
        session_id: scope.id.clone(),
        started_at_ms: scope.started_at_ms,
        observed_at_ms: scope.started_at_ms,
        status: "awaiting_usage".into(),
        completeness: "pending".into(),
        accounting_boundary: "turn-client-transport-provider-defined".into(),
        ..Default::default()
    };
    meter.journal.import(vec![record]).await?;
    Ok(Credentials {
        scope_id: scope.id,
        ice_servers: servers,
    })
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CredentialsBody {
    ice_servers: Vec<iceserver::IceServer>,
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageQuery {
    #[serde(default)]
    cursor: u64,
    limit: Option<usize>,
}
fn operator(s: &AppState) -> bool {
    !s.config.auth.tokens.is_empty()
}
pub(crate) fn route() -> Router<AppState> {
    Router::new()
        .route("/api/usage", get(index))
        .route("/api/usage/totals", get(totals))
        .route("/api/usage/turn/credentials", post(issue))
        .route("/api/usage/turn/coturn", post(ingest_coturn))
}
async fn index(State(s): State<AppState>, Query(q): Query<UsageQuery>) -> Response {
    if !operator(&s) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let m = &s.usage;
    match m.journal.page(q.cursor, q.limit.unwrap_or(256)).await {
        Ok(mut p) => {
            if attach_collection_warnings(&m.journal, &mut p)
                .await
                .is_err()
            {
                p.warnings.push("node_warnings_unavailable".into());
            }
            for source in ["nodes", "turn"] {
                let key = format!("health:{source}");
                let ok = m
                    .journal
                    .states(&key)
                    .await
                    .ok()
                    .is_some_and(|v| v.iter().any(|(k, v)| k == &key && v == "ok"));
                if !ok {
                    p.warnings.push(format!("{source}_collection_incomplete"));
                }
            }
            Json(p).into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
async fn attach_collection_warnings(journal: &Journal, page: &mut Page) -> Result<()> {
    let health = journal.states("health:nodes").await?;
    if !health
        .iter()
        .any(|(key, value)| key == "health:nodes" && value == "ok")
    {
        page.warnings.push("nodes_collection_incomplete".into());
    }
    for (key, _) in journal.states("node-warning:").await? {
        if let Some(source_warning) = key.strip_prefix("node-warning:") {
            page.warnings.push(format!("node:{source_warning}"));
        }
    }
    Ok(())
}
fn node_warning_states(
    alias: &str,
    generation: &str,
    warnings: &[String],
) -> Vec<(String, String)> {
    warnings
        .iter()
        .map(|warning| {
            (
                format!("node-warning:{alias}:{generation}:{warning}"),
                "1".into(),
            )
        })
        .collect()
}
/// Accumulated all-time totals, grouped by node/stream/measurement key.
/// Paging `/api/usage` remains the replay feed; totals are an O(1) dashboard
/// view maintained by the same journal transaction.
async fn totals(State(s): State<AppState>) -> Response {
    if !operator(&s) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match s.usage.journal.totals().await {
        Ok(rows) => Json(TotalsResponse { totals: rows }).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TotalsResponse {
    totals: Vec<journal::TotalRow>,
}
async fn issue(State(s): State<AppState>, Json(r): Json<CredentialsRequest>) -> Response {
    if !operator(&s) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match credentials(&s, r).await {
        Ok(r) => Json(r).into_response(),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}
/// A collector submits cumulative allocation counters, NEVER per-event deltas.
/// instanceId must identify a Coturn process lifetime, not the collector lifetime.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoturnSnapshot {
    pub provider_id: String,
    pub scope_id: String,
    pub instance_id: String,
    pub allocation_id: String,
    pub revision: u64,
    pub started_at_ms: i64,
    pub observed_at_ms: i64,
    pub finished: bool,
    pub complete: bool,
    pub client_ingress_bytes: Option<u64>,
    pub client_egress_bytes: Option<u64>,
    pub peer_ingress_bytes: Option<u64>,
    pub peer_egress_bytes: Option<u64>,
}
/// One snapshot or a batch of them; redeliveries are idempotent, so a
/// rejected batch can be retried whole.
#[derive(Deserialize)]
#[serde(untagged)]
enum CoturnIngest {
    One(CoturnSnapshot),
    Many(Vec<CoturnSnapshot>),
}
async fn ingest_coturn(State(s): State<AppState>, Json(r): Json<CoturnIngest>) -> Response {
    if !operator(&s) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let snapshots = match r {
        CoturnIngest::One(snapshot) => vec![snapshot],
        CoturnIngest::Many(snapshots) => snapshots,
    };
    if snapshots.is_empty() || snapshots.len() > 256 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    for snapshot in snapshots {
        if import_coturn(&s, snapshot).await.is_err() {
            return StatusCode::BAD_REQUEST.into_response();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}
async fn import_coturn(s: &AppState, r: CoturnSnapshot) -> Result<()> {
    let m = &s.usage;
    ensure!(
        s.config
            .usage
            .turns
            .iter()
            .any(|p| matches!(p,TurnProvider::Coturn{id,..} if id==&r.provider_id)),
        "unknown Coturn provider"
    );
    let scopes = m
        .journal
        .states(&format!("turn-scope:{}", r.scope_id))
        .await?;
    let scope: Scope = serde_json::from_str(
        &scopes
            .into_iter()
            .find(|(k, _)| k == &format!("turn-scope:{}", r.scope_id))
            .context("unknown scope")?
            .1,
    )?;
    let record = coturn_record(scope, &r)?;
    // A replayed snapshot was already applied; leave the record and the
    // marker revision untouched instead of churning the feed.
    if m.journal
        .get(&record.id)
        .await?
        .is_some_and(|old| old.revision >= r.revision)
    {
        return Ok(());
    }
    // The scope marker is diagnostic only; allocation records carry the usage.
    if let Some(mut marker) = m.journal.get(&format!("turn-scope:{}", r.scope_id)).await? {
        marker.revision += 1;
        marker.status = "observed".into();
        marker.completeness = "not_applicable".into();
        m.journal.import(vec![record, marker]).await?;
    } else {
        m.journal.import(vec![record]).await?;
    }
    Ok(())
}

fn coturn_record(scope: Scope, r: &CoturnSnapshot) -> Result<Record> {
    ensure!(
        r.revision > 0 && r.observed_at_ms >= r.started_at_ms,
        "invalid snapshot"
    );
    ensure!(
        scope.provider_id == r.provider_id,
        "scope/provider mismatch"
    );
    ensure!(
        r.started_at_ms >= scope.started_at_ms && r.started_at_ms <= scope.expires_at_ms,
        "allocation outside TURN credential scope"
    );
    ensure!(
        !r.complete
            || [
                r.client_ingress_bytes,
                r.client_egress_bytes,
                r.peer_ingress_bytes,
                r.peer_egress_bytes,
            ]
            .into_iter()
            .all(|value| value.is_some()),
        "complete allocation is missing counters"
    );
    for id in [&r.instance_id, &r.allocation_id] {
        ensure!(
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
            "invalid allocation identity"
        );
    }
    let mut measurements = BTreeMap::new();
    for (key, value) in [
        ("turn.client.ingress.bytes", r.client_ingress_bytes),
        ("turn.client.egress.bytes", r.client_egress_bytes),
        ("turn.peer.ingress.bytes", r.peer_ingress_bytes),
        ("turn.peer.egress.bytes", r.peer_egress_bytes),
    ] {
        if let Some(value) = value {
            measurements.insert(key.into(), value);
        }
    }
    Ok(Record {
        id: format!(
            "coturn:{}:{}:{}",
            r.provider_id, r.instance_id, r.allocation_id
        ),
        revision: r.revision,
        context: scope.context,
        category: "turn".into(),
        feature: "turn".into(),
        provider: r.provider_id.clone(),
        model: "coturn".into(),
        node_id: r.instance_id.clone(),
        session_id: r.allocation_id.clone(),
        started_at_ms: r.started_at_ms,
        observed_at_ms: r.observed_at_ms,
        ended_at_ms: r.finished.then_some(r.observed_at_ms),
        status: if r.finished { "completed" } else { "active" }.into(),
        completeness: if r.complete { "complete" } else { "incomplete" }.into(),
        accounting_boundary: "coturn-allocation-client-and-peer-socket-counters".into(),
        measurements,
        ..Default::default()
    })
}

/// Extract one customIdentifier row's cumulative client-side totals.
fn cloudflare_sums(row: &Value) -> Result<(u64, u64)> {
    let ingress = row["sum"]["ingressBytes"]
        .as_u64()
        .context("missing ingress")?;
    let egress = row["sum"]["egressBytes"]
        .as_u64()
        .context("missing egress")?;
    Ok((ingress, egress))
}
fn cloudflare_groups_by_scope(groups: &[Value]) -> Result<std::collections::HashMap<&str, &Value>> {
    let mut indexed = std::collections::HashMap::with_capacity(groups.len());
    for row in groups {
        let scope_id = row["dimensions"]["customIdentifier"]
            .as_str()
            .context("TURN analytics row has no customIdentifier")?;
        ensure!(
            indexed.insert(scope_id, row).is_none(),
            "duplicate TURN analytics customIdentifier"
        );
    }
    Ok(indexed)
}
pub(crate) fn spawn(s: AppState) -> tokio::task::JoinHandle<()> {
    let lease_ttl_ms = (s
        .config
        .cluster_state
        .leader_lease_ttl_secs
        .saturating_mul(1000))
    .min(i64::MAX as u64) as i64;
    let cluster = s.cluster.clone();
    let cancel = s.cancel.clone();
    tokio::spawn(crate::service::cluster_state::run_leader_lease_loop(
        cluster,
        cancel,
        crate::service::cluster_state::USAGE_LEADER_ROLE,
        lease_ttl_ms,
        move |leader| {
            // Node journals are live feeds; poll them on a short cadence.
            let nodes = s.clone();
            let nodes_leader = leader.clone();
            let nodes_handle = tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(5));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let mut warned: HashMap<String, (String, Vec<String>)> = HashMap::new();
                loop {
                    tokio::select! {
                        biased;
                        _ = nodes.cancel.cancelled() => break,
                        _ = interval.tick() => {}
                    }
                    if !nodes_leader.is_valid() {
                        continue;
                    }
                    let result = collect_nodes(nodes.clone(), &nodes_leader, &mut warned).await;
                    if nodes.cancel.is_cancelled() {
                        break;
                    }
                    if !nodes_leader.is_valid() {
                        continue;
                    }
                    let _ = nodes
                        .usage
                        .journal
                        .set_state(
                            "health:nodes",
                            if result.is_ok() { "ok" } else { "incomplete" },
                        )
                        .await;
                    if let Err(e) = result {
                        tracing::warn!("nodes usage collection incomplete: {e}");
                    }
                }
            });
            // Cloudflare analytics is delayed (the provider documents roughly 30 s)
            // and cumulative, so a one-minute cadence suffices; a slow analytics call
            // must never starve node collection.
            let turn_handle = tokio::spawn(collect_loop(
                s,
                leader,
                Duration::from_secs(60),
                "turn",
                collect_cloudflare,
            ));
            vec![nodes_handle, turn_handle]
        },
    ))
}
async fn collect_loop<F, Fut>(
    s: AppState,
    leader: std::sync::Arc<crate::service::cluster_state::LeaderState>,
    step: Duration,
    source: &'static str,
    collect: F,
) where
    F: Fn(AppState, std::sync::Arc<crate::service::cluster_state::LeaderState>) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let mut interval = tokio::time::interval(step);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = s.cancel.cancelled() => break,
            _ = interval.tick() => {}
        }
        if !leader.is_valid() {
            continue;
        }
        let result = collect(s.clone(), leader.clone()).await;
        if s.cancel.is_cancelled() {
            break;
        }
        if !leader.is_valid() {
            continue;
        }
        let _ = s
            .usage
            .journal
            .set_state(
                &format!("health:{source}"),
                if result.is_ok() { "ok" } else { "incomplete" },
            )
            .await;
        if let Err(e) = result {
            tracing::warn!("{source} usage collection incomplete: {e}");
        }
    }
}
async fn collect_nodes(
    s: AppState,
    leader: &crate::service::cluster_state::LeaderState,
    warned: &mut HashMap<String, (String, Vec<String>)>,
) -> Result<()> {
    let m = &s.usage;
    let mut failed = false;
    for node in s.nodes.nodes() {
        let alias = node.alias.clone();
        if s.cancel.is_cancelled() || !leader.is_valid() {
            return Ok(());
        }
        let result = async {
            let source = format!("node:{alias}:{}", node.url);
            let mut cursor = m.journal.states(&format!("node-cursor:{source}")).await?
                .into_iter().find(|(k, _)| k == &format!("node-cursor:{source}"))
                .and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
            let identity_key = format!("source-identity:{source}");
            let identities = m.journal.states(&identity_key).await?;
            let mut previous = identities.into_iter().find(|(k, _)| k == &identity_key).map(|(_, v)| v);
            // Drain bounded pages per pass; the committed cursor and its journal generation form the ack.
            for _ in 0..8 {
                if s.cancel.is_cancelled() || !leader.is_valid() {
                    return Ok::<_, anyhow::Error>(());
                }
                let request = s.node_client.request_client().get(format!("{}/api/usage", node.url.trim_end_matches('/'))).bearer_auth(&node.token);
                let mut params = vec![("cursor", cursor.to_string())];
                if let Some(journal_id) = &previous {
                    params.push(("ack", cursor.to_string()));
                    params.push(("ackJournalId", journal_id.clone()));
                }
                let response = request.query(&params).send().await?;
                ensure!(response.status().is_success(), "node usage unavailable");
                let mut page: Page = response.json().await?;
                if !page.warnings.is_empty() {
                    let seen = (page.journal_id.clone(), page.warnings.clone());
                    if warned.get(&alias) != Some(&seen) {
                        tracing::warn!(node = alias, warnings = ?page.warnings, "node usage journal warning");
                        warned.insert(alias.clone(), seen);
                    }
                }
                if previous.as_deref() != Some(page.journal_id.as_str()) {
                    // Never apply an old-generation cursor as an ack. First contact already fetched from zero.
                    if previous.is_some() || cursor != 0 {
                        let response = s.node_client.request_client().get(format!("{}/api/usage", node.url.trim_end_matches('/')))
                            .bearer_auth(&node.token).send().await?;
                        ensure!(response.status().is_success(), "node usage unavailable");
                        page = response.json().await?;
                    }
                    previous = Some(page.journal_id.clone());
                }
                if s.cancel.is_cancelled() || !leader.is_valid() {
                    return Ok::<_, anyhow::Error>(());
                }
                let generation = page.journal_id.clone();
                let warnings = node_warning_states(&alias, &generation, &page.warnings);
                m.journal.import_with_state(page.records, vec![
                    (identity_key.clone(), generation.clone()),
                    (format!("node-cursor:{source}"), page.cursor.to_string()),
                ].into_iter().chain(warnings).collect()).await?;
                m.journal.prune_states(&format!("node-warning:{alias}:"), &format!("node-warning:{alias}:{generation}:")).await?;
                cursor = page.cursor;
                if !page.has_more { break; }
            }
            Ok::<_, anyhow::Error>(())
        }.await;
        if result.is_err() {
            failed = true;
        }
    }
    ensure!(!failed, "one or more nodes unavailable");
    Ok(())
}
/// Cloudflare reports client-side totals grouped by customIdentifier. Query
/// once per TURN key per tick instead of once per scope, then distribute the
/// rows to the scopes liveman issued.
async fn collect_cloudflare(
    s: AppState,
    leader: std::sync::Arc<crate::service::cluster_state::LeaderState>,
) -> Result<()> {
    let m = &s.usage;
    let mut scopes: Vec<Scope> = Vec::new();
    for (key, value) in m.journal.states("turn-scope:").await? {
        if s.cancel.is_cancelled() || !leader.is_valid() {
            return Ok(());
        }
        let scope: Scope = serde_json::from_str(&value)?;
        // Re-read recent scopes after expiry to absorb late analytics, then
        // delete the registry entry so the collector's working set stays
        // bounded. The marker record remains in the journal; the state is
        // only the registry.
        if now_ms() > scope.expires_at_ms + 24 * 3600 * 1000 {
            if let Err(e) = m.journal.delete_state(&key).await {
                tracing::warn!("expired TURN scope cleanup failed: {e}");
            }
            continue;
        }
        scopes.push(scope);
    }
    let mut by_provider: std::collections::HashMap<String, Vec<Scope>> = Default::default();
    for scope in scopes {
        by_provider
            .entry(scope.provider_id.clone())
            .or_default()
            .push(scope);
    }
    let mut failed = false;
    for (provider_id, scopes) in by_provider {
        if s.cancel.is_cancelled() || !leader.is_valid() {
            return Ok(());
        }
        let result = async {
            let Some(TurnProvider::Cloudflare {
                account_id,
                key_id,
                analytics_token,
                ..
            }) = s
                .config
                .usage
                .turns
                .iter()
                .find(|p| p.id() == provider_id)
            else {
                // Coturn scopes are collected through the ingest API instead.
                return Ok::<_, anyhow::Error>(());
            };
            let from = chrono::DateTime::from_timestamp_millis(
                scopes
                    .iter()
                    .map(|scope| scope.started_at_ms)
                    .min()
                    .context("empty scope group")?,
            )
            .context("invalid start")?
            .to_rfc3339();
            let to = chrono::DateTime::from_timestamp_millis(now_ms())
                .context("invalid time")?
                .to_rfc3339();
            let response=s.node_client.request_client().post("https://api.cloudflare.com/client/v4/graphql").bearer_auth(analytics_token).json(&json!({"query":"query($account:String!,$from:Time!,$to:Time!,$key:String!){viewer{accounts(filter:{accountTag:$account}){callsTurnUsageAdaptiveGroups(limit:10000,filter:{datetime_geq:$from,datetime_leq:$to,keyId:$key}){dimensions{customIdentifier}sum{egressBytes ingressBytes}}}}}","variables":{"account":account_id,"from":from,"to":to,"key":key_id}})).send().await?;
            ensure!(response.status().is_success(), "TURN analytics unavailable");
            let body: Value = response.json().await?;
            ensure!(
                body.get("errors")
                    .is_none_or(|v| v.is_null() || v.as_array().is_some_and(|v| v.is_empty())),
                "TURN analytics errors"
            );
            let groups = body["data"]["viewer"]["accounts"][0]["callsTurnUsageAdaptiveGroups"]
                .as_array()
                .context("invalid TURN analytics")?;
            ensure!(groups.len() < 10_000, "TURN analytics truncated");
            let groups_by_scope = cloudflare_groups_by_scope(groups)?;
            for scope in &scopes {
                if s.cancel.is_cancelled() || !leader.is_valid() {
                    return Ok::<_, anyhow::Error>(());
                }
                let row = groups_by_scope.get(scope.id.as_str()).copied();
                // No row yet means the provider reports nothing for this
                // identifier; import zeros like a reachable provider would.
                let (ingress, egress) = match row {
                    Some(row) => cloudflare_sums(row)?,
                    None => (0, 0),
                };
                import_cloudflare_scope(m, scope, ingress, egress).await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if result.is_err() {
            failed = true;
        }
    }
    ensure!(!failed, "TURN analytics collection failed");
    Ok(())
}
/// Apply one scope's provider-reported totals to its marker record. A stable
/// analytics response is still not a provider invoice.
async fn import_cloudflare_scope(
    m: &Meter,
    scope: &Scope,
    ingress: u64,
    egress: u64,
) -> Result<()> {
    let id = format!("turn-scope:{}", scope.id);
    let Some(mut record) = m.journal.get(&id).await? else {
        return Ok(());
    };
    let completeness = cloudflare_completeness(scope, now_ms());
    let ended_at = (now_ms() > scope.expires_at_ms).then_some(scope.expires_at_ms);
    // Analytics is polled on a one-minute cadence for the whole scope
    // lifetime; skip the import (and its revision) when nothing changed.
    let unchanged = record.status == "provider_reported"
        && record.completeness == completeness
        && record.ended_at_ms == ended_at
        && record.measurements.get("turn.client.ingress.bytes") == Some(&ingress)
        && record.measurements.get("turn.client.egress.bytes") == Some(&egress);
    if unchanged {
        return Ok(());
    }
    record.revision += 1;
    record.observed_at_ms = now_ms();
    record.model = "cloudflare-turn".into();
    record.status = "provider_reported".into();
    record.completeness = completeness.into();
    record.accounting_boundary = "cloudflare-turn-client-transport-including-turn-overhead".into();
    record
        .measurements
        .insert("turn.client.ingress.bytes".into(), ingress);
    record
        .measurements
        .insert("turn.client.egress.bytes".into(), egress);
    record.ended_at_ms = ended_at;
    m.journal.import(vec![record]).await
}

fn cloudflare_completeness(scope: &Scope, now: i64) -> &'static str {
    if now < scope.expires_at_ms.saturating_add(30_000) {
        "pending"
    } else {
        "complete"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(provider_id: &str) -> Scope {
        Scope {
            id: "scope-1".into(),
            context: Context {
                resource_id: "meeting".into(),
                participant_id: "speaker".into(),
                ..Default::default()
            },
            provider_id: provider_id.into(),
            started_at_ms: 10,
            expires_at_ms: 20,
        }
    }

    #[test]
    fn cloudflare_scope_stays_pending_until_expiry_and_analytics_delay() {
        let scope = scope("cloud");
        assert_eq!(cloudflare_completeness(&scope, 30_019), "pending");
        assert_eq!(cloudflare_completeness(&scope, 30_020), "complete");
    }

    fn snapshot() -> CoturnSnapshot {
        CoturnSnapshot {
            provider_id: "relay".into(),
            scope_id: "scope-1".into(),
            instance_id: "pod-1".into(),
            allocation_id: "allocation-1".into(),
            revision: 2,
            started_at_ms: 10,
            observed_at_ms: 30,
            finished: true,
            complete: true,
            client_ingress_bytes: Some(100),
            client_egress_bytes: Some(200),
            peer_ingress_bytes: Some(300),
            peer_egress_bytes: Some(400),
        }
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn meter_configuration_accepts_valid_provider_setups() {
        let conn = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let cfg = Config {
            turns: vec![TurnProvider::Coturn {
                id: "relay".into(),
                urls: vec!["turn:relay.test:3478".into()],
                secret: "test-secret".into(),
            }],
        };
        assert!(Meter::open(&cfg, conn.clone()).await.is_ok());
        let mut empty_id = cfg.clone();
        empty_id.turns[0] = TurnProvider::Coturn {
            id: String::new(),
            urls: vec!["turn:relay.test:3478".into()],
            secret: "test-secret".into(),
        };
        assert!(Meter::open(&empty_id, conn.clone()).await.is_err());
        let mut no_urls = cfg;
        no_urls.turns[0] = TurnProvider::Coturn {
            id: "relay".into(),
            urls: vec![],
            secret: "test-secret".into(),
        };
        assert!(Meter::open(&no_urls, conn).await.is_err());
    }

    #[test]
    fn coturn_snapshot_maps_all_sides_and_rejects_bad_identity_or_time() {
        let record = coturn_record(scope("relay"), &snapshot()).unwrap();
        assert_eq!(record.id, "coturn:relay:pod-1:allocation-1");
        assert_eq!(record.context.resource_id, "meeting");
        assert_eq!(record.measurements["turn.client.ingress.bytes"], 100);
        assert_eq!(record.measurements["turn.client.egress.bytes"], 200);
        assert_eq!(record.measurements["turn.peer.ingress.bytes"], 300);
        assert_eq!(record.measurements["turn.peer.egress.bytes"], 400);
        assert_eq!(record.status, "completed");
        assert_eq!(record.completeness, "complete");

        let mut bad = snapshot();
        bad.instance_id = "pod/token".into();
        assert!(coturn_record(scope("relay"), &bad).is_err());
        bad = snapshot();
        bad.revision = 0;
        assert!(coturn_record(scope("relay"), &bad).is_err());
        bad = snapshot();
        bad.observed_at_ms = 9;
        assert!(coturn_record(scope("relay"), &bad).is_err());
        bad = snapshot();
        bad.client_ingress_bytes = None;
        assert!(coturn_record(scope("relay"), &bad).is_err());
        bad = snapshot();
        bad.started_at_ms = 21;
        assert!(coturn_record(scope("relay"), &bad).is_err());
        assert!(coturn_record(scope("other"), &snapshot()).is_err());
    }

    #[test]
    fn turn_provider_debug_redacts_config_secrets() {
        let cfg = Config {
            turns: vec![
                TurnProvider::Coturn {
                    id: "relay".into(),
                    urls: vec!["turn:relay.test:3478".into()],
                    secret: "coturn-shared-secret".into(),
                },
                TurnProvider::Cloudflare {
                    id: "cloud".into(),
                    account_id: "acc".into(),
                    key_id: "key".into(),
                    key_token: "cloudflare-key-token".into(),
                    analytics_token: "cloudflare-analytics-token".into(),
                },
            ],
        };
        let dump = format!("{cfg:?}");
        assert!(dump.contains("[redacted]"));
        for leaked in [
            "coturn-shared-secret",
            "cloudflare-key-token",
            "cloudflare-analytics-token",
        ] {
            assert!(!dump.contains(leaked));
        }
    }

    #[test]
    fn cloudflare_sums_extract_rows_and_reject_invalid_values() {
        let row = json!({"sum":{"ingressBytes":12,"egressBytes":34}});
        assert_eq!(cloudflare_sums(&row).unwrap(), (12, 34));
        assert!(cloudflare_sums(&json!({"sum":{"ingressBytes":1}})).is_err());
    }

    #[test]
    fn cloudflare_groups_are_indexed_by_unique_scope() {
        let groups = vec![
            json!({"dimensions":{"customIdentifier":"a"},"sum":{"ingressBytes":1,"egressBytes":2}}),
            json!({"dimensions":{"customIdentifier":"b"},"sum":{"ingressBytes":3,"egressBytes":4}}),
        ];
        let indexed = cloudflare_groups_by_scope(&groups).unwrap();
        assert_eq!(cloudflare_sums(indexed["a"]).unwrap(), (1, 2));
        assert_eq!(cloudflare_sums(indexed["b"]).unwrap(), (3, 4));
        assert!(cloudflare_groups_by_scope(&[groups[0].clone(), groups[0].clone()]).is_err());
        assert!(cloudflare_groups_by_scope(&[json!({"sum":{}})]).is_err());
    }
}
