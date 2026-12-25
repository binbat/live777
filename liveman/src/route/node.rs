use axum::{
    Json,
    extract::{Path, State},
};
use serde::{Deserialize, Serialize};

use crate::{AppState, error::AppError, result::Result, store};

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeState {
    #[default]
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "stopped")]
    Stopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    alias: String,
    url: String,
    status: NodeState,
    accepting: bool,
    draining: bool,
    peer_connection_count: u32,
    peer_connection_limit: Option<u32>,
    active_stream_count: u32,
    ingress_bps: u64,
    egress_bps: u64,
    last_seen_at: Option<i64>,
    duration: String,
    /// The node's own `GET /api/info` (version/git hash/build
    /// time/features), cached by `tick::node_info_check`; absent until the
    /// first successful fetch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    info: Option<api::response::ServerInfo>,
}

#[derive(Debug, Deserialize)]
pub struct StateUpdate {
    accepting: bool,
}

fn view(alias: String, node: store::Node) -> Node {
    Node {
        alias,
        url: node.url.clone(),
        status: if node.online {
            NodeState::Running
        } else {
            NodeState::Stopped
        },
        accepting: node.accepting,
        draining: !node.accepting,
        peer_connection_count: node.peer_connection_count(),
        peer_connection_limit: node.max_peer_connections,
        active_stream_count: node.active_stream_count(),
        ingress_bps: node.ingress_bps(),
        egress_bps: node.egress_bps(),
        last_seen_at: node.last_seen_at,
        duration: node
            .duration
            .map(|value| format!("{}ms", value.as_millis()))
            .unwrap_or_else(|| "-".to_string()),
        info: node.info,
    }
}

pub async fn index(State(mut state): State<AppState>) -> Result<Json<Vec<Node>>> {
    crate::sync_node_policies(&state.cluster, &state.storage).await;
    state.storage.nodes().await;
    let mut nodes: Vec<Node> = state
        .storage
        .get_map_nodes()
        .into_iter()
        .map(|(alias, node)| view(alias, node))
        .collect();
    nodes.sort_by(|a, b| a.alias.cmp(&b.alias));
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
    state
        .storage
        .server_by_alias(&alias)
        .map_err(|_| AppError::UnknownNode)?;
    state
        .cluster
        .set_node_accepting(&alias, update.accepting)
        .await?;
    let node = state
        .storage
        .node_set_accepting(&alias, update.accepting)
        .map_err(|_| AppError::UnknownNode)?;
    Ok(Json(view(alias, node)))
}
