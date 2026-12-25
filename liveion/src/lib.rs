use std::{future::Future, sync::Arc};

#[cfg(feature = "net4mqtt")]
use std::time::Duration;

#[cfg(any(feature = "metrics", feature = "usage"))]
use axum::routing::get;
use axum::{Router, extract::Request, middleware, response::IntoResponse};
use http::{StatusCode, Uri};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tower_http::trace::TraceLayer;
use tracing::{Level, error, info_span};

use crate::config::Config;
use crate::route::{AppState, admin, info, session, whep, whip};
use auth::{AuthState, access::access_middleware, validate_middleware};
use error::AppError;

use stream::manager::Manager;

#[cfg(feature = "webui")]
#[derive(rust_embed::RustEmbed)]
#[folder = "../assets/liveion/"]
struct Assets;

pub mod config;

mod constant;
mod convert;
mod error;
mod event;
mod forward;
mod hook;
mod r#macro;
mod metrics;
#[cfg(any(
    test,
    feature = "source-rtsp",
    feature = "source-whep",
    feature = "target-whip",
    feature = "target-rtp",
    feature = "target-rtsp"
))]
mod reconnect;
mod result;
mod route;
#[cfg(any(feature = "rtsp", feature = "source-rtsp", feature = "source-sdp"))]
mod rtsp_codec;
#[cfg(feature = "rtsp")]
mod rtsp_server;
mod stream;
#[cfg(feature = "usage")]
mod usage;

#[cfg(feature = "recorder")]
pub mod recorder;

