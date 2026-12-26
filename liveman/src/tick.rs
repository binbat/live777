use std::{sync::Arc, time::Duration};

use glob::Pattern;
use tracing::{error, info, warn};

use api::recorder::{
    AckRecordingsRequest, DeleteRecordingsRequest, PullRecordingsRequest, RecordingKey,
    RecordingStatus,
};

use crate::service::cluster_state::LeaderState;
use crate::service::recordings_index::RecordingsIndexService;
use crate::{AppState, result::Result};

/// Liveman Auto Record Check
pub async fn auto_record_check(state: AppState, leader: Arc<LeaderState>) {
    if !state.config.auto_record.enabled {
        info!("auto_record is disabled, skip auto_record_check loop");
        return;
    }
    loop {
        tokio::select! {
            biased;
            _ = state.cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(state.config.auto_record.tick_ms)) => {}
        }
        if !leader.is_valid() {
            continue;
        }
        let _ = do_auto_record_check(&state, &leader).await;
    }
}

async fn do_auto_record_check(state: &AppState, leader: &LeaderState) -> Result<()> {
    let patterns = state.config.auto_record.auto_streams.clone();
    if patterns.is_empty() {
        return Ok(());
    }

    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let streams = state.nodes.online_stream_host_map();
    let base_prefix = state.config.auto_record.base_prefix.clone();

    for (stream_id, aliases) in streams {
        if state.cancel.is_cancelled() || !leader.is_valid() {
            return Ok(());
        }
        if !should_record(&patterns, &stream_id) {
            continue;
        }
        let Some(first_alias) = aliases.first() else {
            continue;
        };
        let Some(server) = state.nodes.node(first_alias) else {
            continue;
        };
        let is_recording = match state
            .node_client
            .get_record_status(&server, &stream_id)
            .await
        {
            Ok(Some(v)) => v.recording,
            Ok(None) => false,
            Err(error) => {
                error!(stream = %stream_id, ?error, "record status request failed");
                false
            }
        };
        if is_recording {
            continue;
        }
        let requested_ts = crate::utils::timestamp_dir();
        let base_dir = (!base_prefix.is_empty()).then(|| format!("{base_prefix}/{requested_ts}"));
        let body = api::recorder::StartRecordRequest {
            base_dir,
            ..Default::default()
        };
        match state
            .node_client
            .start_record(&server, &stream_id, &body)
            .await
        {
            Ok(Ok(response)) => {
                let fallback_mpd_path = if let Some(prefix) = &body.base_dir {
                    format!("{prefix}/manifest.mpd")
                } else {
                    format!("{stream_id}/{requested_ts}/manifest.mpd")
                };
                let mut record_ts = String::new();
                let mut mpd_path = fallback_mpd_path;
                if let Some(v) = response {
                    if !v.mpd_path.is_empty() {
                        mpd_path = v.mpd_path;
                    }
                    if !v.record_id.is_empty() {
                        record_ts = v.record_id;
                    }
                }
                if record_ts.is_empty() {
                    error!(stream = %stream_id, "record_id is required from liveion");
                    continue;
                }
                if let Err(err) = RecordingsIndexService::upsert(
                    state.database.get_connection(),
                    &stream_id,
                    &record_ts,
                    &mpd_path,
                )
                .await
                {
                    error!("{err}");
                }
            }
            Ok(Err((status, text))) => {
                error!(stream = %stream_id, %status, body = %text, "record start failed");
            }
            Err(error) => {
                error!(stream = %stream_id, ?error, "record start request failed");
            }
        }
    }
    Ok(())
}

fn should_record(patterns: &[String], stream: &str) -> bool {
    patterns
        .iter()
        .any(|p| Pattern::new(p).is_ok_and(|pat| pat.matches(stream)))
}

/// Rotate recordings when they exceed the configured max duration.
pub async fn auto_record_rotate(state: AppState, leader: Arc<LeaderState>) {
    if !state.config.auto_record.enabled || state.config.auto_record.max_recording_seconds == 0 {
        return;
    }

    loop {
        tokio::select! {
            biased;
            _ = state.cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(
                state.config.auto_record.max_recording_seconds,
            )) => {}
        }
        if !leader.is_valid() {
            continue;
        }
        let _ = do_auto_record_rotate(&state, &leader).await;
    }
}

/// Pull recording indexes from liveion nodes and ACK terminal sessions after syncing them to DB.
pub async fn record_sync(state: AppState, leader: Arc<LeaderState>) {
    if !state.config.record_sync.enabled {
        info!("record_sync is disabled, skip record_sync loop");
        return;
    }

    loop {
        tokio::select! {
            biased;
            _ = state.cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(state.config.record_sync.tick_ms)) => {}
        }
        if !leader.is_valid() {
            continue;
        }
        let _ = do_record_sync(&state, &leader).await;
    }
}

