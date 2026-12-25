use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use axum_extra::extract::Query;
#[cfg(feature = "recorder")]
use http::header;

use crate::{AppState, result::Result};

pub fn route() -> Router<AppState> {
    Router::new()
        .route("/api/playback", get(list_index_streams))
        .route("/api/playback/{stream}", get(list_index_by_stream))
        .route(
            "/api/record/{stream}",
            post(start_record)
                .get(get_record_status)
                .delete(stop_record),
        )
        .route("/api/record/object/{*path}", get(get_segment))
}

async fn get_segment(State(state): State<AppState>, Path(path): Path<String>) -> Result<Response> {
    #[cfg(feature = "recorder")]
    {
        if let Some(ref operator) = state.file_storage {
            // Always proxy MPD manifest itself to keep relative segment URLs under our domain
            let is_mpd = path.ends_with(".mpd");

            // If enabled, try presigned redirect for non-MPD files (segments, init, etc.)
            if !is_mpd && state.config.playback.signed_redirect {
                use std::time::Duration as StdDuration;

                let ttl = StdDuration::from_secs(state.config.playback.signed_ttl_seconds.max(1));
                match operator.presign_read(&path, ttl).await {
                    Ok(req) => {
                        let uri = req.uri().to_string();
                        return Ok((StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, uri)])
                            .into_response());
                    }
                    Err(e) => {
                        tracing::error!("Presign read failed for '{}': {}", path, e);
                    }
                }
            }

            // Fallback: proxy bytes directly from storage
            match operator.read(&path).await {
                Ok(bytes) => {
                    tracing::info!("Successfully served segment: {}", path);

                    // Determine content type based on file extension and filename prefix
                    let content_type = record_object_content_type(&path);

                    Ok((
                        StatusCode::OK,
                        [("content-type", content_type)],
                        bytes.to_vec(),
                    )
                        .into_response())
                }
                Err(e) => {
                    tracing::error!("Failed to read segment file '{}': {}", path, e);
                    Ok((StatusCode::NOT_FOUND, "Segment not found").into_response())
                }
            }
        } else {
            tracing::error!("File storage not configured for segment access");
            Ok((
                StatusCode::SERVICE_UNAVAILABLE,
                "File storage not available",
            )
                .into_response())
        }
    }

    #[cfg(not(feature = "recorder"))]
    {
        // Avoid unused variable warnings
        let _ = state;
        let _ = path;
        Ok((StatusCode::NOT_IMPLEMENTED, "Recorder feature not enabled").into_response())
    }
}

#[derive(serde::Serialize)]
struct RecordingIndexEntry {
    record: String,
    mpd_path: String,
}

async fn list_index_streams(State(state): State<AppState>) -> Result<Json<Vec<String>>> {
    use crate::entity::recordings::{self, Entity as Recordings};
    use sea_orm::{EntityTrait, QuerySelect};
    let db = state.database.get_connection();
    let streams: Vec<String> = Recordings::find()
        .select_only()
        .column(recordings::Column::Stream)
        .distinct()
        .into_tuple()
        .all(db)
        .await?;
    Ok(Json(streams))
}

async fn list_index_by_stream(
    State(state): State<AppState>,
    Path(stream): Path<String>,
) -> Result<Json<Vec<RecordingIndexEntry>>> {
    use crate::entity::recordings::{self, Entity as Recordings};
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    let db = state.database.get_connection();
    let rows = Recordings::find()
        .filter(recordings::Column::Stream.eq(stream))
        .all(db)
        .await?;
    let entries = rows
        .into_iter()
        .map(|m| RecordingIndexEntry {
            record: m.record,
            mpd_path: m.mpd_path,
        })
        .collect();
    Ok(Json(entries))
}

// ---- Manual start & status proxy ----

#[derive(serde::Deserialize, Default)]
struct StartRecordQuery {
    node: Option<String>,
}

#[derive(serde::Serialize)]
struct StartRecordResponse {
    started: bool,
    mpd_path: String,
    audio: bool,
    video: bool,
}

