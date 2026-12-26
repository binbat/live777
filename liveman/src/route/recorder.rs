use std::collections::HashSet;

#[cfg(feature = "recorder")]
use axum::body::Body;
use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use axum_extra::extract::Query;
#[cfg(feature = "recorder")]
use http::{HeaderMap, header};
use tracing::warn;

use crate::service::recordings_index::RecordingsIndexService;
use crate::{AppState, error::AppError, result::Result};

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
        .route(
            api::path::recordings(),
            get(pull_recordings)
                .patch(ack_recordings)
                .delete(delete_recordings),
        )
        .route("/api/record/object/{*path}", get(get_segment))
}

#[cfg(feature = "recorder")]
async fn get_segment(
    State(state): State<AppState>,
    Path(path): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    if path.contains('\\') || path.contains('\0') || path.split('/').any(|seg| seg == "..") {
        return Err(AppError::BadRequest("invalid object path".to_string()));
    }

    let Some(ref operator) = state.file_storage else {
        tracing::error!("File storage not configured for segment access");
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            "File storage not available",
        )
            .into_response());
    };

    // Always proxy MPD manifest itself to keep relative segment URLs under our domain
    let is_mpd = path.ends_with(".mpd");

    // If enabled, try presigned redirect for non-MPD files (segments, init, etc.)
    if !is_mpd && state.config.playback.signed_redirect {
        use std::time::Duration as StdDuration;

        let ttl = StdDuration::from_secs(state.config.playback.signed_ttl_seconds.max(1));
        match operator.presign_read(&path, ttl).await {
            Ok(req) => {
                let uri = req.uri().to_string();
                return Ok(
                    (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, uri)]).into_response()
                );
            }
            Err(e) => {
                tracing::error!("Presign read failed for '{}': {}", path, e);
            }
        }
    }

    let meta = match operator.stat(&path).await {
        Ok(meta) => meta,
        Err(e) if e.kind() == opendal::ErrorKind::NotFound => {
            return Ok((StatusCode::NOT_FOUND, "Segment not found").into_response());
        }
        Err(e) => {
            tracing::error!("Failed to stat segment file '{}': {}", path, e);
            return Err(AppError::InternalServerError(e.into()));
        }
    };
    let size = meta.content_length();
    let reader = match operator.reader(&path).await {
        Ok(reader) => reader,
        Err(e) if e.kind() == opendal::ErrorKind::NotFound => {
            return Ok((StatusCode::NOT_FOUND, "Segment not found").into_response());
        }
        Err(e) => {
            tracing::error!("Failed to open segment file '{}': {}", path, e);
            return Err(AppError::InternalServerError(e.into()));
        }
    };

    // RFC 7233 single-range support; a malformed or multi-range header is
    // ignored and the whole object is served.
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_bytes_range(value, size));

    let (status, content_range, body_range) = match range {
        Some(BytesRange::Unsatisfiable) => {
            return Ok((
                StatusCode::RANGE_NOT_SATISFIABLE,
                [(header::CONTENT_RANGE, format!("bytes */{size}"))],
            )
                .into_response());
        }
        Some(BytesRange::Satisfiable(range)) => (
            StatusCode::PARTIAL_CONTENT,
            Some(format!("bytes {}-{}/{}", range.start, range.end - 1, size)),
            range,
        ),
        None => (StatusCode::OK, None, 0..size),
    };

    let body_len = body_range.end - body_range.start;
    let stream = reader
        .into_bytes_stream(body_range)
        .await
        .map_err(|e| AppError::InternalServerError(e.into()))?;
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, record_object_content_type(&path))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, body_len);
    if let Some(content_range) = content_range {
        builder = builder.header(header::CONTENT_RANGE, content_range);
    }
    builder
        .body(Body::from_stream(stream))
        .map_err(|e| AppError::InternalServerError(e.into()))
}

