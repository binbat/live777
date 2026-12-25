use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use auth::{AuthState, access::access_middleware, validate_middleware};
use axum::{Router, extract::Request, middleware, response::IntoResponse, routing::post};
use http::{StatusCode, Uri};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;
use tracing::{error, info, info_span};

use crate::admin::{authorize, token};
use crate::config::{Config, UpdateMode};
use crate::service::{cluster_state::ClusterState, database::DatabaseService};
use crate::store::{Node, NodeKind, Storage};

#[cfg(feature = "webui")]
#[derive(rust_embed::RustEmbed)]
#[folder = "../assets/liveman/"]
struct Assets;

mod admin;
pub mod config;
pub mod entity;
mod error;
pub mod migration;
mod result;
mod route;
pub mod service;
mod sse;
mod store;
mod tick;
#[cfg(feature = "usage")]
pub mod usage;
mod utils;

const SESSION_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const SESSION_RECONCILE_GRACE: Duration = Duration::from_secs(30);

pub async fn serve<F>(cfg: Config, listener: TcpListener, signal: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    info!("Server listening on {}", listener.local_addr().unwrap());

    // Initialize database connection (recordings index)
    let database_service = DatabaseService::new(&cfg.database)
        .await
        .expect("Failed to initialize database connection");

    // Initialize file storage operator if recorder feature is enabled
    #[cfg(feature = "recorder")]
    let file_storage = if cfg!(feature = "recorder") {
        match storage::init_operator(&cfg.recorder.storage).await {
            Ok(operator) => {
                info!("File storage initialized successfully");
                Some(operator)
            }
            Err(e) => {
                error!(
                    "Failed to initialize file storage: {}, continuing without file storage",
                    e
                );
                None
            }
        }
    } else {
        None
    };

    // Everything on `client_req` is a short request/response exchange
    // (WHIP/WHEP proxying, session and cascade calls); SSE builds its own
    // client in sse.rs. Bound it anyway so a node that accepts TCP but
    // stalls cannot wedge the caller (notably the cascade supervisor).
    let client_req = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30));
    let client_mem = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(500))
        .timeout(Duration::from_millis(1000));

    #[cfg(feature = "net4mqtt")]
    let (client_req, client_mem) = if let Some(proxy) = match cfg.net4mqtt.clone() {
        Some(c) => {
            // References: https://github.com/seanmonstar/reqwest/issues/899
            let target = reqwest::Url::parse(&format!("socks5h://{}", c.listen)).unwrap();
            Some(reqwest::Proxy::custom(move |url| match url.host_str() {
                Some(host) => {
                    if host.ends_with(c.domain.as_str()) {
                        Some(target.clone())
                    } else {
                        None
                    }
                }
                None => None,
            }))
        }
        None => None,
    } {
        info!("net4mqtt proxy: {:?}", proxy);
        (client_req.proxy(proxy.clone()), client_mem.proxy(proxy))
    } else {
        (client_req, client_mem)
    };

    let store = Storage::new(client_mem.build().unwrap());
    let cluster = ClusterState::new(database_service.get_connection().clone())
        .with_session_route_ttl_secs(cfg.cluster_state.session_route_ttl_secs);
    let cancel = CancellationToken::new();
    let nodes = store.get_map_nodes_mut();
    for v in cfg.nodes.clone() {
        let mut node = Node::new(v.token.clone(), NodeKind::Static, v.url.clone(), v.mode);
        node.sub_max = v.sub_max.or_else(|| cfg.node_sub_max(&v.alias));
        node.accepting = match cluster.ensure_node(&v.alias, v.accepting).await {
            Ok(accepting) => accepting,
            Err(error) => {
                tracing::warn!(alias = %v.alias, ?error, "failed to load node accepting policy");
                v.accepting.unwrap_or(true)
            }
        };
        node.max_peer_connections = v.max_peer_connections;
        nodes.write().unwrap().insert(v.alias.clone(), node);

        if v.mode == UpdateMode::Sse {
            tokio::spawn(crate::sse::subscribe_streams(
                v.url,
                v.token,
                v.alias,
                store.clone(),
                cancel.clone(),
            ));
        }
    }

    #[cfg(feature = "net4mqtt")]
    {
        if let Some(mut c) = cfg.net4mqtt.clone() {
            c.validate();
            let (sender, mut receiver) =
                tokio::sync::mpsc::channel::<(String, String, Vec<u8>)>(10);
            let (x_sender, mut x_receiver) =
                tokio::sync::mpsc::unbounded_channel::<(String, String, Vec<u8>)>();

            let domain = c.domain.clone();
            let cancel_net4mqtt = cancel.clone();

            std::thread::spawn(move || {
                tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(async move {
                        loop {
                            if cancel_net4mqtt.is_cancelled() {
                                return;
                            }
                            let listener = TcpListener::bind(c.listen).await.unwrap();
                            let alias = c.alias.clone();
                            tokio::select! {
                                _ = cancel_net4mqtt.cancelled() => {
                                    tracing::info!("net4mqtt local_socks shutting down");
                                    return;
                                }
                                result = net4mqtt::proxy::local_socks(
                                    &c.mqtt_url,
                                    listener,
                                    ("-", &alias),
                                    Some(c.domain.clone()),
                                    Some(net4mqtt::proxy::VDataConfig {
                                        receiver: Some(sender.clone()),
                                        ..Default::default()
                                    }),
                                    Some(net4mqtt::proxy::XDataConfig {
                                        sender: Some(x_sender.clone()),
                                        receiver: None,
                                    }),
                                    false,
                                ) => {
                                    match result {
                                        Ok(_) => tracing::warn!(
                                            "net4mqtt service is end, restart net4mqtt service"
                                        ),
                                        Err(e) => error!("net4mqtt error: {:?}", e),
                                    }
                                }
                            }
                            tokio::select! {
                                _ = cancel_net4mqtt.cancelled() => {
                                    tracing::info!("net4mqtt local_socks shutting down");
                                    return;
                                }
                                _ = tokio::time::sleep(tokio::time::Duration::from_secs(1)) => {}
                            }
                        }
                    });
            });

            let cancel_discovery = cancel.clone();
            let discovery_nodes = cfg.nodes.clone();
            let discovery_rules = crate::config::compile_node_rules(&cfg.node_rules);
            let cluster_discovery = cluster.clone();
            let runtime_handle = tokio::runtime::Handle::current();
            std::thread::spawn(move || {
                let dns = net4mqtt::kxdns::Kxdns::new(domain);
                tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(async move {
                        loop {
                            tokio::select! {
                                _ = cancel_discovery.cancelled() => {
                                    tracing::info!("net4mqtt discovery shutting down");
                                    return;
                                }
                                msg = receiver.recv() => {
                                    match msg {
                                        Some((agent_id, _local_id, data)) => {
                                            if data.len() > 5 {
                                                // Discovery presence is the
                                                // liveness signal for
                                                // net4mqtt nodes; policy
                                                // comes from [[nodes]] /
                                                // [[node_rules]] by alias.
                                                let mut node = Node::new(
                                                    "".to_string(),
                                                    NodeKind::Net4mqtt,
                                                    format!("http://{}", dns.registry(&agent_id)),
                                                    UpdateMode::default(),
                                                );
                                                node.online = true;
                                                node.sub_max = crate::config::resolve_sub_max_compiled(
                                                    &discovery_nodes,
                                                    &discovery_rules,
                                                    &agent_id,
                                                );
                                                node.accepting = runtime_handle
                                                    .spawn({
                                                        let cluster = cluster_discovery.clone();
                                                        let alias = agent_id.clone();
                                                        async move {
                                                            cluster
                                                                .ensure_node(&alias, None)
                                                                .await
                                                                .unwrap_or(true)
                                                        }
                                                    })
                                                    .await
                                                    .unwrap_or(true);
                                                nodes.write().unwrap().insert(agent_id.clone(), node);
                                            } else {
                                                nodes.write().unwrap().remove(&agent_id);
                                            }
                                        }
                                        None => {
                                            error!("net4mqtt discovery receiver channel closed");
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    })
            });

            let store_xdata = store.clone();
            let cancel_xdata = cancel.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel_xdata.cancelled() => {
                            tracing::info!("net4mqtt xdata handler shutting down");
                            return;
                        }
                        msg = x_receiver.recv() => {
                            match msg {
                                Some((alias, key, data)) => {
                                    if key.as_str() != "streams" {
                                        continue;
                                    }
                                    match serde_json::from_slice::<Vec<api::response::Stream>>(&data) {
                                        Ok(streams) => {
                                            if let Err(e) =
                                                store_xdata.update_snapshot(&alias, streams).await
                                            {
                                                tracing::warn!(
                                                    alias,
                                                    error = ?e,
                                                    "failed to update storage from net4mqtt"
                                                );
                                            }
                                        }
                                        Err(err) => {
                                            store_xdata.node_invalidate_snapshot(&alias);
                                            tracing::warn!(?err, "failed to decode net4mqtt streams")
                                        }
                                    }
                                }
                                None => {
                                    error!("net4mqtt xdata receiver channel closed");
                                    return;
                                }
                            }
                        }
                    }
                }
            });
        }
    }

    #[cfg(feature = "usage")]
    let usage = usage::Meter::open(&cfg.usage, database_service.get_connection().clone())
        .await
        .expect("failed to open the usage journal");
    let app_state = AppState {
        #[cfg(feature = "usage")]
        usage,
        config: cfg.clone(),
        client: client_req.build().unwrap(),
        storage: store,
        database: database_service,
        cluster: cluster.clone(),
        cancel: cancel.clone(),
        whep_locks: WhepAdmissionLocks::default(),
        #[cfg(feature = "recorder")]
        file_storage,
    };

    {
        let cluster = cluster.clone();
        let storage = app_state.storage.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    _ = interval.tick() => {
                        sync_node_policies(&cluster, &storage).await;
                    }
                }
            }
        });
    }

    {
        let cluster = cluster.clone();
        let storage = app_state.storage.clone();
        let cancel = cancel.clone();
        let batch_size = cfg.cluster_state.cleanup_batch_size;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(SESSION_RECONCILE_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    _ = interval.tick() => {
                        let db_now_ms = match cluster.db_now_millis().await {
                            Ok(now) => now,
                            Err(error) => {
                                cluster.record_cleanup_failure();
                                error!(
                                    ?error,
                                    "failed to read database clock for session reconciliation"
                                );
                                continue;
                            }
                        };
                        let snapshots = storage.authoritative_session_snapshots();
                        if snapshots.is_empty() {
                            continue;
                        }
                        for (alias, mut active_paths, mut snapshot_age) in snapshots {
                            if cancel.is_cancelled() {
                                return;
                            }
                            if snapshot_age >= SESSION_RECONCILE_GRACE
                                && cluster
                                    .has_absent_node_sessions(&alias, &active_paths)
                                    .await
                                    .unwrap_or(false)
                            {
                                match storage.refresh_single_node_snapshot(&alias).await {
                                    Ok(Some((fresh_paths, fresh_age))) => {
                                        active_paths = fresh_paths;
                                        snapshot_age = fresh_age;
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        tracing::debug!(
                                            alias,
                                            ?error,
                                            "failed to confirm idle node snapshot for reconciliation"
                                        );
                                    }
                                }
                            }
                            let cutoff = ClusterState::reconcile_cutoff_ms(
                                db_now_ms,
                                snapshot_age,
                                SESSION_RECONCILE_GRACE,
                            );
                            match cluster
                                .reconcile_node_sessions(
                                    &alias,
                                    &active_paths,
                                    cutoff,
                                    batch_size,
                                )
                                .await
                            {
                                Ok(0) => {}
                                Ok(deleted) => tracing::info!(
                                    alias,
                                    routes_deleted = deleted,
                                    "reconciled shared session routes from node snapshot"
                                ),
                                Err(error) => {
                                    cluster.record_cleanup_failure();
                                    error!(alias, ?error, "session route reconciliation failed");
                                }
                            }
                        }
                    }
                }
            }
        });
    }

    {
        let cluster = cluster.clone();
        let cancel = cancel.clone();
        let lifecycle = cfg.cluster_state.clone();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(Duration::from_secs(lifecycle.cleanup_interval_secs));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Allow startup state sync before the first sweep.
            interval.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    _ = interval.tick() => {
                        let now = match cluster.db_now_millis().await {
                            Ok(now) => now,
                            Err(error) => {
                                cluster.record_cleanup_failure();
                                error!(
                                    ?error,
                                    "failed to read database clock for cluster state cleanup"
                                );
                                continue;
                            }
                        };
                        let ttl_ms = lifecycle
                            .session_route_ttl_secs
                            .saturating_mul(1000)
                            .min(i64::MAX as u64) as i64;
                        let route_cutoff = now.saturating_sub(ttl_ms);
                        match cluster
                            .cleanup_expired_before(route_cutoff, lifecycle.cleanup_batch_size)
                            .await
                        {
                            Ok(stats) if stats.skipped => {
                                tracing::debug!(
                                    "cluster state cleanup skipped; another replica owns the sweep"
                                );
                            }
                            Ok(stats) if stats.routes_deleted > 0 => {
                                tracing::info!(
                                    routes_deleted = stats.routes_deleted,
                                    "cluster state cleanup completed"
                                );
                            }
                            Ok(_) => {
                                tracing::debug!(
                                    "cluster state cleanup completed; no expired routes"
                                );
                            }
                            Err(error) => {
                                cluster.record_cleanup_failure();
                                error!(?error, "cluster state cleanup failed");
                            }
                        }
                    }
                }
            }
        });
    }

    #[cfg(feature = "usage")]
    let usage_leader_task = Some(usage::spawn(app_state.clone()));
    #[cfg(not(feature = "usage"))]
    let usage_leader_task: Option<tokio::task::JoinHandle<()>> = None;
    let app = Router::new()
        .merge(
            route::proxy::route()
                .merge({
                    #[cfg(feature = "usage")]
                    {
                        usage::route()
                    }
                    #[cfg(not(feature = "usage"))]
                    {
                        Router::new()
                    }
                })
                .route("/api/token", post(token))
                .layer(middleware::from_fn(access_middleware))
                .layer(middleware::from_fn_with_state(
                    AuthState::new(cfg.auth.secret, cfg.auth.tokens),
                    validate_middleware,
                )),
        )
        // Registered before the CORS layer: `Router::layer` only applies to
        // routes that already exist, so anything added after it would get no
        // CORS handling at all (preflight OPTIONS would hit a 405).
        .route("/api/login", post(authorize))
        .layer(cfg.http.cors.layer())
        .with_state(app_state.clone())
        .layer(axum::middleware::from_fn(http_log::print_request_response))
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request<_>| {
                let span = info_span!(
                    "http_request",
                    uri = ?request.uri(),
                    method = ?request.method(),
                    span_id = tracing::field::Empty,
                    target_addr = tracing::field::Empty,
                );
                span.record(
                    "span_id",
                    span.id().unwrap_or(tracing::Id::from_u64(42)).into_u64(),
                );
                span
            }),
        )
        .fallback(static_handler);

    tokio::spawn(tick::cascade_check(app_state.clone()));

    tokio::spawn(tick::node_info_check(app_state.clone()));

    tokio::spawn(route::cascade::cascade_supervisor(app_state.clone()));

    let recorder_leader_task = if cfg.auto_record.enabled || cfg.record_sync.enabled {
        let lease_ttl_ms = (cfg.cluster_state.leader_lease_ttl_secs.saturating_mul(1000))
            .min(i64::MAX as u64) as i64;
        let state = app_state.clone();
        let handle = tokio::spawn(crate::service::cluster_state::run_leader_lease_loop(
            app_state.cluster.clone(),
            app_state.cancel.clone(),
            crate::service::cluster_state::RECORDER_LEADER_ROLE,
            lease_ttl_ms,
            move |recorder_leader| {
                let check_handle = tokio::spawn(tick::auto_record_check(
                    state.clone(),
                    recorder_leader.clone(),
                ));
                let rotate_handle = tokio::spawn(tick::auto_record_rotate(
                    state.clone(),
                    recorder_leader.clone(),
                ));
                let sync_handle = tokio::spawn(tick::record_sync(state, recorder_leader));
                vec![check_handle, rotate_handle, sync_handle]
            },
        ));
        Some(handle)
    } else {
        info!("auto_record and record_sync are disabled, skip recorder leader lease");
        None
    };

    let serve_cancel = app_state.cancel.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            signal.await;
            cancel.cancel();
        })
        .await
        .unwrap_or_else(|e| error!("Application error: {e}"));
    serve_cancel.cancel();

    for (role, task) in [
        ("recorder", recorder_leader_task),
        ("usage", usage_leader_task),
    ] {
        if let Some(handle) = task {
            match tokio::time::timeout(Duration::from_secs(4), handle).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => error!(role, ?error, "leader loop exited with error"),
                Err(_) => error!(role, "timed out waiting for leader lease release"),
            }
        }
    }
}