async fn start_record(
    State(state): State<AppState>,
    Path(stream): Path<String>,
    Query(q): Query<StartRecordQuery>,
    body: Option<Json<api::recorder::StartRecordRequest>>,
) -> Result<Json<StartRecordResponse>> {
    let mut req_body = body.map(|Json(req)| req).unwrap_or_default();
    if !req_body.audio && !req_body.video {
        return Err(crate::error::AppError::BadRequest(
            "at least one of audio or video must be enabled".to_owned(),
        ));
    }

    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let hosts = state.nodes.online_stream_host_map();
    let target_server = if let Some(alias) = q.node.as_deref() {
        state.nodes.node(alias)
    } else if let Some(nodes) = hosts.get(&stream) {
        nodes.first().and_then(|alias| state.nodes.node(alias))
    } else {
        state.nodes.nodes().into_iter().next()
    };

    let server = target_server.ok_or(crate::error::AppError::NoAvailableNode)?;

    let requested_ts = crate::utils::timestamp_dir();
    if req_body.base_dir.is_none() {
        let base_prefix = state.config.auto_record.base_prefix.clone();
        if !base_prefix.is_empty() {
            req_body.base_dir = Some(format!("{base_prefix}/{requested_ts}"));
        }
    }

    let response = match state
        .node_client
        .start_record(&server, &stream, &req_body)
        .await?
    {
        Ok(v) => v,
        Err((status, message)) => {
            return Err(crate::error::AppError::UpstreamError(status, message));
        }
    };

    let fallback_mpd_path = if let Some(prefix) = &req_body.base_dir {
        format!("{prefix}/manifest.mpd")
    } else {
        format!("{stream}/{requested_ts}/manifest.mpd")
    };

    let mut record_ts = String::new();
    let mut mpd_path = fallback_mpd_path;
    let mut audio = req_body.audio;
    let mut video = req_body.video;

    if let Some(v) = response {
        if !v.mpd_path.is_empty() {
            mpd_path = v.mpd_path;
        }
        if !v.record_id.is_empty() {
            record_ts = v.record_id;
        }
        if v.audio || v.video {
            audio = v.audio;
            video = v.video;
        }
    }

    if record_ts.is_empty() {
        return Err(crate::error::AppError::InternalServerError(
            anyhow::anyhow!("record_id is required from liveion"),
        ));
    }

    // Parse date from record metadata and upsert index
    if let Err(err) = crate::service::recordings_index::RecordingsIndexService::upsert(
        state.database.get_connection(),
        &stream,
        &record_ts,
        &mpd_path,
    )
    .await
    {
        tracing::error!("{}", err);
    };

    Ok(Json(StartRecordResponse {
        started: true,
        mpd_path,
        audio,
        video,
    }))
}

async fn get_record_status(
    State(state): State<AppState>,
    Path(stream): Path<String>,
) -> Result<Json<api::recorder::RecordStatusResponse>> {
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    for node in state.nodes.stream_hosts(&stream) {
        if let Ok(Some(node_status)) = state.node_client.get_record_status(&node, &stream).await
            && node_status.recording
        {
            return Ok(Json(node_status));
        }
    }
    Ok(Json(api::recorder::RecordStatusResponse {
        recording: false,
        audio: None,
        video: None,
    }))
}

async fn stop_record(
    State(state): State<AppState>,
    Path(stream): Path<String>,
) -> Result<Json<serde_json::Value>> {
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let mut any_stopped = false;
    for node in state.nodes.stream_hosts(&stream) {
        let is_recording = state
            .node_client
            .get_record_status(&node, &stream)
            .await
            .ok()
            .flatten()
            .is_some_and(|s| s.recording);
        if is_recording
            && state
                .node_client
                .stop_record(&node, &stream)
                .await
                .unwrap_or(false)
        {
            any_stopped = true;
        }
    }
    Ok(Json(serde_json::json!({ "stopped": any_stopped })))
}

#[cfg(feature = "recorder")]
fn record_object_content_type(path: &str) -> &'static str {
    if path.ends_with(".mpd") {
        "application/dash+xml"
    } else if path.ends_with(".m4s") || path.ends_with(".mp4") {
        let filename = path.rsplit('/').next().unwrap_or(path);
        if filename.starts_with("a_init")
            || filename.starts_with("a_seg_")
            || filename.contains("audio_")
        {
            "audio/mp4"
        } else {
            "video/mp4"
        }
    } else {
        "application/octet-stream"
    }
}

#[cfg(all(test, feature = "recorder"))]
mod tests {
    use super::record_object_content_type;

    #[test]
    fn record_object_content_type_matches_segment_names() {
        assert_eq!(
            record_object_content_type("s1/1/manifest.mpd"),
            "application/dash+xml"
        );
        assert_eq!(record_object_content_type("s1/1/a_init.m4s"), "audio/mp4");
        assert_eq!(
            record_object_content_type("s1/1/a_seg_0001.m4s"),
            "audio/mp4"
        );
        assert_eq!(
            record_object_content_type("s1/1/audio_seg_0001.m4s"),
            "audio/mp4"
        );
        assert_eq!(record_object_content_type("s1/1/v_init.m4s"), "video/mp4");
        assert_eq!(
            record_object_content_type("s1/1/v_seg_0001.m4s"),
            "video/mp4"
        );
        assert_eq!(
            record_object_content_type("audio_stream/1/v_seg_0001.m4s"),
            "video/mp4"
        );
        assert_eq!(
            record_object_content_type("s1/1/notes.txt"),
            "application/octet-stream"
        );
    }
}
