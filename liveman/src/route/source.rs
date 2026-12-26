use axum::{
    Router,
    extract::{Path, Request, State},
    response::Response,
    routing::{get, post},
};
use http::Uri;

use crate::{AppState, error::AppError, result::Result};

/// Alias-pinned proxy for liveion's runtime source management API
/// (`/api/sources/...`): every route rewrites to the same path on the named
/// node and forwards with the node's bearer token injected.
pub fn route() -> Router<AppState> {
    Router::new()
        .route("/api/sources/{alias}", get(list_sources))
        .route(
            "/api/sources/{alias}/{stream}",
            post(create_source)
                .get(get_source_info)
                .delete(delete_source),
        )
        .route("/api/sources/{alias}/{stream}/state", get(get_source_state))
        .route(
            "/api/sources/{alias}/{stream}/bitrate",
            get(get_source_bitrate),
        )
        .route(
            "/api/sources/{alias}/{stream}/tier",
            get(get_source_tier).post(apply_source_tier),
        )
}

async fn proxy_sources(
    state: AppState,
    alias: &str,
    path: String,
    mut req: Request,
) -> Result<Response> {
    let path = match req.uri().query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    *req.uri_mut() =
        Uri::try_from(path).map_err(|_| AppError::BadRequest("invalid path".to_string()))?;
    let node = state.nodes.node(alias).ok_or(AppError::NoAvailableNode)?;
    state.node_client.proxy_http(&node, req).await
}

async fn list_sources(
    State(state): State<AppState>,
    Path(alias): Path<String>,
    req: Request,
) -> Result<Response> {
    proxy_sources(state, &alias, "/api/sources".to_string(), req).await
}

async fn create_source(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    let encoded = api::path::encode_segment(&stream).to_string();
    let res = proxy_sources(
        state.clone(),
        &alias,
        format!("/api/sources/{encoded}"),
        req,
    )
    .await?;
    if res.status().is_success() {
        state
            .nodes
            .register_eager_stream(&alias, &stream, crate::node::EagerStreamKind::Source);
    }
    Ok(res)
}

async fn get_source_info(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    let encoded = api::path::encode_segment(&stream).to_string();
    proxy_sources(state, &alias, format!("/api/sources/{encoded}"), req).await
}

async fn delete_source(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    let encoded = api::path::encode_segment(&stream).to_string();
    let res = proxy_sources(
        state.clone(),
        &alias,
        format!("/api/sources/{encoded}"),
        req,
    )
    .await?;
    if res.status().is_success() {
        state.nodes.remove_eager_stream(&alias, &stream);
    }
    Ok(res)
}

async fn get_source_state(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    let encoded = api::path::encode_segment(&stream).to_string();
    proxy_sources(state, &alias, format!("/api/sources/{encoded}/state"), req).await
}

async fn get_source_bitrate(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    let encoded = api::path::encode_segment(&stream).to_string();
    proxy_sources(
        state,
        &alias,
        format!("/api/sources/{encoded}/bitrate"),
        req,
    )
    .await
}

async fn get_source_tier(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    let encoded = api::path::encode_segment(&stream).to_string();
    proxy_sources(state, &alias, format!("/api/sources/{encoded}/tier"), req).await
}

async fn apply_source_tier(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    let encoded = api::path::encode_segment(&stream).to_string();
    proxy_sources(state, &alias, format!("/api/sources/{encoded}/tier"), req).await
}
