use auth::AuthPrincipal;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::post;
use axum::{Extension, Router};
use http::{HeaderMap, StatusCode, header};
use tracing::debug;
use webrtc::peer_connection::RTCSessionDescription;

use iceserver::link_header;

use crate::AppState;
use crate::route::sdp::maybe_filter_codecs;

pub fn route() -> Router<AppState> {
    Router::new().route(&api::path::whip("{stream}"), post(whip))
}

async fn whip(
    State(state): State<AppState>,
    Path(stream): Path<String>,
    principal: Option<Extension<AuthPrincipal>>,
    header: HeaderMap,
    body: String,
) -> crate::result::Result<Response<String>> {
    let content_type = header
        .get(header::CONTENT_TYPE)
        .ok_or(anyhow::anyhow!("Content-Type is required"))?;
    if content_type.to_str()? != "application/sdp" {
        return Err(anyhow::anyhow!("Content-Type must be application/sdp").into());
    }
    let filtered_sdp = maybe_filter_codecs(
        &body,
        &state.config.sdp.video_codecs,
        &state.config.sdp.audio_codecs,
    )?;
    let offer = RTCSessionDescription::offer(filtered_sdp)?;
    debug!("offer: {}", offer.sdp);
    let (answer, session) = state
        .stream_manager
        .publish_with_owner(
            stream.clone(),
            offer,
            principal.map(|principal| principal.0),
        )
        .await?;
    debug!("answer: {}", answer.sdp);
    let mut builder = Response::builder()
        .status(StatusCode::CREATED)
        .header(header::CONTENT_TYPE, "application/sdp")
        .header("Accept-Patch", "application/trickle-ice-sdpfrag")
        .header(header::LOCATION, api::path::session(&stream, &session));
    for link in link_header(state.config.ice_servers.clone()) {
        builder = builder.header(header::LINK, link);
    }
    Ok(builder.body(answer.sdp)?)
}
