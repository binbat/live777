use glob::Pattern;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::{RwLock, broadcast};
use tokio::time::{self, MissedTickBehavior};

use opendal::Operator;
#[cfg(feature = "recorder")]
use storage::init_operator;

use crate::event::Event;
use crate::stream::manager::Manager;
use api::recorder::{
    AckRecordingsRequest, AckRecordingsResponse, DeleteRecordingsRequest, DeleteRecordingsResponse,
    PullRecordingsRequest, PullRecordingsResponse, RecordingStatus,
};
use chrono::Utc;

#[cfg(feature = "recorder")]
use crate::config::RecorderConfig;

mod index;
mod pli_backoff;
mod rtp_timestamp;
mod segmenter;
mod task;
#[cfg(test)]
mod tests;
mod uploader;
use task::RecordingTask;
pub mod codec;
mod fmp4;
use index::{RecordingIndexEntry, RecordingsIndex};
use uploader::UploadManager;

static TASKS: Lazy<RwLock<HashMap<String, RecordingTask>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));
static STREAM_LOCKS: Lazy<std::sync::Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    Lazy::new(|| std::sync::Mutex::new(HashMap::new()));

fn stream_lock(stream: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = STREAM_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, v| v.strong_count() > 0);
    if let Some(lock) = map.get(stream).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    map.insert(stream.to_string(), Arc::downgrade(&lock));
    lock
}

static STORAGE: Lazy<RwLock<Option<Operator>>> = Lazy::new(|| RwLock::new(None));
static INDEX: Lazy<RwLock<Option<Arc<RecordingsIndex>>>> = Lazy::new(|| RwLock::new(None));
static NODE_ALIAS: Lazy<RwLock<Option<String>>> = Lazy::new(|| RwLock::new(None));
static UPLOADER: Lazy<RwLock<Option<Arc<UploadManager>>>> = Lazy::new(|| RwLock::new(None));

#[derive(Clone, Debug)]
pub struct RecordingInfo {
    pub record_dir: String,
    pub record_id: i64,
    pub start_ts_micros: i64,
    pub audio: bool,
    pub video: bool,
}

/// Record start failed because the stream carries a video track whose codec
/// the recorder cannot write (supported: H264/H265/VP9/AV1). Surfaced as a
/// client error (400) by the route layer — a silently video-less recording
/// is worse than no recording (live777#524).
#[derive(Debug)]
pub struct UnsupportedVideoCodec(pub String);

impl std::fmt::Display for UnsupportedVideoCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "video codec {} is not supported by the recorder", self.0)
    }
}

impl std::error::Error for UnsupportedVideoCodec {}

/// Record start failed because the stream carries an audio track whose codec
/// the recorder cannot write (supported: Opus). Surfaced as a client error
/// (400) by the route layer.
#[derive(Debug)]
pub struct UnsupportedAudioCodec(pub String);

impl std::fmt::Display for UnsupportedAudioCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "audio codec {} is not supported by the recorder", self.0)
    }
}

impl std::error::Error for UnsupportedAudioCodec {}

/// Record start failed because the stream does not expose any of the requested
/// tracks (or timed out waiting for them). Surfaced as 400 by the route layer.
#[derive(Debug)]
pub struct MissingRequestedTrack {
    pub audio: bool,
    pub video: bool,
}

impl std::fmt::Display for MissingRequestedTrack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match (self.audio, self.video) {
            (true, false) => "stream does not have an audio track to record",
            (false, true) => "stream does not have a video track to record",
            _ => "stream does not have any requested media track to record",
        };
        write!(f, "{msg}")
    }
}

impl std::error::Error for MissingRequestedTrack {}

/// Record start failed because the stream is already recording with a different
/// audio/video track selection. Surfaced as 409 by the route layer.
#[derive(Debug)]
pub struct RecordingConflict {
    pub stream: String,
    pub active_audio: bool,
    pub active_video: bool,
    pub requested_audio: bool,
    pub requested_video: bool,
}

impl std::fmt::Display for RecordingConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "stream {} is already recording with audio={}, video={} (requested audio={}, video={})",
            self.stream,
            self.active_audio,
            self.active_video,
            self.requested_audio,
            self.requested_video
        )
    }
}

impl std::error::Error for RecordingConflict {}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PlaybackIndexEntry {
    pub record: String,
    pub mpd_path: String,
    pub duration_ms: Option<i32>,
}

