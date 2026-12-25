use std::collections::HashMap;

use auth::{
    AuthPrincipal,
    claims::{Access, Claims},
};
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use http::{HeaderMap, StatusCode, Uri, header};

use crate::error::AppError;
use crate::route::AppState;
use crate::{constant, forward};

pub fn route() -> Router<AppState> {
    Router::new()
        .route(
            &api::path::session("{stream}", "{session}"),
            post(change_resource)
                .patch(add_ice_candidate)
                .delete(remove_stream_session),
        )
        .route(
            &api::path::session_layer("{stream}", "{session}"),
            get(get_layer).post(select_layer).delete(un_select_layer),
        )
}

async fn authorize_session(
    state: &AppState,
    stream: &str,
    session: &str,
    claims: &Claims,
    principal: Option<&AuthPrincipal>,
) -> crate::result::Result<()> {
    if Access::from(claims.mode).x {
        return Ok(());
    }
    if state
        .stream_manager
        .is_session_owner(stream, session, principal)
        .await
        == Some(false)
    {
        return Err(AppError::Forbidden);
    }
    Ok(())
}

async fn change_resource(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    Extension(claims): Extension<Claims>,
    principal: Option<Extension<AuthPrincipal>>,
    Json(req): Json<api::request::ChangeResource>,
) -> crate::result::Result<Json<HashMap<String, String>>> {
    authorize_session(
        &state,
        &stream,
        &session,
        &claims,
        principal.as_ref().map(|principal| &principal.0),
    )
    .await?;
    state
        .stream_manager
        .change_resource(stream, session, (req.kind, req.enabled))
        .await?;
    Ok(Json(HashMap::new()))
}

async fn add_ice_candidate(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    Extension(claims): Extension<Claims>,
    principal: Option<Extension<AuthPrincipal>>,
    header: HeaderMap,
    body: String,
) -> crate::result::Result<Response<String>> {
    authorize_session(
        &state,
        &stream,
        &session,
        &claims,
        principal.as_ref().map(|principal| &principal.0),
    )
    .await?;
    let content_type = header
        .get(header::CONTENT_TYPE)
        .ok_or(AppError::from(anyhow::anyhow!("Content-Type is required")))?;
    if content_type.to_str()? != "application/trickle-ice-sdpfrag" {
        return Err(anyhow::anyhow!("Content-Type must be application/trickle-ice-sdpfrag").into());
    }
    state
        .stream_manager
        .add_ice_candidate(stream, session, body)
        .await?;
    Ok(Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body("".to_string())?)
}

async fn remove_stream_session(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    Extension(claims): Extension<Claims>,
    principal: Option<Extension<AuthPrincipal>>,
    _uri: Uri,
) -> crate::result::Result<Response<String>> {
    authorize_session(
        &state,
        &stream,
        &session,
        &claims,
        principal.as_ref().map(|principal| &principal.0),
    )
    .await?;
    state
        .stream_manager
        .remove_stream_session(stream, session)
        .await?;
    Ok(Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body("".to_string())?)
}

async fn get_layer(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    Extension(claims): Extension<Claims>,
    principal: Option<Extension<AuthPrincipal>>,
) -> crate::result::Result<Json<Vec<api::response::Layer>>> {
    authorize_session(
        &state,
        &stream,
        &session,
        &claims,
        principal.as_ref().map(|principal| &principal.0),
    )
    .await?;
    Ok(Json(
        state
            .stream_manager
            .layers(stream)
            .await?
            .into_iter()
            .map(|layer| layer.into())
            .collect(),
    ))
}

async fn select_layer(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    Extension(claims): Extension<Claims>,
    principal: Option<Extension<AuthPrincipal>>,
    Json(req): Json<api::request::SelectLayer>,
) -> crate::result::Result<String> {
    authorize_session(
        &state,
        &stream,
        &session,
        &claims,
        principal.as_ref().map(|principal| &principal.0),
    )
    .await?;
    state
        .stream_manager
        .select_layer(
            stream,
            session,
            req.encoding_id
                .map(|encoding_id| forward::message::Layer { encoding_id }),
        )
        .await?;
    Ok("".to_string())
}

async fn un_select_layer(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    Extension(claims): Extension<Claims>,
    principal: Option<Extension<AuthPrincipal>>,
) -> crate::result::Result<String> {
    authorize_session(
        &state,
        &stream,
        &session,
        &claims,
        principal.as_ref().map(|principal| &principal.0),
    )
    .await?;
    state
        .stream_manager
        .select_layer(
            stream,
            session,
            Some(forward::message::Layer {
                encoding_id: constant::RID_DISABLE.to_string(),
            }),
        )
        .await?;
    Ok("".to_string())
}
