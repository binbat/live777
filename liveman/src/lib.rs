use std::{collections::HashMap, future::Future, time::Duration};

use auth::{AuthState, access::access_middleware, validate_middleware};
use axum::{Router, extract::Request, middleware, response::IntoResponse, routing::post};
use http::{StatusCode, Uri};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;
use tracing::{error, info, info_span};

use crate::admin::{authorize, token};
use crate::cascade::CascadeCoordinator;
use crate::config::{Config, UpdateMode};
use crate::node::client::NodeClient;
use crate::node::{NodeKind, NodeRegistry, NodeSpec};
use crate::router::SessionRouter;
use crate::service::{cluster_state::ClusterState, database::DatabaseService};

#[cfg(feature = "webui")]
#[derive(rust_embed::RustEmbed)]
#[folder = "../assets/liveman/"]
struct Assets;

mod admin;
mod cascade;
pub mod config;
pub mod entity;
mod error;
pub mod migration;
mod node;
mod result;
mod route;
mod router;
pub mod service;
mod tick;
#[cfg(feature = "usage")]
pub mod usage;
mod utils;

pub async fn serve<F>(cfg: Config, listener: TcpListener, signal: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    info!("Server listening on {}", listener.local_addr().unwrap());

    let database_service = DatabaseService::new(&cfg.database)
        .await
        .expect("Failed to initialize database connection");

    #[cfg(feature = "recorder")]
    let file_storage = match storage::init_operator(&cfg.recorder.storage).await {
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
    };

    let client_req = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30));
    let client_probe = reqwest::Client::builder()
        .connect_timeout(Duration::from_millis(500))
        .timeout(Duration::from_millis(1000));
    let client_stream = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .tcp_keepalive(Duration::from_secs(30));

    #[cfg(feature = "net4mqtt")]
    let (client_req, client_probe, client_stream) = if let Some(proxy) =
        cfg.net4mqtt.clone().map(|c| {
            let target = reqwest::Url::parse(&format!("socks5h://{}", c.listen)).unwrap();
            reqwest::Proxy::custom(move |url| {
                url.host_str()
                    .is_some_and(|host| host.ends_with(c.domain.as_str()))
                    .then(|| target.clone())
            })
        }) {
        info!("net4mqtt proxy: {:?}", proxy);
        (
            client_req.proxy(proxy.clone()),
            client_probe.proxy(proxy.clone()),
            client_stream.proxy(proxy),
        )
    } else {
        (client_req, client_probe, client_stream)
    };

    let node_client = NodeClient::new(client_req.build().unwrap(), client_probe.build().unwrap())
        .with_stream_client(client_stream.build().unwrap());
    let nodes = NodeRegistry::new();
    let cluster = ClusterState::new(database_service.get_connection().clone());
    let cancel = CancellationToken::new();

    for v in cfg.nodes.clone() {
        nodes.upsert_node(
            v.alias.clone(),
            NodeSpec {
                token: v.token.clone(),
                kind: NodeKind::Static,
                url: v.url.clone(),
                mode: v.mode,
                pub_max: v.pub_max.or_else(|| cfg.node_pub_max(&v.alias)),
                sub_max: v.sub_max.or_else(|| cfg.node_sub_max(&v.alias)),
            },
        );
        if v.mode == UpdateMode::Sse {
            node::collector::spawn_sse_subscriber(
                v.alias,
                v.url,
                v.token,
                nodes.clone(),
                cancel.clone(),
            );
        }
    }
    sync_node_policies(&cluster, &nodes).await;

    node::collector::spawn_poll_loop(nodes.clone(), node_client.clone(), cancel.clone());
    node::collector::spawn_info_loop(nodes.clone(), node_client.clone(), cancel.clone());

    #[cfg(feature = "net4mqtt")]
    node::collector::spawn_net4mqtt_collectors(
        &cfg,
        cluster.clone(),
        nodes.clone(),
        cancel.clone(),
    );

    let cascade = CascadeCoordinator::new(
        cfg.clone(),
        nodes.clone(),
        node_client.clone(),
        cluster.clone(),
    );
    let router = SessionRouter::new(
        cfg.clone(),
        nodes.clone(),
        node_client.clone(),
        cluster.clone(),
        cascade.clone(),
    );

    #[cfg(feature = "usage")]
    let usage = usage::Meter::open(&cfg.usage, database_service.get_connection().clone())
        .await
        .expect("failed to open the usage journal");

    let app_state = AppState {
        #[cfg(feature = "usage")]
        usage,
        config: cfg.clone(),
        nodes,
        node_client,
        cascade: cascade.clone(),
        router: router.clone(),
        database: database_service,
        cluster: cluster.clone(),
        cancel: cancel.clone(),
        #[cfg(feature = "recorder")]
        file_storage,
    };

    router.spawn_maintenance_loops(cancel.clone());
    cascade.spawn_loops(cancel.clone());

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
        // Registered before CORS so preflight OPTIONS receives CORS headers.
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

    let recorder_leader_task = if cfg.auto_record.enabled || cfg.record_sync.enabled {
        let state = app_state.clone();
        let handle = tokio::spawn(crate::service::cluster_state::run_leader_lease_loop(
            app_state.cluster.clone(),
            app_state.cancel.clone(),
            crate::service::cluster_state::RECORDER_LEADER_ROLE,
            crate::service::cluster_state::LEADER_LEASE_TTL_MS,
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

pub(crate) async fn sync_node_policies(cluster: &ClusterState, nodes: &NodeRegistry) {
    match cluster.node_policies().await {
        Ok(policies) => nodes.apply_policies(
            policies
                .into_iter()
                .map(|(alias, (pub_max, sub_max))| (alias, node::NodePolicy { pub_max, sub_max }))
                .collect::<HashMap<_, _>>(),
        ),
        Err(error) => tracing::warn!(?error, "failed to sync node policies"),
    }
}

#[derive(Clone)]
struct AppState {
    #[cfg(feature = "usage")]
    usage: usage::Meter,
    config: Config,
    nodes: NodeRegistry,
    node_client: NodeClient,
    cascade: CascadeCoordinator,
    router: SessionRouter,
    database: DatabaseService,
    cluster: ClusterState,
    cancel: CancellationToken,
    #[cfg(feature = "recorder")]
    file_storage: Option<opendal::Operator>,
}
