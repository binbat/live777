//! Unified node usage metering and durable replay.
use crate::AppState;
use anyhow::{Result, ensure};
use axum::{
    Json, Router,
    extract::{Query, State},
    response::{IntoResponse, Response},
    routing::get,
};
use http::StatusCode;
use live777_usage::Page;
use serde::Deserialize;
use std::time::Duration;

mod journal;
use journal::Journal;

#[derive(Clone)]
pub(crate) struct Meter {
    pub journal: Journal,
}
impl Meter {
    /// The usage journal lives in liveman's configured database (the same
    /// Sea-ORM connection the rest of the service uses), so the meter is
    /// always available when the feature is compiled in.
    pub async fn open(db: sea_orm::DatabaseConnection) -> Result<Self> {
        Ok(Self {
            journal: Journal::open(db).await?,
        })
    }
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
}
async fn index(State(s): State<AppState>, Query(q): Query<UsageQuery>) -> Response {
    if !operator(&s) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let m = &s.usage;
    match m.journal.page(q.cursor, q.limit.unwrap_or(256)).await {
        Ok(mut p) => {
            let ok = m
                .journal
                .states("health:nodes")
                .await
                .ok()
                .is_some_and(|v| v.iter().any(|(k, v)| k == "health:nodes" && v == "ok"));
            if !ok {
                p.warnings.push("nodes_collection_incomplete".into());
            }
            Json(p).into_response()
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
/// Accumulated all-time totals, grouped by node/stream/measurement key.
/// O(1) rollup for dashboards; paging `/api/usage` remains the replay feed.
async fn totals(State(s): State<AppState>) -> Response {
    if !operator(&s) {
        return StatusCode::FORBIDDEN.into_response();
    }
    match s.usage.journal.totals().await {
        Ok(rows) => Json(TotalsResponse { totals: rows }).into_response(),
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TotalsResponse {
    totals: Vec<journal::TotalRow>,
}
pub(crate) fn spawn(s: AppState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {_=interval.tick()=>{},_=s.cancel.cancelled()=>break}
            let result = collect_nodes(&s).await;
            let _ = s
                .usage
                .journal
                .set_state(
                    "health:nodes",
                    if result.is_ok() { "ok" } else { "incomplete" },
                )
                .await;
            if let Err(e) = result {
                tracing::warn!(
                    "node usage collection incomplete; retrying from persisted cursors: {e}"
                );
            }
        }
    });
}
async fn collect_nodes(s: &AppState) -> Result<()> {
    let m = &s.usage;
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
                m.journal
                    .import_with_state(
                        page.records,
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
