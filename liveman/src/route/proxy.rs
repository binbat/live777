use axum::{
    Router,
    extract::{Path, Request, State},
    response::Response,
    routing::{delete, get, post, put},
};
use axum_extra::extract::Query;
use serde::{Deserialize, Serialize};

use crate::route::{cascade, node, recorder, source, storage, stream};
use crate::{AppState, result::Result};

#[derive(Serialize, Deserialize, Clone)]
pub struct QueryExtract {
    #[serde(default)]
    pub nodes: Vec<String>,
}

pub fn route() -> Router<AppState> {
    Router::new()
        .route(api::path::route::WHIP, post(whip))
        .route(api::path::route::WHEP, post(whep))
        .route(
            api::path::route::SESSION,
            post(session).patch(session).delete(session),
        )
        .route(
            api::path::route::SESSION_LAYER,
            get(session_layer).post(session_layer).delete(session_layer),
        )
        .route(api::path::route::WHIP_WITH_NODE, post(api_whip))
        .route(api::path::route::WHEP_WITH_NODE, post(api_whep))
        .route("/api/nodes/", get(node::index))
        .route(api::path::nodes_sse(), get(node::sse))
        .route(
            "/api/nodes/{alias}/policy",
            get(node::get_policy)
                .put(node::put_policy)
                .delete(node::delete_policy),
        )
        .route(
            api::path::route::CASCADE_INTENT,
            put(cascade::put_intent).delete(cascade::delete_intent),
        )
        .route(api::path::route::STREAMS, get(stream::index))
        .route(api::path::route::STREAM, get(stream::show))
        .route(api::path::route::STREAM, post(stream::create))
        .route(api::path::route::STREAM, delete(stream::destroy))
        .route(
            api::path::route::STREAM_CABLE_MESSAGES,
            post(stream::cable_inject).get(stream::cable_messages),
        )
        .route(api::path::streams_sse(), get(stream::sse))
        .merge(recorder::route())
        .merge(source::route())
        .merge(storage::route())
}

async fn api_whip(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    state.router.proxy_pinned_whip(&alias, &stream, req).await
}

async fn api_whep(
    State(state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    state.router.proxy_pinned_whep(&alias, &stream, req).await
}

async fn whip(
    State(state): State<AppState>,
    Path(stream): Path<String>,
    Query(query): Query<QueryExtract>,
    req: Request,
) -> Result<Response> {
    state.router.proxy_whip(&stream, &query.nodes, req).await
}

async fn whep(
    State(state): State<AppState>,
    Path(stream): Path<String>,
    Query(query): Query<QueryExtract>,
    req: Request,
) -> Result<Response> {
    state.router.proxy_whep(&stream, &query.nodes, req).await
}

async fn session(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    state
        .router
        .proxy_session(&stream, &session, req, true)
        .await
}

async fn session_layer(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    state
        .router
        .proxy_session(&stream, &session, req, false)
        .await
}
