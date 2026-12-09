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
use std::{collections::HashMap, time::Duration};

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
            if attach_collection_warnings(&m.journal, &mut p)
                .await
                .is_err()
            {
                p.warnings.push("node_warnings_unavailable".into());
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
    journal_id: &str,
    warnings: &[String],
) -> Vec<(String, String)> {
    warnings
        .iter()
        .map(|warning| {
            (
                format!("node-warning:{alias}:{journal_id}:{warning}"),
                "1".into(),
            )
        })
        .collect()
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
        // Node journal warnings persist as long as the node's generation
        // lives; remember what was logged so a persistent warning is
        // surfaced once per node instead of once per poll.
        let mut warned: HashMap<String, (String, Vec<String>)> = HashMap::new();
        loop {
            tokio::select! {_=interval.tick()=>{},_=s.cancel.cancelled()=>break}
            let result = collect_nodes(&s, &mut warned).await;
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
async fn collect_nodes(
    s: &AppState,
    warned: &mut HashMap<String, (String, Vec<String>)>,
) -> Result<()> {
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
            let identity_key = format!("source-identity:{source}");
            let identities = m.journal.states(&identity_key).await?;
            let mut previous = identities
                .into_iter()
                .find(|(k, _)| k == &identity_key)
                .map(|(_, v)| v);
            // Drain bounded pages per pass; a busy node cannot starve others.
            // The committed cursor, paired with the generation it committed
            // against, doubles as the retention ack: the node deletes journal
            // segments fully below it, so acknowledged data shrinks the edge
            // journal instead of growing it forever.
            for _ in 0..8 {
                let request = s
                    .client
                    .get(format!("{}/api/usage", node.url.trim_end_matches('/')))
                    .bearer_auth(&node.token);
                let mut params = vec![("cursor", cursor.to_string())];
                if let Some(journal_id) = &previous {
                    params.push(("ack", cursor.to_string()));
                    params.push(("ackJournalId", journal_id.clone()));
                }
                let response = request.query(&params).send().await?;
                ensure!(response.status().is_success(), "node usage unavailable");
                let mut page: Page = response.json().await?;
                if !page.warnings.is_empty() {
                    // e.g. the node capped its un-acked journal and dropped
                    // the oldest segments: surface the loss, never hide it —
                    // but only once per node, generation and warning set.
                    let seen = (page.journal_id.clone(), page.warnings.clone());
                    if warned.get(&alias) != Some(&seen) {
                        tracing::warn!(node = alias, warnings = ?page.warnings, "node usage journal warning");
                        warned.insert(alias.clone(), seen);
                    }
                }
                if previous.as_deref() != Some(page.journal_id.as_str()) {
                    // A replaced node journal has an unrelated cursor space;
                    // replay from zero and NEVER ack old-generation data away.
                    // First contact already paged from zero without an ack,
                    // so the page in hand is the from-zero page — fetching
                    // again would return it unchanged.
                    if previous.is_some() || cursor != 0 {
                        let response = s
                            .client
                            .get(format!("{}/api/usage", node.url.trim_end_matches('/')))
                            .bearer_auth(&node.token)
                            .send()
                            .await?;
                        ensure!(response.status().is_success(), "node usage unavailable");
                        page = response.json().await?;
                    }
                    previous = Some(page.journal_id.clone());
                }
                let identity = page.journal_id.clone();
                let warnings = node_warning_states(&alias, &identity, &page.warnings);
                m.journal
                    .import_with_state(
                        page.records,
                        vec![
                            (identity_key.clone(), identity.clone()),
                            (format!("node-cursor:{source}"), page.cursor.to_string()),
                        ]
                        .into_iter()
                        .chain(warnings)
                        .collect(),
                    )
                    .await?;
                // Journal-loss warnings describe one generation; the node
                // forgets them when its journal is replaced, so drop the
                // replaced generations' keys instead of reporting forever.
                m.journal
                    .prune_states(
                        &format!("node-warning:{alias}:"),
                        &format!("node-warning:{alias}:{identity}:"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::Database;

    #[tokio::test]
    async fn node_journal_warnings_are_exposed_in_the_unified_feed() {
        let journal = Journal::open(Database::connect("sqlite::memory:").await.unwrap())
            .await
            .unwrap();
        journal.set_state("health:nodes", "ok").await.unwrap();
        let warnings = node_warning_states(
            "edge-a",
            "generation-1",
            &["journal_truncated_unacked".into()],
        );
        journal
            .set_state(&warnings[0].0, &warnings[0].1)
            .await
            .unwrap();
        let mut page = journal.page(0, 10).await.unwrap();
        attach_collection_warnings(&journal, &mut page)
            .await
            .unwrap();
        assert_eq!(
            page.warnings,
            ["node:edge-a:generation-1:journal_truncated_unacked"]
        );
    }
}
