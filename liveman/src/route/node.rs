use std::{convert::Infallible, time::Duration};

use axum::{
    Json,
    extract::{Path, State},
    response::{
        Sse,
        sse::{Event, KeepAlive},
    },
};
use serde::{Deserialize, Serialize};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tracing::trace;

use crate::{
    AppState,
    error::AppError,
    node::{NodeDashboardView, NodePolicy},
    result::Result,
};

const SSE_IDLE_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeState {
    #[default]
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "stopped")]
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Node {
    alias: String,
    url: String,
    status: NodeState,
    duration: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    info: Option<api::response::ServerInfo>,
}

fn view(snapshot: NodeDashboardView) -> Node {
    Node {
        alias: snapshot.handle.alias,
        url: snapshot.handle.url,
        status: if snapshot.handle.online {
            NodeState::Running
        } else {
            NodeState::Stopped
        },
        duration: snapshot
            .duration
            .map(|value| format!("{}ms", value.as_millis()))
            .unwrap_or_else(|| "-".to_string()),
        info: snapshot.info,
    }
}

pub async fn index(State(state): State<AppState>) -> Result<Json<Vec<Node>>> {
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let nodes = state
        .nodes
        .dashboard_nodes()
        .into_iter()
        .map(view)
        .collect();
    Ok(Json(nodes))
}

/// Browser- and orchestrator-facing SSE counterpart of `GET /api/nodes/`:
/// pushes the sorted node list on connect and re-sends it whenever node
/// presence, online status, build info, or policy overrides change (with a
/// 3 s idle poll cadence for poll-mode nodes), suppressing identical payloads.
pub async fn sse(
    State(state): State<AppState>,
) -> Result<Sse<impl tokio_stream::Stream<Item = std::result::Result<Event, Infallible>>>> {
    let (send, recv) = tokio::sync::mpsc::channel(16);
    let mut change_recv = state.nodes.change_subscribe();
    let cancel = state.cancel.clone();
    tokio::spawn(async move {
        let mut last_payload: Option<String> = None;

        async fn send_snapshot(
            state: &AppState,
            last_payload: &mut Option<String>,
            send: &tokio::sync::mpsc::Sender<Vec<Node>>,
        ) -> bool {
            state.nodes.ensure_poll_fresh(&state.node_client).await;
            let nodes: Vec<Node> = state
                .nodes
                .dashboard_nodes()
                .into_iter()
                .map(view)
                .collect();
            let Ok(payload) = serde_json::to_string(&nodes) else {
                return true;
            };
            if last_payload.as_deref() == Some(payload.as_str()) {
                return true;
            }
            trace!("sse send nodes snapshot with {} nodes", nodes.len());
            *last_payload = Some(payload);
            send.send(nodes).await.is_ok()
        }

        if !send_snapshot(&state, &mut last_payload, &send).await {
            return;
        }

        loop {
            tokio::select! {
                result = change_recv.changed() => {
                    if result.is_err() {
                        break;
                    }
                }
                _ = tokio::time::sleep(SSE_IDLE_INTERVAL) => {}
                _ = cancel.cancelled() => break,
            }
            if !send_snapshot(&state, &mut last_payload, &send).await {
                break;
            }
        }
    });
    let stream =
        ReceiverStream::new(recv).map(|nodes| Ok(Event::default().json_data(nodes).unwrap()));
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

pub async fn get_policy(
    State(state): State<AppState>,
    Path(alias): Path<String>,
) -> Result<Json<NodePolicy>> {
    crate::sync_node_policies(&state.cluster, &state.nodes).await;
    let policy = state
        .nodes
        .effective_policy(&alias)
        .ok_or(AppError::UnknownNode)?;
    Ok(Json(policy))
}

pub async fn put_policy(
    State(state): State<AppState>,
    Path(alias): Path<String>,
    Json(policy): Json<NodePolicy>,
) -> Result<Json<NodePolicy>> {
    state.nodes.node(&alias).ok_or(AppError::UnknownNode)?;
    state
        .cluster
        .set_node_policy(&alias, policy.pub_max, policy.sub_max)
        .await?;
    let effective = state
        .nodes
        .set_policy_override(&alias, Some(policy))
        .map_err(|_| AppError::UnknownNode)?;
    Ok(Json(effective))
}

pub async fn delete_policy(
    State(state): State<AppState>,
    Path(alias): Path<String>,
) -> Result<Json<NodePolicy>> {
    state.nodes.node(&alias).ok_or(AppError::UnknownNode)?;
    state.cluster.clear_node_policy(&alias).await?;
    let effective = state
        .nodes
        .set_policy_override(&alias, None)
        .map_err(|_| AppError::UnknownNode)?;
    Ok(Json(effective))
}