#[cfg(feature = "webui")]
async fn static_handler(uri: Uri) -> impl IntoResponse {
    let mut path = uri.path().trim_start_matches('/');
    if path.is_empty() {
        path = "index.html";
    }
    match Assets::get(path) {
        Some(content) => {
            let mime = mime_guess::from_path(path).first_or_octet_stream();
            ([(http::header::CONTENT_TYPE, mime.as_ref())], content.data).into_response()
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

#[cfg(not(feature = "webui"))]
async fn static_handler(_: Uri) -> impl IntoResponse {
    (StatusCode::NOT_FOUND, "feature webui not enable")
}

pub(crate) async fn sync_node_policies(cluster: &ClusterState, storage: &Storage) {
    match cluster.node_policies().await {
        Ok(policies) => {
            for (alias, accepting) in policies {
                let _ = storage.node_set_accepting(&alias, accepting);
            }
        }
        Err(error) => {
            tracing::warn!(?error, "failed to sync node accepting policies");
        }
    }
}

#[derive(Clone)]
struct AppState {
    #[cfg(feature = "usage")]
    usage: usage::Meter,
    config: Config,
    client: reqwest::Client,
    storage: Storage,
    database: DatabaseService,
    cluster: ClusterState,
    /// Shutdown signal shared with long-lived per-request tasks (the
    /// dashboard SSE loop), so graceful shutdown is not held open by a
    /// streaming response that never ends on its own.
    cancel: CancellationToken,
    /// Per-stream WHEP admission locks: the capacity check and the session
    /// creation it justifies must be one critical section, or two
    /// concurrent viewers can both pass a `sub_max = 1` check before either
    /// session exists in any snapshot.
    whep_locks: WhepAdmissionLocks,
    #[cfg(feature = "recorder")]
    file_storage: Option<opendal::Operator>,
}

#[derive(Clone, Default)]
struct WhepAdmissionLocks {
    entries: Arc<std::sync::Mutex<HashMap<String, WhepAdmissionEntry>>>,
}

struct WhepAdmissionEntry {
    lock: Arc<tokio::sync::Mutex<()>>,
    users: usize,
}

struct WhepAdmissionLease {
    locks: WhepAdmissionLocks,
    stream: String,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl WhepAdmissionLocks {
    fn lease(&self, stream: &str) -> WhepAdmissionLease {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries
            .entry(stream.to_string())
            .or_insert_with(|| WhepAdmissionEntry {
                lock: Arc::new(tokio::sync::Mutex::new(())),
                users: 0,
            });
        entry.users += 1;
        WhepAdmissionLease {
            locks: self.clone(),
            stream: stream.to_string(),
            lock: entry.lock.clone(),
        }
    }
}

impl Drop for WhepAdmissionLease {
    fn drop(&mut self) {
        let mut entries = self.locks.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(&self.stream) {
            entry.users -= 1;
            if entry.users == 0 {
                entries.remove(&self.stream);
            }
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_waiters_and_finished_requests_release_stream_locks() {
        let locks = WhepAdmissionLocks::default();
        let first = locks.lease("stream-1");
        let held = first.lock.clone().lock_owned().await;
        let second = locks.lease("stream-1");
        assert!(Arc::ptr_eq(&first.lock, &second.lock));
        assert_eq!(locks.entries.lock().unwrap()["stream-1"].users, 2);

        let waiter = tokio::spawn(async move {
            let lease = second;
            let _guard = lease.lock.clone().lock_owned().await;
        });
        tokio::task::yield_now().await;
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(locks.entries.lock().unwrap().len(), 1);
        assert_eq!(locks.entries.lock().unwrap()["stream-1"].users, 1);

        drop(held);
        drop(first);
        assert!(locks.entries.lock().unwrap().is_empty());

        for n in 0..100 {
            let lease = locks.lease(&format!("stream-{n}"));
            let _guard = lease.lock.clone().lock_owned().await;
            drop(_guard);
            drop(lease);
        }
        assert!(locks.entries.lock().unwrap().is_empty());
    }
}
