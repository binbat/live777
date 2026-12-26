use std::collections::{BTreeSet, HashMap};
use std::convert::Infallible;
use std::time::Duration;

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    response::{
        Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use axum_extra::extract::Query;
use http::StatusCode;
use serde::Deserialize;
use tokio::io::AsyncBufReadExt;
use tokio::task::JoinSet;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::io::StreamReader;
use tracing::{trace, warn};

use api::response::Stream;

use crate::node::client::DeleteStreamOutcome;
use crate::{AppState, error::AppError, result::Result};

use super::proxy::QueryExtract;

const SSE_IDLE_INTERVAL: Duration = Duration::from_secs(3);

pub async fn index(
    State(state): State<AppState>,
    Query(query): Query<QueryExtract>,
) -> Result<Json<Vec<Stream>>> {
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    Ok(Json(state.nodes.merged_streams(&query.nodes)))
}

/// Browser-facing counterpart of liveion's `/api/sse/streams`: pushes the
/// merged cluster view to dashboards, coalescing mutations via `watch`.
pub async fn sse(
    State(state): State<AppState>,
    Query(query): Query<QueryExtract>,
) -> Result<Sse<impl tokio_stream::Stream<Item = std::result::Result<Event, Infallible>>>> {
    let (send, recv) = tokio::sync::mpsc::channel(16);
    let mut change_recv = state.nodes.change_subscribe();
    let cancel = state.cancel.clone();
    tokio::spawn(async move {
        let mut last_payload: Option<String> = None;

        async fn send_snapshot(
            state: &AppState,
            nodes: &[String],
            last_payload: &mut Option<String>,
            send: &tokio::sync::mpsc::Sender<Vec<Stream>>,
        ) -> bool {
            state.nodes.ensure_poll_fresh(&state.node_client).await;
            let streams = state.nodes.merged_streams(nodes);
            let Ok(payload) = serde_json::to_string(&streams) else {
                return true;
            };
            if last_payload.as_deref() == Some(payload.as_str()) {
                return true;
            }
            trace!("sse send merged snapshot with {} streams", streams.len());
            *last_payload = Some(payload);
            send.send(streams).await.is_ok()
        }

        if !send_snapshot(&state, &query.nodes, &mut last_payload, &send).await {
            return;
        }

        loop {
            tokio::select! {
                result = change_recv.changed() => {
                    if result.is_err() {
                        break;
                    }
                }
                _ = tokio::time::sleep(SSE_IDLE_INTERVAL) => {}
                _ = cancel.cancelled() => break,
            }
            if !send_snapshot(&state, &query.nodes, &mut last_payload, &send).await {
                break;
            }
        }
    });
    let stream =
        ReceiverStream::new(recv).map(|streams| Ok(Event::default().json_data(streams).unwrap()));
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

pub async fn show(
    State(state): State<AppState>,
    Path(stream_id): Path<String>,
) -> Result<Json<HashMap<String, Stream>>> {
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    Ok(Json(state.nodes.stream_by_node(&stream_id, &[])))
}

pub async fn create(
    State(state): State<AppState>,
    Path(stream_id): Path<String>,
    Query(query): Query<QueryExtract>,
) -> Result<Response<String>> {
    let target = state
        .router
        .select_create_stream_node(&stream_id, &query.nodes)
        .await?;
    state.node_client.create_stream(&target, &stream_id).await?;
    state.nodes.register_eager_stream(
        &target.alias,
        &stream_id,
        crate::node::EagerStreamKind::Create,
    );
    Ok(Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(String::new())?)
}

pub async fn destroy(
    State(state): State<AppState>,
    Path(stream_id): Path<String>,
) -> Result<Response<String>> {
    let previous_intents = state.cascade.intents_for_stream(&stream_id).await?;
    // Prevent the supervisor from recreating hops while node deletion is in
    // progress. Failed operations restore only intents whose source node was
    // not successfully deleted and whose destination node still exists.
    state.cascade.remove_all_for_stream(&stream_id).await?;
    let mut deleted_aliases = BTreeSet::new();
    let outcome = async {
        state.nodes.ensure_poll_fresh(&state.node_client).await;
        let mut aliases = BTreeSet::new();
        aliases.extend(state.nodes.known_stream_aliases(&stream_id));
        aliases.extend(state.cluster.session_nodes_for_stream(&stream_id).await?);
        for saved in &previous_intents {
            aliases.insert(saved.record.source_node.clone());
            aliases.insert(saved.record.destination_node.clone());
        }

        let mut conflict: Option<(StatusCode, String)> = None;
        let mut proxy_failed = false;
        for alias in aliases {
            let Some(node) = state.nodes.node(&alias) else {
                deleted_aliases.insert(alias.clone());
                state
                    .cluster
                    .remove_sessions_for_stream_on_node(&stream_id, &alias)
                    .await?;
                state.nodes.remove_stream(&alias, &stream_id);
                state
                    .nodes
                    .remove_pending_subs_for_node_stream(&alias, &stream_id);
                continue;
            };
            if !node.online {
                proxy_failed = true;
                continue;
            }
            match state.node_client.delete_stream(&node, &stream_id).await {
                Ok(DeleteStreamOutcome::Deleted) => {
                    deleted_aliases.insert(alias.clone());
                    state
                        .cluster
                        .remove_sessions_for_stream_on_node(&stream_id, &alias)
                        .await?;
                    state.nodes.remove_stream(&alias, &stream_id);
                    state
                        .nodes
                        .remove_pending_subs_for_node_stream(&alias, &stream_id);
                }
                Ok(DeleteStreamOutcome::Conflict(body)) => {
                    if conflict.is_none() {
                        conflict = Some((StatusCode::CONFLICT, body));
                    }
                }
                Err(error) => {
                    warn!(alias = %alias, stream = %stream_id, ?error, "failed to delete stream on node");
                    proxy_failed = true;
                }
            }
        }
        Ok::<_, AppError>((conflict, proxy_failed))
    }
    .await;

    let filter_restorable = |intents: Vec<crate::cascade::SavedCascadeIntent>| {
        intents
            .into_iter()
            .filter(|saved| {
                !deleted_aliases.contains(&saved.record.source_node)
                    && state.nodes.node(&saved.record.destination_node).is_some()
            })
            .collect()
    };

    let (conflict, proxy_failed) = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            let records = filter_restorable(previous_intents);
            if let Err(restore_err) = state.cascade.restore_intents(records).await {
                warn!(
                    ?restore_err,
                    stream = %stream_id,
                    "failed to restore cascade intents after stream destroy error"
                );
            }
            return Err(error);
        }
    };
    if conflict.is_some() || proxy_failed {
        let records = filter_restorable(previous_intents);
        state.cascade.restore_intents(records).await?;
    }

    if let Some((status, body)) = conflict {
        let message = if body.is_empty() {
            "stream is provisioned".to_string()
        } else {
            body
        };
        return Err(AppError::UpstreamError(status, message));
    }
    if proxy_failed {
        return Err(AppError::RequestProxyError);
    }

    Ok(Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(String::new())?)
}