#[cfg(not(feature = "recorder"))]
async fn get_segment(
    State(_state): State<AppState>,
    Path(_path): Path<String>,
) -> Result<Response> {
    Ok((StatusCode::NOT_IMPLEMENTED, "Recorder feature not enabled").into_response())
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

async fn pull_recordings(
    State(state): State<AppState>,
    Query(req): Query<api::recorder::PullRecordingsRequest>,
) -> Result<Json<api::recorder::PullRecordingsResponse>> {
    Ok(Json(
        RecordingsIndexService::pull(state.database.get_connection(), &req).await?,
    ))
}

struct NodeRecordingStates {
    active: HashSet<(String, String)>,
    unacked: HashSet<(String, String)>,
}

async fn collect_node_recording_states(
    state: &AppState,
    online_nodes: &[crate::node::NodeHandle],
    streams: &[String],
) -> Result<NodeRecordingStates> {
    let mut active = HashSet::new();
    let mut unacked = HashSet::new();
    for node in online_nodes {
        for stream in streams {
            let pull_req = api::recorder::PullRecordingsRequest {
                stream: Some(stream.clone()),
                since_ts: None,
                limit: u32::MAX,
            };
            let resp = state
                .node_client
                .pull_recordings(node, &pull_req)
                .await
                .map_err(|error| {
                    warn!(node = %node.alias, %stream, ?error, "recordings safety pull failed");
                    AppError::RequestProxyError
                })?;
            for session in resp.sessions {
                if let Some(id) = session.id {
                    let key = (session.stream, id);
                    if matches!(session.status, api::recorder::RecordingStatus::Active) {
                        active.insert(key.clone());
                    }
                    unacked.insert(key);
                }
            }
        }
    }
    Ok(NodeRecordingStates { active, unacked })
}

async fn ack_recordings(
    State(state): State<AppState>,
    Json(req): Json<api::recorder::AckRecordingsRequest>,
) -> Result<Json<api::recorder::AckRecordingsResponse>> {
    if req.records.is_empty() {
        return Ok(Json(api::recorder::AckRecordingsResponse { acked: 0 }));
    }

    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let online_nodes = state.nodes.online_nodes();
    let distinct_streams: Vec<String> = req
        .records
        .iter()
        .map(|k| k.stream.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let states = collect_node_recording_states(&state, &online_nodes, &distinct_streams).await?;
    let eligible: Vec<api::recorder::RecordingKey> = req
        .records
        .into_iter()
        .filter(|k| {
            !states
                .active
                .contains(&(k.stream.clone(), k.record.clone()))
        })
        .collect();
    if eligible.is_empty() {
        return Ok(Json(api::recorder::AckRecordingsResponse { acked: 0 }));
    }

    let ack_req = api::recorder::AckRecordingsRequest {
        records: eligible.clone(),
    };
    let mut node_acked = 0usize;
    for node in &online_nodes {
        let resp = state
            .node_client
            .ack_recordings_full(node, &ack_req)
            .await
            .map_err(|error| {
                warn!(node = %node.alias, ?error, "recordings ack forward failed");
                AppError::RequestProxyError
            })?;
        node_acked += resp.acked;
    }

    let db_matched =
        RecordingsIndexService::matching_keys(state.database.get_connection(), &eligible).await?;
    let unique_eligible: HashSet<(&str, &str)> = eligible
        .iter()
        .map(|k| (k.stream.as_str(), k.record.as_str()))
        .collect();
    let acked = node_acked.max(db_matched.len()).min(unique_eligible.len());
    Ok(Json(api::recorder::AckRecordingsResponse { acked }))
}

async fn delete_recordings(
    State(state): State<AppState>,
    Json(req): Json<api::recorder::DeleteRecordingsRequest>,
) -> Result<Json<api::recorder::DeleteRecordingsResponse>> {
    if req.records.is_empty() {
        return Ok(Json(api::recorder::DeleteRecordingsResponse {
            deleted: 0,
            removed_dirs: 0,
        }));
    }

    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let online_nodes = state.nodes.online_nodes();
    let distinct_streams: Vec<String> = req
        .records
        .iter()
        .map(|k| k.stream.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    // `liveion`'s `GET /api/recordings` lists only non-Acked entries (including
    // active recordings). Fail closed if an online node cannot be queried.
    let states = collect_node_recording_states(&state, &online_nodes, &distinct_streams).await?;

    let eligible: Vec<api::recorder::RecordingKey> = req
        .records
        .into_iter()
        .filter(|k| {
            !states
                .unacked
                .contains(&(k.stream.clone(), k.record.clone()))
        })
        .collect();
    if eligible.is_empty() {
        return Ok(Json(api::recorder::DeleteRecordingsResponse {
            deleted: 0,
            removed_dirs: 0,
        }));
    }

    let delete_req = api::recorder::DeleteRecordingsRequest {
        records: eligible.clone(),
        delete_files: req.delete_files,
    };
    let mut node_deleted = 0usize;
    let mut node_removed_dirs = 0usize;
    for node in &online_nodes {
        let resp = state
            .node_client
            .delete_recordings_full(node, &delete_req)
            .await
            .map_err(|error| {
                warn!(node = %node.alias, ?error, "recordings delete forward failed");
                AppError::RequestProxyError
            })?;
        node_deleted += resp.deleted;
        node_removed_dirs += resp.removed_dirs;
    }

    let removed_rows =
        RecordingsIndexService::delete_keys(state.database.get_connection(), &eligible).await?;
    let deleted = removed_rows.len().max(node_deleted);
    #[allow(unused_mut)]
    let mut removed_dirs = node_removed_dirs;

    #[cfg(feature = "recorder")]
    if req.delete_files
        && let Some(ref operator) = state.file_storage
    {
        let mut dirs = HashSet::new();
        for row in &removed_rows {
            if let Some(dir) = safe_record_dir_from_mpd(&row.mpd_path)
                && dirs.insert(dir.clone())
            {
                let exists = !operator
                    .list(&format!("{dir}/"))
                    .await
                    .unwrap_or_default()
                    .is_empty();
                if exists {
                    match operator.remove_all(&dir).await {
                        Ok(()) => {
                            removed_dirs += 1;
                            tracing::info!("removed record dir '{}' from storage", dir);
                        }
                        Err(error) => {
                            warn!(dir = %dir, ?error, "failed to remove record dir from storage");
                        }
                    }
                }
            }
        }
    }

    Ok(Json(api::recorder::DeleteRecordingsResponse {
        deleted,
        removed_dirs,
    }))
}

// ---- Manual start & status proxy ----

#[derive(serde::Deserialize, Default)]
struct StartRecordQuery {
    #[serde(default)]
    nodes: Vec<String>,
    node: Option<String>,
}

#[derive(serde::Serialize)]
struct StartRecordResponse {
    id: String,
    started: bool,
    record_id: String,
    record_dir: String,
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
        return Err(AppError::BadRequest(
            "at least one of audio or video must be enabled".to_owned(),
        ));
    }

    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let mut requested = q.nodes;
    if let Some(alias) = q.node
        && !requested.contains(&alias)
    {
        requested.push(alias);
    }

    let server = if !requested.is_empty() {
        state.router.validate_query_nodes(&requested).await?;
        state
            .nodes
            .active_or_provisioned_stream_hosts(&stream)
            .into_iter()
            .find(|node| requested.contains(&node.alias))
            .or_else(|| {
                state
                    .nodes
                    .stream_hosts(&stream)
                    .into_iter()
                    .find(|node| requested.contains(&node.alias))
            })
            .ok_or(AppError::ResourceNotFound)?
    } else {
        match state
            .nodes
            .active_or_provisioned_stream_hosts(&stream)
            .into_iter()
            .next()
            .or_else(|| state.nodes.stream_hosts(&stream).into_iter().next())
        {
            Some(node) => node,
            None if state.nodes.online_nodes().is_empty() => {
                return Err(AppError::NoAvailableNode);
            }
            None => return Err(AppError::ResourceNotFound),
        }
    };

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
            return Err(AppError::UpstreamError(status, message));
        }
    };

    let fallback_mpd_path = if let Some(prefix) = &req_body.base_dir {
        format!("{prefix}/manifest.mpd")
    } else {
        format!("{stream}/{requested_ts}/manifest.mpd")
    };

    let mut id = stream.clone();
    let mut record_ts = String::new();
    let mut record_dir = String::new();
    let mut mpd_path = fallback_mpd_path;
    let mut audio = req_body.audio;
    let mut video = req_body.video;

    if let Some(v) = response {
        if !v.id.is_empty() {
            id = v.id;
        }
        if !v.mpd_path.is_empty() {
            mpd_path = v.mpd_path;
        }
        if !v.record_id.is_empty() {
            record_ts = v.record_id;
        }
        if !v.record_dir.is_empty() {
            record_dir = v.record_dir;
        }
        if v.audio || v.video {
            audio = v.audio;
            video = v.video;
        }
    }

    if record_ts.is_empty() {
        return Err(AppError::InternalServerError(anyhow::anyhow!(
            "record_id is required from liveion"
        )));
    }
    if record_dir.is_empty() {
        record_dir = mpd_path
            .strip_suffix("/manifest.mpd")
            .unwrap_or(&mpd_path)
            .trim_end_matches('/')
            .to_string();
    }

    // Parse date from record metadata and upsert index
    if let Err(err) = RecordingsIndexService::upsert(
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
        id,
        started: true,
        record_id: record_ts,
        record_dir,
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
fn safe_record_dir_from_mpd(mpd_path: &str) -> Option<String> {
    let dir = mpd_path.strip_suffix("/manifest.mpd")?.trim_matches('/');
    if dir.is_empty()
        || dir.contains('\\')
        || dir.contains('\0')
        || dir
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some(dir.to_string())
}

#[cfg(feature = "recorder")]
#[derive(Debug)]
enum BytesRange {
    Satisfiable(std::ops::Range<u64>),
    Unsatisfiable,
}

/// Parse a single `bytes=` range against the object size. `None` means the
/// header is malformed (or names a non-bytes unit) and must be ignored.
#[cfg(feature = "recorder")]
fn parse_bytes_range(value: &str, size: u64) -> Option<BytesRange> {
    if size == 0 {
        return None;
    }
    let spec = value.strip_prefix("bytes=")?;
    if spec.contains(',') {
        // Multi-range requests would need a multipart body; ignore instead.
        return None;
    }
    let (start_s, end_s) = spec.trim().split_once('-')?;
    if start_s.is_empty() {
        // Suffix form: the last N bytes.
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return Some(BytesRange::Unsatisfiable);
        }
        Some(BytesRange::Satisfiable(size.saturating_sub(suffix)..size))
    } else {
        let start: u64 = start_s.parse().ok()?;
        if start >= size {
            return Some(BytesRange::Unsatisfiable);
        }
        if end_s.is_empty() {
            return Some(BytesRange::Satisfiable(start..size));
        }
        let end: u64 = end_s.parse().ok()?;
        if end < start {
            return None;
        }
        Some(BytesRange::Satisfiable(
            start..end.saturating_add(1).min(size),
        ))
    }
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
    use super::{
        BytesRange, parse_bytes_range, record_object_content_type, safe_record_dir_from_mpd,
    };

    fn satisfiable(value: &str, size: u64) -> std::ops::Range<u64> {
        match parse_bytes_range(value, size) {
            Some(BytesRange::Satisfiable(range)) => range,
            other => panic!("{value} should be satisfiable, got {other:?}"),
        }
    }

    #[test]
    fn parse_bytes_range_satisfiable_forms() {
        assert_eq!(satisfiable("bytes=5-9", 24), 5..10);
        assert_eq!(satisfiable("bytes=5-", 24), 5..24);
        assert_eq!(satisfiable("bytes=-4", 24), 20..24);
        assert_eq!(satisfiable("bytes=-100", 24), 0..24);
        assert_eq!(satisfiable("bytes=20-100", 24), 20..24);
        assert_eq!(satisfiable("bytes=0-18446744073709551615", 24), 0..24);
    }

    #[test]
    fn parse_bytes_range_unsatisfiable_forms() {
        assert!(matches!(
            parse_bytes_range("bytes=24-30", 24),
            Some(BytesRange::Unsatisfiable)
        ));
        assert!(matches!(
            parse_bytes_range("bytes=-0", 24),
            Some(BytesRange::Unsatisfiable)
        ));
    }

    #[test]
    fn parse_bytes_range_ignored_forms() {
        assert!(parse_bytes_range("items=1-2", 24).is_none());
        assert!(parse_bytes_range("bytes=9-5", 24).is_none());
        assert!(parse_bytes_range("bytes=abc-def", 24).is_none());
        assert!(parse_bytes_range("bytes=0-1,3-4", 24).is_none());
        assert!(parse_bytes_range("bytes=5", 24).is_none());
        assert!(parse_bytes_range("bytes=0-", 0).is_none());
    }

    #[test]
    fn safe_record_dir_from_mpd_rejects_traversal_and_empty() {
        assert_eq!(
            safe_record_dir_from_mpd("room/12345/manifest.mpd").as_deref(),
            Some("room/12345")
        );
        assert_eq!(
            safe_record_dir_from_mpd("/prefix/room/12345/manifest.mpd").as_deref(),
            Some("prefix/room/12345")
        );
        assert_eq!(safe_record_dir_from_mpd("manifest.mpd"), None);
        assert_eq!(safe_record_dir_from_mpd("/manifest.mpd"), None);
        assert_eq!(safe_record_dir_from_mpd("room/../other/manifest.mpd"), None);
        assert_eq!(safe_record_dir_from_mpd("room/./123/manifest.mpd"), None);
        assert_eq!(safe_record_dir_from_mpd("room\\123/manifest.mpd"), None);
        assert_eq!(safe_record_dir_from_mpd("room/123/other.mpd"), None);
    }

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
