use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use super::{RemoveTargetError, StartTargetError, TargetOrigin};
use crate::config::TargetConfig;
use crate::stream::manager::Manager;

const SHUTDOWN_TARGET_TIMEOUT: Duration = Duration::from_secs(2);

struct RegisteredTarget {
    id: u64,
    config: TargetConfig,
    origin: TargetOrigin,
    cancel: CancellationToken,
}

struct TargetRegistry {
    shutting_down: bool,
    next_id: u64,
    entries: HashMap<(String, String), RegisteredTarget>,
    tasks: HashMap<u64, JoinHandle<()>>,
}

struct TargetManagerInner {
    shutdown_cancel: CancellationToken,
    registry: std::sync::Mutex<TargetRegistry>,
}

/// Stream-manager-level owner of static and runtime output targets.
///
/// Mirrors `SourceManager` and `CascadeManager`: tracks registered target
/// supervisors by `(stream, trimmed url)` with monotonic instance IDs so an
/// exiting supervisor can never clobber a freshly re-added target with the
/// same URL, stops targets on dynamic-stream deletion (while preserving them
/// across provisioned-stream resets), and drains running supervisors within a
/// bounded shutdown budget.
#[derive(Clone)]
pub(crate) struct TargetManager {
    inner: Arc<TargetManagerInner>,
}

impl TargetManager {
    pub(crate) fn new(root_cancel: CancellationToken) -> Self {
        Self {
            inner: Arc::new(TargetManagerInner {
                shutdown_cancel: root_cancel.child_token(),
                registry: std::sync::Mutex::new(TargetRegistry {
                    shutting_down: false,
                    next_id: 1,
                    entries: HashMap::new(),
                    tasks: HashMap::new(),
                }),
            }),
        }
    }

    /// Spawn one supervisor per configured static target. Must run after
    /// `Manager::provision_streams`: the supervisors snapshot stream state
    /// from the manager (the event bus does not replay).
    pub(crate) fn init_static(&self, manager: &Arc<Manager>) {
        // DC targets carry no media URL; their UDP bridges are owned by the
        // stream's cable hub (`attach_static_endpoints`), not by a media
        // supervisor — filter them out here instead of erroring on the empty
        // scheme.
        let targets: Vec<_> = manager
            .static_targets()
            .into_iter()
            .filter(|(_, target)| target.cables.is_empty())
            .collect();
        if targets.is_empty() {
            return;
        }
        info!(
            "[Server] Starting {} configured target(s)...",
            targets.len()
        );
        for (stream, target) in targets {
            if let Err(e) = self.start(manager, stream, target, TargetOrigin::Config) {
                error!("[target] {:?}", e);
            }
        }
    }

    /// Add a target through the runtime API: the stream must exist
    /// (provisioned or live), the URL must validate, and no target with the
    /// same URL may be registered for the stream yet.
    pub(crate) async fn start_runtime(
        &self,
        manager: &Arc<Manager>,
        stream: String,
        target: TargetConfig,
    ) -> Result<(), StartTargetError> {
        // Keep the stream read lock through registration. Dynamic deletion
        // removes the forward under the write lock before stopping targets,
        // so it either waits for and then removes this target, or this method
        // observes the deleted stream and rejects the registration.
        let stream_map = manager.stream_map.read().await;
        if !stream_map.contains_key(&stream) {
            return Err(StartTargetError::StreamNotFound(stream));
        }
        let result = self.start(manager, stream, target, TargetOrigin::Runtime);
        drop(stream_map);
        result
    }