async fn do_record_sync(state: &AppState, leader: &LeaderState) -> Result<()> {
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let servers = state.nodes.nodes();
    if servers.is_empty() {
        return Ok(());
    }

    for server in servers {
        if state.cancel.is_cancelled() || !leader.is_valid() {
            return Ok(());
        }
        let since_ts = match state.cluster.record_sync_cursor(&server.alias).await {
            Ok(cursor) => cursor,
            Err(error) => {
                warn!(node = %server.alias, ?error, "failed to load record_sync cursor");
                continue;
            }
        };
        let req = PullRecordingsRequest {
            stream: None,
            since_ts,
            limit: state.config.record_sync.limit,
        };
        let pull = match state.node_client.pull_recordings(&server, &req).await {
            Ok(v) => v,
            Err(error) => {
                warn!(node = %server.alias, ?error, "record_sync pull failed");
                continue;
            }
        };

        if pull.sessions.is_empty() {
            if let Some(last_ts) = pull.last_ts
                && let Err(error) = state
                    .cluster
                    .set_record_sync_cursor(&server.alias, last_ts)
                    .await
            {
                warn!(node = %server.alias, ?error, "failed to persist record_sync cursor");
            }
            continue;
        }

        let mut ack_records: Vec<RecordingKey> = Vec::new();
        let mut upsert_failed = false;
        for session in &pull.sessions {
            let Some(record) = session.id.as_ref().filter(|id| !id.trim().is_empty()) else {
                warn!(
                    node = %server.alias,
                    stream = %session.stream,
                    mpd_path = %session.mpd_path,
                    "record_sync missing record id"
                );
                continue;
            };
            if let Err(err) = RecordingsIndexService::upsert(
                state.database.get_connection(),
                &session.stream,
                record,
                &session.mpd_path,
            )
            .await
            {
                error!("{err}");
                upsert_failed = true;
                continue;
            }
            // Keep active sessions visible to the delete safety check until
            // stopping the recorder writes a terminal status.
            if matches!(session.status, RecordingStatus::Active) {
                continue;
            }
            ack_records.push(RecordingKey {
                stream: session.stream.clone(),
                record: record.clone(),
            });
        }

        let should_advance = if ack_records.is_empty() {
            !upsert_failed && pull.last_ts.is_some()
        } else {
            let ack_req = AckRecordingsRequest {
                records: ack_records,
            };
            let mut ack_succeeded = false;
            match state.node_client.ack_recordings(&server, &ack_req).await {
                Ok(status) if status.is_success() => ack_succeeded = true,
                Ok(status) => {
                    warn!(node = %server.alias, %status, "record_sync ack failed");
                }
                Err(error) => warn!(node = %server.alias, ?error, "record_sync ack failed"),
            }
            if ack_succeeded {
                let delete_req = DeleteRecordingsRequest {
                    records: ack_req.records,
                    delete_files: false,
                };
                match state
                    .node_client
                    .delete_recordings(&server, &delete_req)
                    .await
                {
                    Ok(status) if status.is_success() => {}
                    Ok(status) => {
                        warn!(node = %server.alias, %status, "record_sync delete failed");
                    }
                    Err(error) => {
                        warn!(node = %server.alias, ?error, "record_sync delete failed");
                    }
                }
            }
            ack_succeeded && !upsert_failed
        };

        if should_advance
            && let Some(last_ts) = pull.last_ts
            && let Err(error) = state
                .cluster
                .set_record_sync_cursor(&server.alias, last_ts)
                .await
        {
            warn!(node = %server.alias, ?error, "failed to persist record_sync cursor");
        }
    }

    Ok(())
}

async fn do_auto_record_rotate(state: &AppState, leader: &LeaderState) -> Result<()> {
    let patterns = state.config.auto_record.auto_streams.clone();
    if patterns.is_empty() {
        return Ok(());
    }

    state.nodes.ensure_poll_fresh(&state.node_client).await;
    let streams = state.nodes.online_stream_host_map();
    let base_prefix = state.config.auto_record.base_prefix.clone();
    let requested_ts = crate::utils::timestamp_dir();
    let base_dir = (!base_prefix.is_empty()).then(|| format!("{base_prefix}/{requested_ts}"));

    for (stream_id, aliases) in &streams {
        if state.cancel.is_cancelled() || !leader.is_valid() {
            return Ok(());
        }
        if !should_record(&patterns, stream_id) {
            continue;
        }
        let mut active_tracks: Option<(bool, bool)> = None;
        for alias in aliases {
            let Some(server) = state.nodes.node(alias) else {
                continue;
            };
            if let Ok(Some(status)) = state
                .node_client
                .get_record_status(&server, stream_id)
                .await
                && status.recording
            {
                if active_tracks.is_none() && (status.audio.is_some() || status.video.is_some()) {
                    let audio = status.audio.unwrap_or(true);
                    let video = status.video.unwrap_or(true);
                    if audio || video {
                        active_tracks = Some((audio, video));
                    }
                }
                let _ = state.node_client.stop_record(&server, stream_id).await;
            }
        }

        let target_server = aliases
            .first()
            .and_then(|alias| state.nodes.node(alias))
            .or_else(|| state.nodes.nodes().into_iter().next());
        let Some(server) = target_server else {
            continue;
        };
        let (audio, video) = active_tracks.unwrap_or((true, true));
        let body = api::recorder::StartRecordRequest {
            base_dir: base_dir.clone(),
            audio,
            video,
        };
        if let Ok(Ok(response)) = state
            .node_client
            .start_record(&server, stream_id, &body)
            .await
        {
            let fallback_mpd_path = if let Some(prefix) = &body.base_dir {
                format!("{prefix}/manifest.mpd")
            } else {
                format!("{stream_id}/{requested_ts}/manifest.mpd")
            };
            let mut record_ts = String::new();
            let mut mpd_path = fallback_mpd_path;
            if let Some(v) = response {
                if !v.mpd_path.is_empty() {
                    mpd_path = v.mpd_path;
                }
                if !v.record_id.is_empty() {
                    record_ts = v.record_id;
                }
            }
            if record_ts.is_empty() {
                error!(stream = %stream_id, "record_id is required from liveion");
                continue;
            }
            if let Err(err) = RecordingsIndexService::upsert(
                state.database.get_connection(),
                stream_id,
                &record_ts,
                &mpd_path,
            )
            .await
            {
                error!("{err}");
            }
        }
    }

    Ok(())
}