#[derive(Deserialize, Default)]
pub struct CableMessageQuery {
    #[serde(default)]
    pub nodes: Vec<String>,
    pub session: Option<String>,
}

/// Forward cable message injection to the hosting node(s), matching
/// liveion's `POST /api/streams/{stream}/cables/{label}/messages`.
pub async fn cable_inject(
    State(state): State<AppState>,
    Path((stream, label)): Path<(String, String)>,
    Query(query): Query<CableMessageQuery>,
    body: std::result::Result<Json<api::request::CableMessageInject>, JsonRejection>,
) -> Result<Json<api::response::CableMessageInjected>> {
    let Json(body) = body.map_err(|rej| AppError::BadRequest(rej.body_text()))?;
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    state.router.validate_query_nodes(&query.nodes).await?;

    if let Some(session) = query.session.as_deref() {
        let session_path = api::path::session(&stream, session);
        let target =
            if let Some(route) = state.cluster.session_route_readonly(&session_path).await? {
                if !query.nodes.is_empty() && !query.nodes.contains(&route.node_alias) {
                    return Err(AppError::ResourceNotFound);
                }
                let node = state
                    .nodes
                    .node(&route.node_alias)
                    .ok_or(AppError::UnknownNode)?;
                if !node.online {
                    return Err(AppError::NodeUnhealthy);
                }
                node
            } else {
                state
                    .nodes
                    .stream_session_host(&stream, session, &query.nodes)
                    .ok_or(AppError::ResourceNotFound)?
            };
        return match state
            .node_client
            .cable_inject(&target, &stream, &label, Some(session), &body)
            .await?
        {
            Ok(injected) => Ok(Json(injected)),
            Err((StatusCode::NOT_FOUND, _)) => Err(AppError::ResourceNotFound),
            Err((status, msg)) => Err(AppError::UpstreamError(status, msg)),
        };
    }

    let mut hosts = state.nodes.stream_hosts(&stream);
    if !query.nodes.is_empty() {
        hosts.retain(|n| query.nodes.contains(&n.alias));
    }
    if hosts.is_empty() {
        return Err(AppError::ResourceNotFound);
    }

    let mut join_set = JoinSet::new();
    for node in hosts {
        let client = state.node_client.clone();
        let stream = stream.clone();
        let label = label.clone();
        let body = body.clone();
        join_set.spawn(async move {
            client
                .cable_inject(&node, &stream, &label, None, &body)
                .await
        });
    }

    let mut any_ok = false;
    let mut total_receivers = 0usize;
    let mut first_error: Option<AppError> = None;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok(Ok(Ok(injected))) => {
                any_ok = true;
                total_receivers += injected.receivers;
            }
            Ok(Ok(Err((StatusCode::NOT_FOUND, _)))) => {}
            Ok(Ok(Err((status, msg)))) => {
                first_error.get_or_insert(AppError::UpstreamError(status, msg));
            }
            Ok(Err(err)) => {
                first_error.get_or_insert(err);
            }
            Err(_) => {
                first_error.get_or_insert(AppError::RequestProxyError);
            }
        }
    }

    if any_ok {
        Ok(Json(api::response::CableMessageInjected {
            receivers: total_receivers,
        }))
    } else {
        Err(first_error.unwrap_or(AppError::ResourceNotFound))
    }
}

