//! Unified node and TURN usage, standard cost calculation, and durable replay.
use crate::AppState;
use anyhow::{Context as _, Result, ensure};
use axum::{
    Json, Router,
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use http::StatusCode;
use live777_usage::{Context, Journal, Page, Rate, Record, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
pub mod coturn_collector;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub database: Option<String>,
    pub rates_file: Option<String>,
    pub default_turn: Option<String>,
    pub turns: Vec<TurnProvider>,
}
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("database", &self.database)
            .field("rates_file", &self.rates_file)
            .field("default_turn", &self.default_turn)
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
    if let Some(id) = &cfg.default_turn {
        // Managed TURN makes every attributed WHIP/WHEP POST depend on the
        // meter; a partial config must fail startup instead of failing
        // signaling at runtime.
        ensure!(
            cfg.database.is_some(),
            "usage.default_turn requires usage.database"
        );
        ensure!(
            cfg.turns.iter().any(|p| p.id() == id),
            "unknown default TURN provider"
        );
    }
    Ok(())
}
#[derive(Clone)]
pub(crate) struct Meter {
    pub journal: Journal,
    rates: Arc<Vec<Rate>>,
}
impl Meter {
    pub fn open(cfg: &Config) -> Result<Option<Self>> {
        validate_turn_config(cfg)?;
        let Some(path) = &cfg.database else {
            return Ok(None);
        };
        let rates = live777_usage::load_rates(cfg.rates_file.as_deref())?;
        Ok(Some(Self {
            journal: Journal::open(path)?,
            rates: Arc::new(rates),
        }))
    }
    async fn price(&self, record: &mut Record) -> Result<()> {
        if let Some(old) = self.journal.get(&record.id).await? {
            record.rates = old.rates;
            record.price();
        } else {
            record.freeze_rates(&self.rates);
        }
        Ok(())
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
    let meter = state.usage.as_ref().context("usage disabled")?;
    let id = r
        .provider_id
        .as_ref()
        .or(state.config.usage.default_turn.as_ref())
        .context("no TURN provider selected")?;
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
            let response=state.client.post(format!("https://rtc.live.cloudflare.com/v1/turn/keys/{key_id}/credentials/generate-ice-servers"))
                .bearer_auth(key_token).json(&json!({"ttl":ttl,"customIdentifier":scope.id})).send().await?;
            ensure!(
                response.status().is_success(),
                "TURN credential provider failed"
            );
            response.json::<CredentialsBody>().await?.ice_servers
        }
    };
    let mut record = Record {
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
    meter.price(&mut record).await?;
    meter.journal.import(vec![record], None).await?;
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
    resource_id: Option<String>,
    limit: Option<usize>,
}
fn operator(s: &AppState) -> bool {
    !s.config.auth.tokens.is_empty()
}
pub(crate) fn route() -> Router<AppState> {
    Router::new()
        .route("/api/usage", get(index))
        .route("/api/usage/turn/credentials", post(issue))
        .route("/api/usage/turn/coturn", post(ingest_coturn))
}
async fn index(State(s): State<AppState>, Query(q): Query<UsageQuery>) -> Response {
    if !operator(&s) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(m) = &s.usage else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match m
        .journal
        .page(q.cursor, q.resource_id, q.limit.unwrap_or(256))
        .await
    {
        Ok(mut p) => {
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
async fn ingest_coturn(State(s): State<AppState>, Json(r): Json<CoturnSnapshot>) -> Response {
    if !operator(&s) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match import_coturn(&s, r).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}
async fn import_coturn(s: &AppState, r: CoturnSnapshot) -> Result<()> {
    let m = s.usage.as_ref().context("usage disabled")?;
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
    let mut record = coturn_record(scope, &r)?;
    // A replayed snapshot was already applied; leave the record and the
    // marker revision untouched instead of churning the feed.
    if m.journal
        .get(&record.id)
        .await?
        .is_some_and(|old| old.revision >= r.revision)
    {
        return Ok(());
    }
    m.price(&mut record).await?;
    // The scope marker is diagnostic only; allocation records carry the cost.
    if let Some(mut marker) = m.journal.get(&format!("turn-scope:{}", r.scope_id)).await? {
        marker.revision += 1;
        marker.status = "observed".into();
        marker.completeness = "not_applicable".into();
        marker.cost_status = "not_applicable".into();
        m.journal.import(vec![record, marker], None).await?;
    } else {
        m.journal.import(vec![record], None).await?;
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

fn cloudflare_totals(groups: &[Value]) -> Result<(u64, u64)> {
    ensure!(groups.len() < 10_000, "TURN analytics truncated");
    let mut ingress = 0u64;
    let mut egress = 0u64;
    for row in groups {
        ingress = ingress
            .checked_add(
                row["sum"]["ingressBytes"]
                    .as_u64()
                    .context("missing ingress")?,
            )
            .context("overflow")?;
        egress = egress
            .checked_add(
                row["sum"]["egressBytes"]
                    .as_u64()
                    .context("missing egress")?,
            )
            .context("overflow")?;
    }
    Ok((ingress, egress))
}
pub(crate) fn spawn(s: AppState) {
    if s.usage.is_none() {
        return;
    }
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {_=interval.tick()=>{},_=s.cancel.cancelled()=>break}
            let nodes = collect_nodes(&s).await;
            let _ = s
                .usage
                .as_ref()
                .unwrap()
                .journal
                .set_state(
                    "health:nodes",
                    if nodes.is_ok() { "ok" } else { "incomplete" },
                )
                .await;
            if let Err(_e) = nodes {
                tracing::warn!("node usage collection incomplete; retrying from persisted cursors");
            }
            let turn = collect_cloudflare(&s).await;
            let _ = s
                .usage
                .as_ref()
                .unwrap()
                .journal
                .set_state(
                    "health:turn",
                    if turn.is_ok() { "ok" } else { "incomplete" },
                )
                .await;
            if let Err(_e) = turn {
                tracing::warn!("TURN usage collection incomplete; retaining previous observations");
            }
        }
    });
}
async fn collect_nodes(s: &AppState) -> Result<()> {
    let m = s.usage.as_ref().unwrap();
    let mut failed = false;
    for (alias, node) in s.storage.get_map_nodes() {
        let result = async {
            let source = format!("node:{alias}:{}", node.url);
            let mut cursor = m
                .journal
                .states(&format!("node-cursor:{source}"))
                .await?
                .into_iter()
                .find(|(k, _)| k == &format!("node-cursor:{source}"))
                .and_then(|(_, v)| v.parse().ok())
                .unwrap_or(0);
            // Drain bounded pages per pass; a busy node cannot starve others.
            // The committed cursor doubles as the retention ack: the node
            // deletes journal segments fully below it, so acknowledged data
            // shrinks the edge journal instead of growing it forever.
            for _ in 0..8 {
                let response = s
                    .client
                    .get(format!("{}/api/usage", node.url.trim_end_matches('/')))
                    .bearer_auth(&node.token)
                    .query(&[("cursor", cursor.to_string()), ("ack", cursor.to_string())])
                    .send()
                    .await?;
                ensure!(response.status().is_success(), "node usage unavailable");
                let mut page: Page = response.json().await?;
                if !page.warnings.is_empty() {
                    // e.g. the node capped its un-acked journal and dropped
                    // the oldest segments: surface the loss, never hide it.
                    tracing::warn!(node = alias, warnings = ?page.warnings, "node usage journal warning");
                }
                let identity_key = format!("source-identity:{source}");
                let identities = m.journal.states(&identity_key).await?;
                let previous = identities
                    .into_iter()
                    .find(|(k, _)| k == &identity_key)
                    .map(|(_, v)| v);
                if previous.as_deref() != Some(page.journal_id.as_str()) {
                    // A replaced node journal has an unrelated cursor space;
                    // replay from zero and NEVER ack old-generation data away.
                    let response = s
                        .client
                        .get(format!("{}/api/usage", node.url.trim_end_matches('/')))
                        .bearer_auth(&node.token)
                        .send()
                        .await?;
                    ensure!(response.status().is_success(), "node usage unavailable");
                    page = response.json().await?;
                }
                for record in &mut page.records {
                    m.price(record).await?;
                }
                m.journal
                    .import_with_state(
                        page.records,
                        None,
                        vec![
                            (identity_key, page.journal_id),
                            (format!("node-cursor:{source}"), page.cursor.to_string()),
                        ],
                    )
                    .await?;
                cursor = page.cursor;
                if !page.has_more {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if result.is_err() {
            failed = true;
        }
    }
    ensure!(!failed, "one or more nodes unavailable");
    Ok(())
}
async fn collect_cloudflare(s: &AppState) -> Result<()> {
    let m = s.usage.as_ref().unwrap();
    let scopes = m.journal.states("turn-scope:").await?;
    for (_, value) in scopes {
        let scope: Scope = serde_json::from_str(&value)?;
        // Re-read recent scopes after expiry to absorb late analytics. Historical
        // backfill remains possible by extending expiry in the private registry.
        if now_ms() > scope.expires_at_ms + 24 * 3600 * 1000 {
            continue;
        }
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
            .find(|p| p.id() == scope.provider_id)
        else {
            continue;
        };
        let from = chrono::DateTime::from_timestamp_millis(scope.started_at_ms)
            .context("invalid start")?
            .to_rfc3339();
        let to = chrono::DateTime::from_timestamp_millis(now_ms())
            .context("invalid time")?
            .to_rfc3339();
        let response=s.client.post("https://api.cloudflare.com/client/v4/graphql").bearer_auth(analytics_token).json(&json!({"query":"query($account:String!,$from:Time!,$to:Time!,$key:String!,$scope:String!){viewer{accounts(filter:{accountTag:$account}){callsTurnUsageAdaptiveGroups(limit:10000,filter:{datetime_geq:$from,datetime_leq:$to,keyId:$key,customIdentifier:$scope}){dimensions{customIdentifier}sum{egressBytes ingressBytes}}}}}","variables":{"account":account_id,"from":from,"to":to,"key":key_id,"scope":scope.id}})).send().await?;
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
        let (ingress, egress) = cloudflare_totals(groups)?;
        let id = format!("turn-scope:{}", scope.id);
        let Some(mut record) = m.journal.get(&id).await? else {
            continue;
        };
        let completeness = if now_ms() < scope.started_at_ms + 30_000 {
            "pending"
        } else {
            "complete"
        };
        let ended_at = (now_ms() > scope.expires_at_ms).then_some(scope.expires_at_ms);
        // Analytics is polled every few seconds for the whole scope lifetime;
        // skip the import (and its revision) when nothing observed changed.
        let unchanged = record.status == "provider_reported"
            && record.completeness == completeness
            && record.ended_at_ms == ended_at
            && record.measurements.get("turn.client.ingress.bytes") == Some(&ingress)
            && record.measurements.get("turn.client.egress.bytes") == Some(&egress);
        if unchanged {
            continue;
        }
        record.revision += 1;
        record.observed_at_ms = now_ms();
        record.model = "cloudflare-turn".into();
        record.status = "provider_reported".into();
        record.completeness = completeness.into();
        record.accounting_boundary =
            "cloudflare-turn-client-transport-including-turn-overhead".into();
        record
            .measurements
            .insert("turn.client.ingress.bytes".into(), ingress);
        record
            .measurements
            .insert("turn.client.egress.bytes".into(), egress);
        record.ended_at_ms = ended_at;
        // A stable analytics response is still not a provider invoice.
        m.price(&mut record).await?;
        m.journal.import(vec![record], None).await?;
    }
    Ok(())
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

    #[test]
    fn meter_configuration_accepts_disabled_and_valid_provider_setups() {
        assert!(Meter::open(&Config::default()).unwrap().is_none());
        let cfg = Config {
            database: Some(":memory:".into()),
            turns: vec![TurnProvider::Coturn {
                id: "relay".into(),
                urls: vec!["turn:relay.test:3478".into()],
                secret: "test-secret".into(),
            }],
            default_turn: Some("relay".into()),
            ..Default::default()
        };
        assert!(Meter::open(&cfg).unwrap().is_some());
        let mut unknown_default = cfg.clone();
        unknown_default.default_turn = Some("missing".into());
        assert!(Meter::open(&unknown_default).is_err());
        // Managed TURN without a journal would fail attributed signaling at
        // runtime, so the partial config is rejected up front.
        let mut no_database = cfg.clone();
        no_database.database = None;
        assert!(Meter::open(&no_database).is_err());
        let mut empty_id = cfg.clone();
        empty_id.turns[0] = TurnProvider::Coturn {
            id: String::new(),
            urls: vec!["turn:relay.test:3478".into()],
            secret: "test-secret".into(),
        };
        assert!(Meter::open(&empty_id).is_err());
        let mut no_urls = cfg;
        no_urls.turns[0] = TurnProvider::Coturn {
            id: "relay".into(),
            urls: vec![],
            secret: "test-secret".into(),
        };
        assert!(Meter::open(&no_urls).is_err());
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
            ..Default::default()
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
    fn cloudflare_totals_sum_groups_and_reject_truncation_and_invalid_values() {
        let groups = vec![
            json!({"sum":{"ingressBytes":12,"egressBytes":34}}),
            json!({"sum":{"ingressBytes":5,"egressBytes":6}}),
        ];
        assert_eq!(cloudflare_totals(&groups).unwrap(), (17, 40));
        assert!(cloudflare_totals(&[json!({"sum":{"ingressBytes":1}})]).is_err());
        assert!(
            cloudflare_totals(&[
                json!({"sum":{"ingressBytes":u64::MAX,"egressBytes":0}}),
                json!({"sum":{"ingressBytes":1,"egressBytes":0}})
            ])
            .is_err()
        );
        assert!(
            cloudflare_totals(&vec![
                json!({"sum":{"ingressBytes":0,"egressBytes":0}});
                10_000
            ])
            .is_err()
        );
    }
}