pub async fn serve<F>(cfg: Config, listener: TcpListener, signal: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let cancel = CancellationToken::new();
    let app_state = AppState {
        stream_manager: Arc::new(Manager::new(cfg.clone(), cancel.clone()).await),
        config: cfg.clone(),
    };

    #[cfg(feature = "recorder")]
    {
        crate::recorder::init(app_state.stream_manager.clone(), cfg.recorder.clone()).await;
    }

    // Hook init must precede source auto-start so streams created at
    // startup emit their StreamCreated hooks (the bus does not replay).
    crate::hook::init(
        &app_state.stream_manager,
        cfg.hooks.clone(),
        cfg.stream.clone(),
    );

    // Pre-register configured streams so they are listed even while idle.
    // Must run after hook/recorder init: their StreamCreated events fire here.
    app_state.stream_manager.provision_streams().await;

    #[cfg(feature = "source")]
    {
        let total: usize = cfg.stream.streams.values().map(|e| e.sources.len()).sum();
        if total > 0 {
            tracing::info!(
                "[Server] Auto-starting {} configured sources in the background",
                total
            );
            let stream_manager = app_state.stream_manager.clone();
            let stream_config = cfg.stream.clone();
            let startup_cancel = cancel.clone();
            tokio::spawn(async move {
                tokio::select! {
                    _ = startup_cancel.cancelled() => {}
                    result = stream_manager.auto_start_sources(&stream_config) => {
                        if let Err(e) = result {
                            tracing::error!("Failed to auto-start sources: {:?}", e);
                        }
                    }
                }
            });
        } else {
            tracing::info!("No sources configured for auto-start");
        }
    }

    // Static output targets (declarative cascade-push / RTP multicast
    // sender). Must run after provision_streams: the first attempt needs
    // the stream to exist.
    #[cfg(feature = "target")]
    app_state
        .stream_manager
        .target_manager
        .init_static(&app_state.stream_manager);
    let app = Router::new().merge(
        whip::route()
            .merge(whep::route())
            .merge(session::route())
            .merge(admin::route())
            .merge({
                #[cfg(feature = "usage")]
                {
                    Router::new().route("/api/usage", get(usage::index))
                }
                #[cfg(not(feature = "usage"))]
                {
                    Router::new()
                }
            })
            .merge(crate::route::stream::route())
            .merge(crate::route::recorder::route())
            .merge({
                #[cfg(feature = "target")]
                {
                    crate::route::target::route()
                }
                #[cfg(not(feature = "target"))]
                {
                    Router::new()
                }
            })
            .merge({
                #[cfg(feature = "source")]
                {
                    crate::route::source::route()
                }
                #[cfg(not(feature = "source"))]
                {
                    Router::new()
                }
            })
            .layer(middleware::from_fn(access_middleware))
            .layer(middleware::from_fn_with_state(
                AuthState::new(cfg.auth.secret, cfg.auth.tokens),
                validate_middleware,
            )),
    );

    let app = app
        .merge({
            #[cfg(feature = "metrics")]
            {
                Router::new().route(api::path::METRICS, get(metrics))
            }
            #[cfg(not(feature = "metrics"))]
            {
                Router::new()
            }
        })
        .merge(info::route())
        .with_state(app_state.clone())
        .layer(cfg.http.cors.layer())
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|request: &Request<_>| {
                    let span = info_span!(
                        "http_request",
                        uri = ?request.uri(),
                        method = ?request.method(),
                        span_id = tracing::field::Empty,
                    );
                    span.record(
                        "span_id",
                        span.id().unwrap_or(tracing::Id::from_u64(42)).into_u64(),
                    );
                    span
                })
                .on_response(tower_http::trace::DefaultOnResponse::new().level(Level::INFO))
                .on_failure(tower_http::trace::DefaultOnFailure::new().level(Level::INFO)),
        )
        .fallback(static_handler);

    #[cfg(feature = "net4mqtt")]
    {
        if let Some(mut c) = cfg.net4mqtt {
            c.validate();
            let stream_manager = app_state.stream_manager.clone();
            let cancel_net4mqtt = cancel.clone();
            std::thread::spawn(move || {
                let listen = cfg.http.listen.to_string();
                tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(async move {
                        loop {
                            if cancel_net4mqtt.is_cancelled() {
                                return;
                            }
                            let stream_manager = stream_manager.clone();
                            let (x_sender, x_receiver) =
                                tokio::sync::mpsc::channel::<(String, String, Vec<u8>)>(64);

                            let alias = c.alias.clone();
                            let stream_manager_notify = stream_manager.clone();
                            let x_sender_notify = x_sender.clone();

                            let notify_handle = tokio::spawn(async move {
                                let mut event_recv = stream_manager_notify.subscribe_event();
                                let mut stats_version =
                                    stream_manager_notify.subscribe_stats_version();
                                // Dedup on the exact serialized payload,
                                // which covers the stats too: the stats tick
                                // transmits only when something visible
                                // actually changed (same semantics as the
                                // SSE handler).
                                let mut last_payload: Option<Vec<u8>> = None;

                                async fn push_snapshot(
                                    stream_manager: &Manager,
                                    alias: &str,
                                    last_payload: &mut Option<Vec<u8>>,
                                    x_sender: &tokio::sync::mpsc::Sender<
                                        (String, String, Vec<u8>),
                                    >,
                                ) {
                                    let streams = stream_manager.snapshot(&[]).await;
                                    let Ok(data) = serde_json::to_vec(&streams) else {
                                        return;
                                    };
                                    if last_payload.as_ref() == Some(&data) {
                                        return;
                                    }
                                    // Record the payload only after a
                                    // successful enqueue: a dropped snapshot
                                    // must not suppress the retry of the same
                                    // state on a later event/tick.
                                    if let Err(e) = x_sender.try_send((
                                        alias.to_string(),
                                        "streams".to_string(),
                                        data.clone(),
                                    )) {
                                        tracing::warn!(
                                            alias,
                                            error = %e,
                                            "net4mqtt xdata channel full or closed"
                                        );
                                        return;
                                    }
                                    *last_payload = Some(data);
                                }

                                loop {
                                    tokio::select! {
                                        event = event_recv.recv() => {
                                            match event {
                                                Ok(_) => {}
                                                // Re-sync after dropped events; a
                                                // silently dead notifier is worse than
                                                // an extra snapshot.
                                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                            }
                                            // Debounce: wait a short interval and drain
                                            // additional events so rapid state changes
                                            // produce only one snapshot.
                                            let deadline =
                                                tokio::time::Instant::now() + Duration::from_millis(100);
                                            loop {
                                                tokio::select! {
                                                    event = event_recv.recv() => {
                                                        if matches!(event, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                                                            break;
                                                        }
                                                    }
                                                    _ = tokio::time::sleep_until(deadline) => break,
                                                }
                                            }
                                            push_snapshot(
                                                &stream_manager_notify,
                                                &alias,
                                                &mut last_payload,
                                                &x_sender_notify,
                                            )
                                            .await;
                                        }
                                        // Stats tick: live counters refresh
                                        // on the sampling cadence; the
                                        // payload dedup decides whether the
                                        // tick produced anything worth
                                        // sending.
                                        result = stats_version.changed() => {
                                            if result.is_err() {
                                                break;
                                            }
                                            push_snapshot(
                                                &stream_manager_notify,
                                                &alias,
                                                &mut last_payload,
                                                &x_sender_notify,
                                            )
                                            .await;
                                        }
                                    }
                                }
                            });

                            let alias = c.alias.clone();
                            tokio::select! {
                                _ = cancel_net4mqtt.cancelled() => {
                                    notify_handle.abort();
                                    tracing::info!("net4mqtt agent shutting down");
                                    return;
                                }
                                result = net4mqtt::proxy::agent(
                                    &c.mqtt_url,
                                    &listen,
                                    &alias,
                                    Some(net4mqtt::proxy::VDataConfig {
                                        online: Some(
                                            serde_json::json!({ "online": true })
                                                .to_string()
                                                .bytes()
                                                .collect(),
                                        ),
                                        offline: Some("{}".bytes().collect()),
                                        ..Default::default()
                                    }),
                                    Some(net4mqtt::proxy::XDataConfig {
                                        sender: None,
                                        receiver: Some(x_receiver),
                                    }),
                                ) => {
                                    notify_handle.abort();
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
                                    tracing::info!("net4mqtt agent shutting down");
                                    return;
                                }
                                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                            }
                        }
                    });
            });
        }
    }

    #[cfg(feature = "rtsp")]
    {
        if let Err(e) = rtsp_server::start_rtsp_server(
            app_state.stream_manager.clone(),
            cfg.rtsp.clone(),
            cancel.clone(),
        )
        .await
        {
            error!("RTSP server startup error: {e}");
        }
    }

    #[cfg(feature = "usage")]
    let usage_manager = app_state.stream_manager.clone();
    #[cfg(feature = "target")]
    let target_manager_ref = app_state.stream_manager.clone();
    #[cfg(feature = "cascade")]
    let cascade_manager_ref = app_state.stream_manager.clone();
    #[cfg(feature = "source")]
    let stream_manager = app_state.stream_manager.clone();

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            signal.await;
            tracing::info!("Shutdown signal received");
            #[cfg(feature = "usage")]
            if let Some(usage) = &usage_manager.usage {
                usage.shutdown().await;
            }
            #[cfg(feature = "target")]
            target_manager_ref.target_manager.shutdown().await;
            #[cfg(feature = "cascade")]
            cascade_manager_ref.cascade_manager.shutdown().await;
            cancel.cancel();

            #[cfg(feature = "source")]
            {
                tracing::info!("Stopping all sources...");
                if let Err(e) = stream_manager.source_manager.stop_all().await {
                    tracing::error!("Failed to stop sources: {}", e);
                }
            }
        })
        .await
        .unwrap_or_else(|e| error!("Application error: {e}"));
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

pub fn metrics_register() {
    #[cfg(feature = "metrics")]
    {
        metrics::REGISTRY
            .register(Box::new(metrics::STREAM.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::PUBLISH.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::SUBSCRIBE.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::REFORWARD.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::RTP_BYTES_TOTAL.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::RTCP_PACKETS_TOTAL.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::STREAM_RTP_BYTES_TOTAL.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::STREAM_SESSIONS.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::DATACHANNEL_MESSAGES_TOTAL.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::DATACHANNEL_BYTES_TOTAL.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::DATACHANNEL_DROPPED_TOTAL.clone()))
            .unwrap();
        metrics::REGISTRY
            .register(Box::new(metrics::STREAM_DATACHANNEL_BYTES_TOTAL.clone()))
            .unwrap();
    }
}

#[cfg(feature = "metrics")]
async fn metrics() -> String {
    metrics::ENCODER
        .encode_to_string(&metrics::REGISTRY.gather())
        .unwrap()
}
