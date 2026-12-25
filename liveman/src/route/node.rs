use axum::{
    Json,
    extract::{Path, State},
};
use serde::{Deserialize, Serialize};

use crate::{AppState, error::AppError, node::NodeDashboardView, result::Result};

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
    accepting: bool,
    duration: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    info: Option<api::response::ServerInfo>,
}

#[derive(Debug, Deserialize)]
pub struct StateUpdate {
    accepting: bool,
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
        accepting: snapshot.handle.accepting,
        duration: snapshot
            .duration
            .map(|value| format!("{}ms", value.as_millis()))
            .unwrap_or_else(|| "-".to_string()),
        info: snapshot.info,
    }
}

pub async fn index(State(state): State<AppState>) -> Result<Json<Vec<Node>>> {
    crate::sync_node_policies(&state.cluster, &state.nodes).await;
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let nodes = state
        .nodes
        .dashboard_nodes()
        .into_iter()
        .map(view)
        .collect();
    Ok(Json(nodes))
}

pub async fn cluster_state(
    State(state): State<AppState>,
) -> Result<Json<crate::service::cluster_state::ClusterStateSnapshot>> {
    Ok(Json(state.cluster.snapshot().await?))
}

pub async fn update_state(
    State(state): State<AppState>,
    Path(alias): Path<String>,
    Json(update): Json<StateUpdate>,
) -> Result<Json<Node>> {
    state.nodes.node(&alias).ok_or(AppError::UnknownNode)?;
    state
        .cluster
        .set_node_accepting(&alias, update.accepting)
        .await?;
    let snapshot = state
        .nodes
        .set_accepting(&alias, update.accepting)
        .map_err(|_| AppError::UnknownNode)?;
    Ok(Json(view(snapshot)))
}
