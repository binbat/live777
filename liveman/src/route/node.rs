use axum::{
    Json,
    extract::{Path, State},
};
use serde::{Deserialize, Serialize};

use crate::{
    AppState,
    error::AppError,
    node::{NodeDashboardView, NodePolicy},
    result::Result,
};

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

pub async fn cluster_state(
    State(state): State<AppState>,
) -> Result<Json<crate::service::cluster_state::ClusterStateSnapshot>> {
    Ok(Json(state.cluster.snapshot().await?))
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