    /// Register one output target and spawn its supervisor. Shared by
    /// [`Self::init_static`] and [`Self::start_runtime`].
    pub(crate) fn start(
        &self,
        manager: &Arc<Manager>,
        stream: String,
        target: TargetConfig,
        origin: TargetOrigin,
    ) -> Result<(), StartTargetError> {
        target
            .validate()
            .map_err(|e| StartTargetError::Invalid(anyhow::anyhow!("[{stream}] {e}")))?;

        // DC (cables) targets are owned by the stream's cable hub, not by a
        // media supervisor: static ones are filtered out by `init_static`, and
        // the runtime API rejects them here with a clear 400.
        if !target.cables.is_empty() {
            return Err(StartTargetError::Invalid(anyhow::anyhow!(
                "[{stream}] DC targets (cables) are config-only and cannot be managed through /api/targets"
            )));
        }

        let cancel = self.inner.shutdown_cancel.child_token();
        let run = build_supervisor_future(manager, &stream, &target, cancel.clone())?;
        let key = (stream.clone(), target.url.trim().to_string());

        let mut registry = self
            .inner
            .registry
            .lock()
            .expect("target registry lock poisoned");
        if registry.shutting_down || self.inner.shutdown_cancel.is_cancelled() {
            return Err(StartTargetError::Invalid(anyhow::anyhow!(
                "[{stream}] target manager is shutting down"
            )));
        }
        if registry.entries.contains_key(&key) {
            return Err(StartTargetError::Duplicate(key.1));
        }
        let id = registry.next_id;
        registry.next_id = registry.next_id.wrapping_add(1).max(1);
        registry.entries.insert(
            key.clone(),
            RegisteredTarget {
                id,
                config: target,
                origin,
                cancel,
            },
        );
        let cleanup = self.clone();
        let handle = tokio::spawn(async move {
            run.await;
            cleanup.unregister_if_matching(&key, id);
        });
        registry.tasks.insert(id, handle);
        Ok(())
    }

    fn unregister_if_matching(&self, key: &(String, String), id: u64) {
        let mut registry = self
            .inner
            .registry
            .lock()
            .expect("target registry lock poisoned");
        registry.tasks.remove(&id);
        if registry.entries.get(key).is_some_and(|e| e.id == id) {
            registry.entries.remove(key);
        }
    }

    /// Remove a *runtime* target and cancel its supervisor immediately.
    /// Config-owned targets stay registered.
    pub(crate) fn remove_runtime(
        &self,
        stream: &str,
        url: &str,
    ) -> Result<TargetConfig, RemoveTargetError> {
        let key = (stream.to_string(), url.trim().to_string());
        let entry = {
            let mut registry = self
                .inner
                .registry
                .lock()
                .expect("target registry lock poisoned");
            match registry.entries.get(&key) {
                None => return Err(RemoveTargetError::NotFound),
                Some(entry) if entry.origin == TargetOrigin::Config => {
                    return Err(RemoveTargetError::ConfigOwned);
                }
                Some(_) => registry.entries.remove(&key).expect("entry checked above"),
            }
        };
        entry.cancel.cancel();
        Ok(entry.config)
    }

    /// Every registered output target as `(stream, config, origin)`, sorted
    /// by stream then URL for a deterministic API response.
    pub(crate) fn list(&self) -> Vec<(String, TargetConfig, TargetOrigin)> {
        let mut targets: Vec<_> = self
            .inner
            .registry
            .lock()
            .expect("target registry lock poisoned")
            .entries
            .iter()
            .map(|((stream, _), entry)| (stream.clone(), entry.config.clone(), entry.origin))
            .collect();
        targets.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.url.cmp(&b.1.url)));
        targets
    }

    /// Stop and unregister every target attached to a deleted dynamic stream.
    /// Provisioned-stream resets intentionally skip this so configured and
    /// runtime targets survive the standby reset.
    pub(crate) fn stop_stream(&self, stream: &str) {
        let removed: Vec<RegisteredTarget> = {
            let mut registry = self
                .inner
                .registry
                .lock()
                .expect("target registry lock poisoned");
            let keys: Vec<(String, String)> = registry
                .entries
                .keys()
                .filter(|(s, _)| s == stream)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| registry.entries.remove(&key))
                .collect()
        };
        for entry in removed {
            entry.cancel.cancel();
        }
    }

    /// Cancel all registered targets, reject new registrations, and wait for
    /// exiting supervisors within a bounded shutdown budget.
    pub(crate) async fn shutdown(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut registry = self
                .inner
                .registry
                .lock()
                .expect("target registry lock poisoned");
            registry.shutting_down = true;
            for (_, entry) in registry.entries.drain() {
                entry.cancel.cancel();
            }
            registry.tasks.drain().map(|(_, handle)| handle).collect()
        };
        self.inner.shutdown_cancel.cancel();
        if handles.is_empty() {
            return;
        }
        let mut join_set = JoinSet::new();
        for handle in handles {
            join_set.spawn(async move {
                let _ = handle.await;
            });
        }
        let _ = tokio::time::timeout(SHUTDOWN_TARGET_TIMEOUT, async {
            while join_set.join_next().await.is_some() {}
        })
        .await;
    }
}

