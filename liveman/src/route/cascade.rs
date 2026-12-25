use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;

use crate::{AppState, result::Result};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutCascadeIntent {
    source_node: String,
    #[serde(default)]
    persistent: Option<bool>,
}

pub async fn put_intent(
    State(state): State<AppState>,
    Path((stream, destination)): Path<(String, String)>,
    Json(request): Json<PutCascadeIntent>,
) -> Result<StatusCode> {
    state
        .cascade
        .put_explicit_intent(stream, request.source_node, destination, request.persistent)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_intent(
    State(state): State<AppState>,
    Path((stream, destination)): Path<(String, String)>,
) -> Result<StatusCode> {
    state
        .cascade
        .delete_explicit_intent(&stream, &destination)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}