/// Merge upstream SSE cable message streams from the node(s) hosting `stream`,
/// matching liveion's `GET /api/streams/{stream}/cables/{label}/messages`.
pub async fn cable_messages(
    State(state): State<AppState>,
    Path((stream, label)): Path<(String, String)>,
    Query(query): Query<QueryExtract>,
) -> Result<Sse<impl tokio_stream::Stream<Item = std::result::Result<Event, Infallible>>>> {
    state.nodes.ensure_poll_fresh(&state.node_client).await;
    state.router.validate_query_nodes(&query.nodes).await?;

    let mut hosts = state.nodes.stream_hosts(&stream);
    if !query.nodes.is_empty() {
        hosts.retain(|n| query.nodes.contains(&n.alias));
    }
    if hosts.is_empty() {
        return Err(AppError::ResourceNotFound);
    }

    let mut join_set = JoinSet::new();
    for node in hosts {
        let client = state.node_client.clone();
        let stream = stream.clone();
        let label = label.clone();
        join_set.spawn(async move {
            let resp = client.cable_messages_sse(&node, &stream, &label).await;
            (node.alias, resp)
        });
    }

    let mut upstreams = Vec::new();
    let mut first_error: Option<AppError> = None;
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((alias, Ok(resp))) => {
                let status = resp.status();
                if status.is_success() {
                    upstreams.push(resp);
                } else if status == StatusCode::NOT_FOUND {
                    trace!(alias = %alias, stream = %stream, "upstream cable SSE returned 404");
                } else {
                    let body = resp.text().await.unwrap_or_default();
                    first_error.get_or_insert(AppError::UpstreamError(status, body));
                }
            }
            Ok((alias, Err(err))) => {
                warn!(alias = %alias, stream = %stream, ?err, "failed to open upstream cable SSE");
                first_error.get_or_insert(err);
            }
            Err(_) => {
                first_error.get_or_insert(AppError::RequestProxyError);
            }
        }
    }

    if upstreams.is_empty() {
        return Err(first_error.unwrap_or(AppError::ResourceNotFound));
    }

    let (tx, rx) = tokio::sync::mpsc::channel::<String>(64);
    let cancel = state.cancel.child_token();
    for resp in upstreams {
        let tx = tx.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let byte_stream = resp
                .bytes_stream()
                .map(|result| result.map_err(std::io::Error::other));
            let reader = StreamReader::new(byte_stream);
            let mut lines = reader.lines();
            let mut data_buf = String::new();
            loop {
                let line = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    res = lines.next_line() => match res {
                        Ok(Some(line)) => line,
                        Ok(None) | Err(_) => break,
                    },
                };
                if line.is_empty() {
                    if !data_buf.is_empty() {
                        let payload = std::mem::take(&mut data_buf);
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            res = tx.send(payload) => {
                                if res.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    continue;
                }
                if let Some(rest) = line.strip_prefix("data:") {
                    if !data_buf.is_empty() {
                        data_buf.push('\n');
                    }
                    data_buf.push_str(rest.strip_prefix(' ').unwrap_or(rest));
                }
            }
            if !data_buf.is_empty() && !cancel.is_cancelled() {
                let _ = tx.send(data_buf).await;
            }
        });
    }
    drop(tx);

    // Dropping the response stream cancels idle upstream readers.
    let cancel_guard = cancel.clone().drop_guard();
    let sse = ReceiverStream::new(rx).map(move |data| {
        let _ = &cancel_guard;
        Ok(Event::default().data(data))
    });
    Ok(Sse::new(sse).keep_alive(KeepAlive::default()))
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::node::{NodeKind, NodeRegistry, NodeSpec, client::NodeClient};
    use crate::service::{cluster_state::ClusterState, database::DatabaseService};

    fn test_node(url: String) -> NodeSpec {
        NodeSpec {
            token: "node-token".into(),
            kind: NodeKind::Static,
            url,
            mode: crate::config::UpdateMode::Sse,
            pub_max: None,
            sub_max: None,
        }
    }

    async fn test_state(
        nodes: NodeRegistry,
        cluster: ClusterState,
        database: DatabaseService,
    ) -> AppState {
        let mut config = crate::config::Config::default();
        config.database.url = "sqlite::memory:".into();
        let node_client = NodeClient::new(reqwest::Client::new(), reqwest::Client::new());
        let cascade = crate::cascade::CascadeCoordinator::new(
            config.clone(),
            nodes.clone(),
            node_client.clone(),
            cluster.clone(),
        );
        let router = crate::router::SessionRouter::new(
            config.clone(),
            nodes.clone(),
            node_client.clone(),
            cluster.clone(),
            cascade.clone(),
        );
        #[cfg(feature = "usage")]
        let usage = crate::usage::Meter::open(&config.usage, database.connection.clone())
            .await
            .unwrap();
        AppState {
            #[cfg(feature = "usage")]
            usage,
            config,
            nodes,
            node_client,
            cascade,
            router,
            database,
            cluster,
            cancel: tokio_util::sync::CancellationToken::new(),
            #[cfg(feature = "recorder")]
            file_storage: None,
        }
    }

    #[tokio::test]
    async fn cable_messages_drop_cancels_idle_upstreams() {
        use std::convert::Infallible;
        use std::pin::Pin;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use std::task::{Context, Poll};

        use axum::body::{Body, Bytes};
        use tokio_stream::Stream as TokioStream;

        struct IdleUpstream {
            open: Arc<AtomicUsize>,
        }

        impl TokioStream for IdleUpstream {
            type Item = std::result::Result<Bytes, Infallible>;

            fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Pending
            }
        }

        impl Drop for IdleUpstream {
            fn drop(&mut self) {
                self.open.fetch_sub(1, Ordering::SeqCst);
            }
        }

        let open = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            api::path::route::STREAM_CABLE_MESSAGES,
            axum::routing::get({
                let open = open.clone();
                move || {
                    let open = open.clone();
                    async move {
                        open.fetch_add(1, Ordering::SeqCst);
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(http::header::CONTENT_TYPE, "text/event-stream")
                            .body(Body::from_stream(IdleUpstream { open }))
                            .unwrap()
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let nodes = NodeRegistry::new();
        nodes.upsert_node("a".into(), test_node(format!("http://{addr}")));
        nodes.set_online("a", true, None);
        nodes
            .apply_snapshot(
                "a",
                vec![Stream {
                    id: "room".into(),
                    created_at: 1,
                    publish: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![],
                    },
                    subscribe: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![],
                    },
                    codecs: vec![],
                    provisioned: false,
                    on_demand: false,
                    stats: Default::default(),
                    stats_scope: Default::default(),
                    cables: vec![],
                }],
            )
            .unwrap();
        let db_cfg = crate::config::Database {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            ..Default::default()
        };
        let database = DatabaseService::new(&db_cfg).await.unwrap();
        let cluster = ClusterState::new(database.connection.clone());
        let state = test_state(nodes, cluster, database).await;

        let response = cable_messages(
            State(state),
            Path(("room".into(), "events".into())),
            Query(QueryExtract { nodes: vec![] }),
        )
        .await
        .unwrap();
        assert_eq!(open.load(Ordering::SeqCst), 1);

        drop(response);
        tokio::time::timeout(Duration::from_secs(2), async {
            while open.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn destroy_restores_intents_on_conflict_and_removes_snapshot_hosts() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let prov_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let prov_addr = prov_listener.local_addr().unwrap();
        let prov_server = tokio::spawn(async move {
            axum::serve(
                prov_listener,
                axum::Router::new().route(
                    "/api/streams/room",
                    axum::routing::delete(|| async {
                        (StatusCode::CONFLICT, "stream is provisioned")
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let eager_deleted = Arc::new(AtomicUsize::new(0));
        let eager_deleted_handler = eager_deleted.clone();
        let eager_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let eager_addr = eager_listener.local_addr().unwrap();
        let eager_server = tokio::spawn(async move {
            axum::serve(
                eager_listener,
                axum::Router::new().route(
                    "/api/streams/room",
                    axum::routing::delete(move || {
                        let deleted = eager_deleted_handler.clone();
                        async move {
                            deleted.fetch_add(1, Ordering::SeqCst);
                            StatusCode::NO_CONTENT
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let db_cfg = crate::config::Database {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            ..Default::default()
        };
        let database = DatabaseService::new(&db_cfg).await.unwrap();
        let cluster = ClusterState::new(database.connection.clone());
        cluster
            .put_session("/session/room/p1", "prov", "room")
            .await
            .unwrap();
        cluster
            .put_session("/session/room/e1", "eager", "room")
            .await
            .unwrap();
        cluster
            .put_session("/session/room/o1", "offline", "room")
            .await
            .unwrap();

        let nodes = NodeRegistry::new();
        for (alias, url, online) in [
            ("prov", format!("http://{prov_addr}"), true),
            ("eager", format!("http://{eager_addr}"), true),
            ("offline", "http://127.0.0.1:9".into(), false),
        ] {
            nodes.upsert_node(alias.into(), test_node(url));
            nodes.set_online(alias, online, None);
        }
        let room = Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: vec![],
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: vec![],
            },
            codecs: vec![],
            provisioned: true,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        };
        nodes.apply_snapshot("prov", vec![room.clone()]).unwrap();
        nodes.apply_snapshot("eager", vec![room.clone()]).unwrap();
        nodes.apply_snapshot("offline", vec![room]).unwrap();
        nodes.register_eager_stream("eager", "room", crate::node::EagerStreamKind::Whep);
        nodes.register_pending_sub("/session/room/p1".into(), "prov", "room");
        nodes.register_pending_sub("/session/room/e1".into(), "eager", "room");

        let state = test_state(nodes.clone(), cluster.clone(), database).await;
        state
            .cascade
            .put_explicit_intent("room".into(), "prov".into(), "eager".into(), Some(false))
            .await
            .unwrap();
        let err = destroy(State(state), Path("room".into()))
            .await
            .unwrap_err();
        prov_server.abort();
        eager_server.abort();

        assert!(matches!(
            err,
            AppError::UpstreamError(StatusCode::CONFLICT, _)
        ));
        assert_eq!(eager_deleted.load(Ordering::SeqCst), 1);
        assert_eq!(
            cluster
                .session_node_readonly("/session/room/p1")
                .await
                .unwrap()
                .as_deref(),
            Some("prov")
        );
        assert_eq!(nodes.pending_sub_count("prov", "room"), 1);
        assert!(
            cluster
                .session_node_readonly("/session/room/e1")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            cluster
                .session_node_readonly("/session/room/o1")
                .await
                .unwrap()
                .as_deref(),
            Some("offline")
        );
        assert!(
            cluster
                .cascade_intent("room", "eager")
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(nodes.pending_sub_count("eager", "room"), 0);
        let hosts: Vec<String> = nodes
            .stream_hosts("room")
            .into_iter()
            .map(|h| h.alias)
            .collect();
        assert_eq!(hosts, vec!["prov"]);
    }

    #[tokio::test]
    async fn destroy_offline_node_returns_error_and_preserves_retry_state() {
        let db_cfg = crate::config::Database {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            ..Default::default()
        };
        let database = DatabaseService::new(&db_cfg).await.unwrap();
        let cluster = ClusterState::new(database.connection.clone());
        cluster
            .put_session("/session/room/o1", "offline", "room")
            .await
            .unwrap();

        let nodes = NodeRegistry::new();
        nodes.upsert_node("offline".into(), test_node("http://127.0.0.1:9".into()));
        nodes.set_online("offline", false, None);
        nodes
            .apply_snapshot(
                "offline",
                vec![Stream {
                    id: "room".into(),
                    created_at: 1,
                    publish: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![],
                    },
                    subscribe: api::response::PubSub {
                        leave_at: 0,
                        sessions: vec![],
                    },
                    codecs: vec![],
                    provisioned: false,
                    on_demand: false,
                    stats: Default::default(),
                    stats_scope: Default::default(),
                    cables: vec![],
                }],
            )
            .unwrap();
        nodes.register_pending_sub("/session/room/o1".into(), "offline", "room");

        let state = test_state(nodes.clone(), cluster.clone(), database).await;
        let err = destroy(State(state), Path("room".into()))
            .await
            .unwrap_err();

        assert!(matches!(err, AppError::RequestProxyError));
        assert_eq!(
            cluster
                .session_node_readonly("/session/room/o1")
                .await
                .unwrap()
                .as_deref(),
            Some("offline")
        );
        assert_eq!(nodes.pending_sub_count("offline", "room"), 1);
        nodes.set_online("offline", true, None);
        let hosts: Vec<String> = nodes
            .stream_hosts("room")
            .into_iter()
            .map(|node| node.alias)
            .collect();
        assert_eq!(hosts, vec!["offline"]);
    }

    #[tokio::test]
    async fn destroy_offline_snapshot_without_session_routes_and_deleted_source_drops_zombie_intent()
     {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let edge_deleted = Arc::new(AtomicUsize::new(0));
        let edge_deleted_handler = edge_deleted.clone();
        let edge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let edge_addr = edge_listener.local_addr().unwrap();
        let edge_server = tokio::spawn(async move {
            axum::serve(
                edge_listener,
                axum::Router::new().route(
                    "/api/streams/{stream}",
                    axum::routing::delete(move || {
                        let count = edge_deleted_handler.clone();
                        async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            StatusCode::NO_CONTENT
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let db_cfg = crate::config::Database {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            ..Default::default()
        };
        let database = DatabaseService::new(&db_cfg).await.unwrap();
        let cluster = ClusterState::new(database.connection.clone());

        let nodes = NodeRegistry::new();
        nodes.upsert_node("edge".into(), test_node(format!("http://{edge_addr}")));
        nodes.set_online("edge", true, None);
        nodes.upsert_node("offline".into(), test_node("http://127.0.0.1:9".into()));
        nodes.set_online("offline", true, None);

        let room = Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: vec![],
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: vec![],
            },
            codecs: vec![],
            provisioned: false,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        };
        // Neither node has any row in `liveman_session_routes`.
        nodes.apply_snapshot("edge", vec![room.clone()]).unwrap();
        nodes.apply_snapshot("offline", vec![room]).unwrap();

        let state = test_state(nodes.clone(), cluster.clone(), database).await;
        state
            .cascade
            .put_explicit_intent("room".into(), "edge".into(), "offline".into(), Some(true))
            .await
            .unwrap();
        nodes.set_online("offline", false, None);

        let err = destroy(State(state.clone()), Path("room".into()))
            .await
            .unwrap_err();
        edge_server.abort();

        assert!(matches!(err, AppError::RequestProxyError));
        assert_eq!(edge_deleted.load(Ordering::SeqCst), 1);
        assert_eq!(nodes.known_stream_aliases("room"), vec!["offline"]);
        // Source node succeeded with 204, so the recording-required intent must
        // NOT be restored as a zombie cascade.
        assert!(
            cluster
                .cascade_intent("room", "offline")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            state
                .cascade
                .intents_for_stream("room")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn create_enforces_query_node_errors_online_capacity_and_eager_duplicates() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let created = Arc::new(AtomicUsize::new(0));
        let created_handler = created.clone();
        let online_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let online_addr = online_listener.local_addr().unwrap();
        let online_server = tokio::spawn(async move {
            axum::serve(
                online_listener,
                axum::Router::new().route(
                    "/api/streams/{stream}",
                    axum::routing::post(move || {
                        let count = created_handler.clone();
                        async move {
                            count.fetch_add(1, Ordering::SeqCst);
                            StatusCode::NO_CONTENT
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let db_cfg = crate::config::Database {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            ..Default::default()
        };
        let database = DatabaseService::new(&db_cfg).await.unwrap();
        let cluster = ClusterState::new(database.connection.clone());
        let nodes = NodeRegistry::new();
        nodes.upsert_node("a-offline".into(), test_node("http://127.0.0.1:9".into()));
        nodes.set_online("a-offline", false, None);
        nodes.upsert_node(
            "b-online".into(),
            test_node(format!("http://{online_addr}")),
        );
        nodes.set_online("b-online", true, None);
        let state = test_state(nodes, cluster.clone(), database).await;

        let unknown = create(
            State(state.clone()),
            Path("room".into()),
            Query(QueryExtract {
                nodes: vec!["ghost".into()],
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(unknown, AppError::UnknownNode));

        let offline = create(
            State(state.clone()),
            Path("room".into()),
            Query(QueryExtract {
                nodes: vec!["a-offline".into()],
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(offline, AppError::NodeUnhealthy));

        let mixed = create(
            State(state.clone()),
            Path("room".into()),
            Query(QueryExtract {
                nodes: vec!["a-offline".into(), "b-online".into()],
            }),
        )
        .await
        .unwrap();
        assert_eq!(mixed.status(), StatusCode::NO_CONTENT);
        assert_eq!(created.load(Ordering::SeqCst), 1);

        let duplicate = create(
            State(state.clone()),
            Path("room".into()),
            Query(QueryExtract {
                nodes: vec!["b-online".into()],
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(duplicate, AppError::ResourceAlreadyExists));

        cluster
            .set_node_policy("b-online", Some(0), Some(0))
            .await
            .unwrap();
        let drained_pinned = create(
            State(state.clone()),
            Path("room-2".into()),
            Query(QueryExtract {
                nodes: vec!["b-online".into()],
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(drained_pinned, AppError::NoAvailableNode));

        let drained_unpinned = create(
            State(state),
            Path("room-2".into()),
            Query(QueryExtract { nodes: vec![] }),
        )
        .await
        .unwrap_err();
        assert!(matches!(drained_unpinned, AppError::NoAvailableNode));
        assert_eq!(created.load(Ordering::SeqCst), 1);

        online_server.abort();
    }
}
