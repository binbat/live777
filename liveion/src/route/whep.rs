use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::post;
use http::{HeaderMap, StatusCode, header};
use tracing::{debug, error};
use webrtc::peer_connection::RTCSessionDescription;

use iceserver::link_header;

use crate::AppState;
use crate::route::sdp::maybe_filter_codecs;

pub fn route() -> Router<AppState> {
    Router::new().route(&api::path::whep("{stream}"), post(whep))
}
async fn whep(
    State(state): State<AppState>,
    Path(stream): Path<String>,
    header: HeaderMap,
    body: String,
) -> crate::result::Result<Response<String>> {
    // With metering enabled a malformed X-Live777-Usage header is a
    // fail-closed 400; disabled, the header is ignored — the opt-in feature
    // must not cost or alter the disabled signaling path.
    #[cfg(feature = "usage")]
    let usage_context = if state.stream_manager.usage.is_some() {
        crate::usage::context(&header).map_err(|e| {
            crate::error::AppError::bad_request(format!("invalid X-Live777-Usage header: {e}"))
        })?
    } else {
        live777_usage::Context::default()
    };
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
    let (answer, session) = match state.stream_manager.subscribe(stream.clone(), offer).await {
        Ok(r) => r,
        Err(e) => {
            error!(stream = %stream, error = ?e, "WHEP subscribe failed");
            return Err(e);
        }
    };
    #[cfg(feature = "usage")]
    if let Some(usage) = &state.stream_manager.usage
        && usage.bind(&session, usage_context).await.is_err()
    {
        tracing::error!(
            "usage context checkpoint failed; signaling continues and collection will retry"
        );
    }
    debug!("answer: {}", answer.sdp);
    let mut builder = Response::builder()
        .status(StatusCode::CREATED)
        .header(header::CONTENT_TYPE, "application/sdp")
        .header("Accept-Patch", "application/trickle-ice-sdpfrag")
        .header(header::LOCATION, api::path::session(&stream, &session));
    for link in link_header(state.config.ice_servers.clone()) {
        builder = builder.header(header::LINK, link);
    }
    if state.stream_manager.layers(stream.clone()).await.is_ok() {
        builder = builder.header(
            "Link",
            format!(
                "<{}>; rel=\"urn:ietf:params:whep:ext:core:layer\"",
                api::path::session_layer(&stream, &session)
            ),
        )
    }
    Ok(builder.body(answer.sdp)?)
}