/// Initialize recorder event listener.
#[cfg(feature = "recorder")]
pub async fn init(manager: Arc<Manager>, cfg: RecorderConfig) {
    let manager_clone = manager.clone();

    // Initialize storage Operator
    {
        let mut storage_writer = STORAGE.write().await;
        if storage_writer.is_none() {
            tracing::info!(
                "[recorder] initializing storage operator with config: {:?}",
                cfg.storage
            );
            match init_operator(&cfg.storage).await {
                Ok(op) => {
                    *storage_writer = Some(op);
                    tracing::info!("[recorder] storage backend initialized successfully");
                }
                Err(e) => {
                    tracing::error!("[recorder] failed to initialize storage backend: {}", e);
                    return;
                }
            }
        } else {
            tracing::debug!("[recorder] storage operator already initialized");
        }
    }

    {
        let mut alias = NODE_ALIAS.write().await;
        *alias = cfg.node_alias.clone();
    }

    if let Some(index_path) = resolve_index_path(&cfg) {
        let mut index_writer = INDEX.write().await;
        if index_writer.is_none() {
            match RecordingsIndex::load(index_path).await {
                Ok(idx) => {
                    *index_writer = Some(Arc::new(idx));
                    tracing::info!("[recorder] index.json initialized");
                }
                Err(e) => {
                    tracing::error!("[recorder] failed to load index.json: {}", e);
                }
            }
        }
    }

    if cfg.upload.enabled {
        if cfg.upload.liveman_url.trim().is_empty() {
            tracing::warn!("[recorder] upload enabled but liveman_url is empty");
        } else {
            let mut uploader_guard = UPLOADER.write().await;
            if uploader_guard.is_none() {
                match UploadManager::load(cfg.upload.clone()).await {
                    Ok(manager) => {
                        let manager = Arc::new(manager);
                        tokio::spawn(manager.clone().run());
                        *uploader_guard = Some(manager);
                        tracing::info!("[recorder] uploader initialized");
                    }
                    Err(e) => {
                        tracing::error!("[recorder] failed to init uploader: {}", e);
                    }
                }
            }
        }
    }

    let cfg = Arc::new(cfg);
    let cfg_for_events = cfg.clone();
    let mut recv = manager.subscribe_event();
    tokio::spawn(async move {
        loop {
            match recv.recv().await {
                Ok(Event::StreamCreated { stream }) => {
                    // On-demand streams have no media yet at StreamCreated;
                    // their recording starts on PublishStarted instead.
                    if manager_clone.is_on_demand_stream(&stream) {
                        continue;
                    }
                    if should_record(&cfg_for_events.auto_streams, &stream)
                        && let Err(e) =
                            start(manager_clone.clone(), stream.clone(), None, true, true).await
                    {
                        tracing::error!("[recorder] start failed: {}", e);
                    }
                }
                Ok(Event::PublishStarted { stream, .. }) => {
                    // Media just became available on an on-demand stream
                    // (virtual source started or a publisher attached).
                    if manager_clone.is_on_demand_stream(&stream)
                        && should_record(&cfg_for_events.auto_streams, &stream)
                        && let Err(e) =
                            start(manager_clone.clone(), stream.clone(), None, true, true).await
                    {
                        tracing::error!("[recorder] start failed: {}", e);
                    }
                }
                Ok(Event::PublishStopped { stream, .. }) => {
                    // On-demand stream went idle; stop and finalize the
                    // recording for this active epoch.
                    if manager_clone.is_on_demand_stream(&stream) {
                        stop_task(&stream).await;
                    }
                }
                Ok(Event::StreamDeleted { stream, .. }) => {
                    stop_task(&stream).await;
                }
                Ok(_) => {}
                // Dropped events must not silently lose auto start/stop:
                // reconcile the task set against the manager's actual streams.
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("[recorder] dropped {} stream events, reconciling", n);
                    reconcile(&manager_clone, &cfg_for_events).await;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    if cfg.max_recording_seconds > 0 {
        let manager_for_rotation = manager.clone();
        let cfg_for_rotation = cfg.clone();
        tokio::spawn(async move {
            rotation_loop(manager_for_rotation, cfg_for_rotation).await;
        });
    } else {
        tracing::info!("[recorder] max_recording_seconds is 0, automatic rotation disabled");
    }
}

/// Stop and finalize the recording task for `stream`, if one is running.
#[cfg(feature = "recorder")]
async fn stop_task(stream: &str) {
    let per_stream = stream_lock(stream);
    let _stream_guard = per_stream.lock().await;

    let task_opt = {
        let mut map = TASKS.write().await;
        map.remove(stream)
    };

    if let Some(task) = task_opt {
        let info = task.info.clone();
        let outcome = task.stop().await;
        update_index_on_stop(stream, &info, outcome).await;
        tracing::info!("[recorder] stop recording task for {}", stream);
    }
}

/// Re-sync the recording task set with the manager's actual streams after
/// events were dropped (broadcast lag): stop tasks whose stream is gone and
/// start tasks for auto-record streams that appeared while we were behind.
/// `start` is idempotent, so already-recording streams are skipped.
#[cfg(feature = "recorder")]
async fn reconcile(manager: &Arc<Manager>, cfg: &RecorderConfig) {
    let streams = manager.snapshot(&[]).await;
    let live: std::collections::HashSet<&str> = streams.iter().map(|s| s.id.as_str()).collect();

    let stale: Vec<String> = {
        let map = TASKS.read().await;
        map.keys()
            .filter(|stream| !live.contains(stream.as_str()))
            .cloned()
            .collect()
    };
    for stream in stale {
        stop_task(&stream).await;
    }

    for stream in streams {
        // Standby on-demand streams have no media; their recording starts
        // with the next PublishStarted, not here.
        if manager.is_on_demand_stream(&stream.id) && stream.publish.sessions.is_empty() {
            continue;
        }
        if should_record(&cfg.auto_streams, &stream.id)
            && let Err(e) = start(manager.clone(), stream.id.clone(), None, true, true).await
        {
            tracing::error!("[recorder] start failed: {}", e);
        }
    }
}

/// Entry point for starting recording manually or automatically
pub async fn start(
    manager: Arc<Manager>,
    stream: String,
    base_dir: Option<String>,
    audio: bool,
    video: bool,
) -> anyhow::Result<RecordingInfo> {
    let per_stream = stream_lock(&stream);
    let _stream_guard = per_stream.lock().await;

    {
        let map = TASKS.read().await;
        if let Some(existing) = map.get(&stream) {
            if existing.info.audio == audio && existing.info.video == video {
                tracing::info!("[recorder] stream {} is already recording", stream);
                return Ok(existing.info.clone());
            }
            return Err(RecordingConflict {
                stream,
                active_audio: existing.info.audio,
                active_video: existing.info.video,
                requested_audio: audio,
                requested_video: video,
            }
            .into());
        }
    }

    let uploader = { UPLOADER.read().await.clone() };
    let local_dir = uploader.as_ref().map(|u| u.local_dir());
    let task = RecordingTask::spawn(
        manager, &stream, base_dir, audio, video, uploader, local_dir,
    )
    .await?;
    let info = task.info.clone();
    update_index_on_start(&stream, &info).await;
    {
        let mut map = TASKS.write().await;
        map.insert(stream.clone(), task);
    }

    tracing::info!("[recorder] spawn recording task for {}", stream);
    Ok(info)
}

/// Check whether a stream is currently being recorded on this node
pub async fn is_recording(stream: &str) -> bool {
    let map = TASKS.read().await;
    map.contains_key(stream)
}

/// Return metadata for an active recording on this node, if any.
pub async fn recording_info(stream: &str) -> Option<RecordingInfo> {
    let map = TASKS.read().await;
    map.get(stream).map(|task| task.info.clone())
}

// Query by stream id only

fn should_record(patterns: &[String], stream: &str) -> bool {
    for p in patterns {
        if let Ok(pat) = Pattern::new(p)
            && pat.matches(stream)
        {
            return true;
        }
    }
    false
}

/// Stop recording for a given stream if running
pub async fn stop(stream: String) -> anyhow::Result<()> {
    let per_stream = stream_lock(&stream);
    let _stream_guard = per_stream.lock().await;

    let task_opt = {
        let mut map = TASKS.write().await;
        map.remove(&stream)
    };

    if let Some(task) = task_opt {
        let info = task.info.clone();
        let outcome = task.stop().await;
        update_index_on_stop(&stream, &info, outcome).await;
        tracing::info!("[recorder] stopped recording task for {}", stream);
    } else {
        tracing::info!("[recorder] no recording task found for {}", stream);
    }
    Ok(())
}

async fn update_index_on_start(stream: &str, info: &RecordingInfo) {
    let index_opt = get_index().await;
    if index_opt.is_none() {
        return;
    }

    let record = record_key(info);
    let mpd_path = format!("{}/manifest.mpd", info.record_dir);
    let entry = RecordingIndexEntry {
        record,
        stream: stream.to_string(),
        record_dir: info.record_dir.clone(),
        mpd_path,
        start_ts: info.start_ts_micros,
        end_ts: None,
        duration_ms: None,
        status: RecordingStatus::Active,
        node_alias: NODE_ALIAS.read().await.clone(),
        updated_at: Utc::now().timestamp_micros(),
    };

    if let Some(index) = index_opt
        && let Err(e) = index.upsert(entry).await
    {
        tracing::error!("[recorder] index.json upsert failed: {}", e);
    }
}

async fn update_index_on_stop(
    stream: &str,
    info: &RecordingInfo,
    outcome: task::RecordingStopOutcome,
) {
    if let Some(index) = get_index().await {
        let record = record_key(info);
        if let Err(e) = index
            .update_status(
                stream,
                &record,
                outcome.status,
                Some(outcome.end_ts),
                Some(outcome.duration_ms),
            )
            .await
        {
            tracing::error!("[recorder] index.json update failed: {}", e);
        }
    }
}

async fn get_index() -> Option<Arc<RecordingsIndex>> {
    let index = INDEX.read().await;
    index.clone()
}

pub async fn pull_recordings(req: PullRecordingsRequest) -> anyhow::Result<PullRecordingsResponse> {
    let Some(index) = get_index().await else {
        return Ok(PullRecordingsResponse {
            sessions: Vec::new(),
            last_ts: None,
        });
    };

    let (sessions, last_ts) = index
        .list_sessions(req.stream, req.since_ts, req.limit)
        .await;

    Ok(PullRecordingsResponse { sessions, last_ts })
}

pub async fn ack_recordings(req: AckRecordingsRequest) -> anyhow::Result<AckRecordingsResponse> {
    let Some(index) = get_index().await else {
        return Ok(AckRecordingsResponse { acked: 0 });
    };

    let acked = index.ack(req).await?;
    Ok(AckRecordingsResponse { acked })
}

pub async fn delete_recordings(
    req: DeleteRecordingsRequest,
) -> anyhow::Result<DeleteRecordingsResponse> {
    let Some(index) = get_index().await else {
        return Ok(DeleteRecordingsResponse {
            deleted: 0,
            removed_dirs: 0,
        });
    };

    let delete_files = req.delete_files;
    let removed = index.delete_acked(req).await?;
    let deleted = removed.len();

    let mut removed_dirs = 0usize;
    if delete_files && !removed.is_empty() {
        let operator = STORAGE.read().await.as_ref().cloned();
        if let Some(operator) = operator {
            // Rotation can leave several index rows on one record dir;
            // remove each directory once.
            let mut dirs = std::collections::HashSet::new();
            for entry in removed {
                if dirs.insert(entry.record_dir.clone()) {
                    match operator.remove_all(&entry.record_dir).await {
                        Ok(()) => {
                            removed_dirs += 1;
                            tracing::info!(
                                "[recorder] removed record dir {} from storage",
                                entry.record_dir
                            );
                        }
                        Err(e) => {
                            tracing::warn!(
                                "[recorder] failed to remove record dir {} from storage: {}",
                                entry.record_dir,
                                e
                            );
                        }
                    }
                }
            }
        } else {
            tracing::warn!(
                "[recorder] delete_files requested but recorder storage is not available"
            );
        }
    }

    Ok(DeleteRecordingsResponse {
        deleted,
        removed_dirs,
    })
}

pub async fn list_playback_streams() -> anyhow::Result<Vec<String>> {
    let Some(index) = get_index().await else {
        return Ok(Vec::new());
    };

    let streams = index.list_streams().await;
    let mut playable_streams = Vec::with_capacity(streams.len());
    for stream in streams {
        if !list_playback_entries(&stream).await?.is_empty() {
            playable_streams.push(stream);
        }
    }

    Ok(playable_streams)
}

pub async fn list_playback_entries(stream: &str) -> anyhow::Result<Vec<PlaybackIndexEntry>> {
    let Some(index) = get_index().await else {
        return Ok(Vec::new());
    };

    let mut entries = index.list_playback_entries(stream).await;
    if let Some(operator) = STORAGE.read().await.as_ref().cloned() {
        let mut playable_entries = Vec::with_capacity(entries.len());
        for entry in entries {
            match operator.exists(&entry.mpd_path).await {
                Ok(true) => playable_entries.push(entry),
                Ok(false) => {
                    tracing::warn!(
                        "[recorder] skip playback entry without manifest: {}",
                        entry.mpd_path
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "[recorder] skip playback entry after manifest check failed: {} ({})",
                        entry.mpd_path,
                        e
                    );
                }
            }
        }
        entries = playable_entries;
    }

    Ok(entries)
}

/// Open a stored recording object for streaming reads, returning its total
/// size and an opendal reader. `None` when the recorder storage is not
/// configured.
pub async fn open_object(path: &str) -> anyhow::Result<Option<(u64, opendal::Reader)>> {
    let operator = STORAGE.read().await.as_ref().cloned();
    let Some(operator) = operator else {
        return Ok(None);
    };

    let meta = operator.stat(path).await?;
    let reader = operator.reader(path).await?;
    Ok(Some((meta.content_length(), reader)))
}

fn record_key(info: &RecordingInfo) -> String {
    if info.record_id > 0 {
        return info.record_id.to_string();
    }

    let ts = (info.start_ts_micros / 1_000_000).max(0);
    ts.to_string()
}

fn resolve_index_path(cfg: &RecorderConfig) -> Option<PathBuf> {
    if let Some(path) = cfg.index_path.as_ref()
        && !path.trim().is_empty()
    {
        return Some(PathBuf::from(path));
    }

    Some(PathBuf::from("./recordings/index.json"))
}

#[cfg(feature = "recorder")]
async fn rotation_loop(manager: Arc<Manager>, cfg: Arc<RecorderConfig>) {
    let max_seconds = cfg.max_recording_seconds;
    if max_seconds == 0 {
        return;
    }

    let interval_secs = rotation_check_interval(max_seconds);
    let mut ticker = time::interval(Duration::from_secs(interval_secs));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        ticker.tick().await;
        if let Err(e) = enforce_max_duration(manager.clone(), max_seconds).await {
            tracing::error!("[recorder] duration rotation failed: {}", e);
        }
    }
}

#[cfg(feature = "recorder")]
async fn enforce_max_duration(manager: Arc<Manager>, max_seconds: u64) -> anyhow::Result<()> {
    let max_duration = Duration::from_secs(max_seconds);
    let candidates: Vec<(String, Option<String>, bool, bool)> = {
        let map = TASKS.read().await;
        map.iter()
            .filter_map(|(stream, task)| {
                if task.has_exceeded(max_duration) {
                    Some((
                        stream.clone(),
                        task.next_rotation_base_dir(),
                        task.info.audio,
                        task.info.video,
                    ))
                } else {
                    None
                }
            })
            .collect()
    };

    if candidates.is_empty() {
        return Ok(());
    }

    tracing::info!(
        "[recorder] rotating {} streams after {} seconds",
        candidates.len(),
        max_seconds
    );

    for (stream, _, _, _) in &candidates {
        if let Err(e) = stop(stream.clone()).await {
            tracing::error!(
                "[recorder] failed to stop stream {} during rotation: {}",
                stream,
                e
            );
        }
    }

    for (stream, base_dir, audio, video) in candidates {
        if let Err(e) = start(manager.clone(), stream.clone(), base_dir, audio, video).await {
            tracing::error!(
                "[recorder] failed to restart stream {} during rotation: {}",
                stream,
                e
            );
        } else {
            tracing::info!(
                "[recorder] restarted recording for stream {} after reaching max duration",
                stream
            );
        }
    }

    Ok(())
}

#[cfg(feature = "recorder")]
fn rotation_check_interval(max_seconds: u64) -> u64 {
    let quarter = max_seconds / 4;
    let base = if quarter == 0 { 1 } else { quarter };
    base.clamp(1, 300)
}