fn build_supervisor_future(
    manager: &Arc<Manager>,
    stream: &str,
    target: &TargetConfig,
    cancel: CancellationToken,
) -> Result<Pin<Box<dyn Future<Output = ()> + Send>>, StartTargetError> {
    // Config validation already rejected unknown schemes; stay defensive so
    // a programmatic caller cannot panic the dispatch.
    let scheme = target
        .url
        .trim()
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match scheme.as_str() {
        #[cfg(feature = "target-whip")]
        "whip" | "whips" => {
            let ctx = super::whip::WhipTargetContext::new(
                manager.clone(),
                stream.to_string(),
                target.clone(),
                cancel,
            )
            .map_err(|e| StartTargetError::Invalid(anyhow::anyhow!(e)))?;
            Ok(Box::pin(ctx.run()))
        }
        #[cfg(feature = "target-rtp")]
        "rtp" => {
            let ctx = super::rtp::RtpTargetContext::new(
                manager.clone(),
                stream.to_string(),
                target.clone(),
                cancel,
            )
            .map_err(|e| StartTargetError::Invalid(anyhow::anyhow!(e)))?;
            Ok(Box::pin(ctx.run()))
        }
        #[cfg(feature = "target-rtsp")]
        "rtsp" => {
            let ctx = super::rtsp::RtspTargetContext::new(
                manager.clone(),
                stream.to_string(),
                target.clone(),
                cancel,
            )
            .map_err(|e| StartTargetError::Invalid(anyhow::anyhow!(e)))?;
            Ok(Box::pin(ctx.run()))
        }
        other => {
            let _ = (manager, cancel);
            Err(StartTargetError::Invalid(anyhow::anyhow!(
                "[{stream}] unsupported target url scheme: {other}"
            )))
        }
    }
}

#[cfg(all(test, feature = "target-rtp"))]
mod tests {
    use super::*;
    use crate::config::Config;

    fn rtp_target(url: &str) -> TargetConfig {
        TargetConfig {
            url: url.to_string(),
            multicast_interface: None,
            ttl: None,
            payload_type: None,
            sdp_file: None,
            cables: vec![],
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_registration_synchronizes_with_stream_deletion() {
        let cancel = CancellationToken::new();
        let manager = Arc::new(Manager::new(Config::default(), cancel.clone()).await);
        manager.stream_create("cam".to_string()).await.unwrap();

        // Pause registration at the registry lock on a dedicated OS thread so
        // the std::sync::MutexGuard is never held across an await point. Once
        // start_runtime holds the stream read lock, deletion cannot remove the
        // forward until the target is registered and visible to stop_stream.
        let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
        let (unlock_tx, unlock_rx) = std::sync::mpsc::channel();
        let lock_manager = manager.clone();
        let lock_thread = std::thread::spawn(move || {
            let registry = lock_manager
                .target_manager
                .inner
                .registry
                .lock()
                .expect("target registry lock poisoned");
            let _ = locked_tx.send(());
            let _ = unlock_rx.recv();
            drop(registry);
        });
        locked_rx.await.expect("lock thread exited before locking");

        let start_manager = manager.clone();
        let start = tokio::spawn(async move {
            start_manager
                .target_manager
                .start_runtime(
                    &start_manager,
                    "cam".to_string(),
                    rtp_target("rtp://127.0.0.1:5004"),
                )
                .await
        });
        let registration_holds_read = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if manager.stream_map.try_write().is_err() {
                    // A transient reader may finish during this delay; the
                    // registration read lock remains held at the registry.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    return manager.stream_map.try_write().is_err();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or(false);

        let delete_manager = manager.clone();
        let delete =
            tokio::spawn(async move { delete_manager.stream_delete("cam".to_string()).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        unlock_tx.send(()).expect("lock thread exited early");
        lock_thread.join().expect("lock thread panicked");

        let start_result = tokio::time::timeout(Duration::from_secs(5), start)
            .await
            .expect("runtime registration timed out")
            .expect("runtime registration panicked");
        let delete_result = tokio::time::timeout(Duration::from_secs(5), delete)
            .await
            .expect("stream deletion timed out")
            .expect("stream deletion panicked");
        cancel.cancel();

        assert!(
            registration_holds_read,
            "runtime registration did not hold the stream read lock"
        );
        start_result.expect("runtime registration failed");
        delete_result.expect("stream deletion failed");
        assert!(manager.target_manager.list().is_empty());
    }
}
