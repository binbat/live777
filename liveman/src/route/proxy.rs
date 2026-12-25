use axum::{
    Router,
    extract::{Path, Request, State},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
// https://docs.rs/axum/latest/axum/extract/struct.Query.html
// For handling multiple values for the same query parameter, in a ?foo=1&foo=2&foo=3 fashion, use axum_extra::extract::Query instead.
use axum_extra::extract::Query;
use http::{HeaderValue, Uri, header};
use serde::{Deserialize, Serialize};
use tracing::{Span, debug, error};

use api::response::Stream;
use iceserver::{cloudflare, coturn, format_iceserver, link_header};

use crate::route::cascade;
use crate::route::node;
use crate::route::recorder;
use crate::route::source;
use crate::route::storage;
use crate::route::stream;
use crate::store::Server;
use crate::{AppState, error::AppError, result::Result};

#[derive(Serialize, Deserialize, Clone)]
pub struct QueryExtract {
    #[serde(default)]
    pub nodes: Vec<String>,
}

pub fn route() -> Router<AppState> {
    Router::new()
        .route(&api::path::whip("{stream}"), post(whip))
        .route(&api::path::whep("{stream}"), post(whep))
        .route(
            &api::path::session("{stream}", "{session}"),
            post(session).patch(session).delete(session),
        )
        .route(
            &api::path::session_layer("{stream}", "{session}"),
            get(session_layer).post(session_layer).delete(session_layer),
        )
        .route(
            &api::path::whip_with_node("{stream}", "{alias}"),
            post(api_whip),
        )
        .route(
            &api::path::whep_with_node("{stream}", "{alias}"),
            post(api_whep),
        )
        .route("/api/nodes/", get(node::index))
        .route("/api/cluster-state", get(node::cluster_state))
        .route("/api/nodes/{alias}/state", put(node::update_state))
        .route("/api/streams/", get(stream::index))
        .route("/api/streams/{stream}", get(stream::show))
        .route("/api/streams/{stream}", post(stream::create))
        .route("/api/streams/{stream}", delete(stream::destroy))
        .route(api::path::streams_sse(), get(stream::sse))
        .merge(recorder::route())
        .merge(source::route())
        .merge(storage::route())
}

async fn api_whip(
    State(mut state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    mut req: Request,
) -> Result<Response> {
    let uri = format!("/whip/{stream}");
    *req.uri_mut() =
        Uri::try_from(uri).map_err(|_| AppError::BadRequest("invalid stream".to_string()))?;

    let server = pinned_server(&mut state, &alias).await?;
    let res = request_proxy(state.clone(), req, &server).await?;
    finish_proxy_session(&state, res, &stream, &server, "WHIP").await
}

async fn api_whep(
    State(mut state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    mut req: Request,
) -> Result<Response> {
    let uri = format!("/whep/{stream}");
    *req.uri_mut() =
        Uri::try_from(uri).map_err(|_| AppError::BadRequest("invalid stream".to_string()))?;

    let server = pinned_server(&mut state, &alias).await?;
    let res = request_proxy(state.clone(), req, &server).await?;
    finish_proxy_session(&state, res, &stream, &server, "WHEP").await
}

async fn pinned_server(state: &mut AppState, alias: &str) -> Result<Server> {
    state.storage.nodes().await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        let nodes = state.storage.get_map_nodes();
        let node = nodes.get(alias).ok_or(AppError::UnknownNode)?;
        if node.online {
            return Ok((alias.to_string(), node.clone()).into());
        }
        if node.mode != crate::config::UpdateMode::Sse || tokio::time::Instant::now() >= deadline {
            return Err(AppError::NodeUnhealthy);
        }
        // SSE-mode nodes start offline and flip online as soon as their
        // initial stream subscription is established. Preserve strict
        // health routing while avoiding a startup race for the first pinned
        // request after liveman itself has begun accepting requests.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn rollback_upstream_session(state: &AppState, location: &str, server: &Server) {
    let request = Request::builder()
        .method(http::Method::DELETE)
        .uri(location)
        .body(axum::body::Body::empty());
    if let Ok(request) = request {
        match request_proxy(state.clone(), request, server).await {
            Ok(response)
                if response.status().is_success()
                    || response.status() == http::StatusCode::NOT_FOUND => {}
            Ok(response) => error!(
                session = location,
                status = %response.status(),
                "could not roll back unrouted media session"
            ),
            Err(rollback_error) => error!(
                session = location,
                ?rollback_error,
                "could not roll back unrouted media session"
            ),
        }
    }
}

async fn finish_proxy_session(
    state: &AppState,
    mut res: Response,
    stream: &str,
    server: &Server,
    op: &str,
) -> Result<Response> {
    if !res.status().is_success() {
        error!("{op} Error: {:?}", res);
        return Ok(res);
    }
    let public_prefix = state.config.http.public_path_prefix();
    let location = session_location_of(&mut res, &public_prefix, op);
    rewrite_whep_layer_links(res.headers_mut(), &public_prefix);
    record_session_location(state, location.clone(), stream, &server.alias, op).await?;
    if let Err(error) = extra_ice(res.headers_mut(), state.config.extra_ice.clone()).await {
        if let Some(location) = location.as_deref() {
            let _ = state.cluster.remove_session(location).await;
            let _ = state.storage.session_remove(location).await;
            rollback_upstream_session(state, location, server).await;
        }
        return Err(error);
    }
    Ok(res)
}

/// Eagerly record the stream -> node and shared session -> node mappings from
/// a proxied WHIP/WHEP response, so cross-replica session routing (trickle
/// PATCH, DELETE) and capacity accounting work before the next node snapshot
/// (SSE or poll) arrives. `location` is the canonical session path extracted
/// by the caller (`Response<Body>` is not `Sync`, so it must not cross an
/// `.await`).
async fn record_session_location(
    state: &AppState,
    location: Option<String>,
    stream: &str,
    alias: &str,
    op: &str,
) -> Result<()> {
    let Some(location) = location else {
        error!("{op} Error: Location not found");
        return Err(AppError::RequestProxyError);
    };
    let registration: Result<()> = async {
        state.cluster.put_session(&location, alias, stream).await?;
        state
            .storage
            .stream_put(stream.to_string(), alias.to_string())
            .await?;
        Ok(())
    }
    .await;
    if let Err(error) = registration {
        let _ = state.cluster.remove_session(&location).await;
        let _ = state.storage.session_remove(&location).await;
        // The media node already created this session. If the shared route
        // cannot be persisted, no replica can route a later DELETE to it.
        // Tear it down through the same authenticated node proxy now.
        if let Ok(server) = state.storage.server_by_alias(alias) {
            rollback_upstream_session(state, &location, &server).await;
        }
        return Err(error);
    }
    // Overlay the session on capacity accounting until the next snapshot
    // makes it authoritative (publishers don't consume subscriber capacity).
    if op == "WHEP" {
        state
            .storage
            .pending_sub_add(location, alias.to_string(), stream.to_string());
    }
    Ok(())
}

/// Extract the canonical session path (`/session/{stream}/{session}`) from a
/// proxied response's `Location` header and rewrite the client-facing header
/// to preserve any `http.public` mount path prefix (e.g. `/liveman`).
fn session_location_of(res: &mut Response, public_prefix: &str, op: &str) -> Option<String> {
    if !res.status().is_success() {
        error!("{op} Error: {:?}", res);
        return None;
    }
    let location = res
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())?;
    let uri = Uri::try_from(location).ok()?;
    let session_path = uri.path().to_string();
    let raw_path_and_query = uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or_else(|| uri.path());
    let advertised = advertised_session_location(public_prefix, raw_path_and_query);
    let advertised = HeaderValue::from_str(&advertised).ok()?;
    res.headers_mut().insert(header::LOCATION, advertised);
    Some(session_path)
}

fn advertised_session_location(public_prefix: &str, session_path: &str) -> String {
    let prefix = public_prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return session_path.to_string();
    }
    format!("{prefix}/{}", session_path.trim_start_matches('/'))
}

const WHEP_LAYER_REL: &str = "urn:ietf:params:whep:ext:core:layer";

fn rewrite_whep_layer_links(headers: &mut http::HeaderMap, public_prefix: &str) {
    let prefix = public_prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return;
    }
    let existing: Vec<HeaderValue> = headers.get_all(header::LINK).iter().cloned().collect();
    let has_layer_link = existing.iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|text| text.contains(WHEP_LAYER_REL))
    });
    if !has_layer_link {
        return;
    }
    let already_prefixed = format!("{prefix}/");
    headers.remove(header::LINK);
    for value in existing {
        let rewritten = value
            .to_str()
            .ok()
            .filter(|text| text.contains(WHEP_LAYER_REL))
            .and_then(|text| {
                let trimmed = text.trim_start();
                let (uri_part, rest) = trimmed.strip_prefix('<')?.split_once('>')?;
                if !uri_part.starts_with('/') || uri_part.starts_with(&already_prefixed) {
                    return None;
                }
                let updated = format!(
                    "<{}>{}",
                    advertised_session_location(prefix, uri_part),
                    rest
                );
                HeaderValue::from_str(&updated).ok()
            });
        headers.append(header::LINK, rewritten.unwrap_or(value));
    }
}

fn is_ice_server_link(value: &HeaderValue) -> bool {
    let Ok(text) = value.to_str() else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    lower.contains("rel=\"ice-server\"") || lower.contains("rel=ice-server")
}

async fn extra_ice(
    headers: &mut reqwest::header::HeaderMap,
    cfg: crate::config::ExtraIce,
) -> Result<()> {
    if cfg.override_upstream_ice_servers {
        let preserved: Vec<HeaderValue> = headers
            .get_all(header::LINK)
            .iter()
            .filter(|value| !is_ice_server_link(value))
            .cloned()
            .collect();
        headers.remove(header::LINK);
        for value in preserved {
            headers.append(header::LINK, value);
        }
    }

    if !cfg.ice_servers.is_empty() {
        for link in link_header(cfg.ice_servers) {
            headers.append(header::LINK, HeaderValue::from_str(&link)?);
        }
    }

    if let Some(cfg) = cfg.coturn {
        let (username, password) = coturn::generate_credentials(
            cfg.secret,
            coturn::generate_expiry_timestamp(cfg.ttl),
            None,
        );
        let coturn_ice_server = format_iceserver(cfg.urls, username, password);
        debug!("coturn ice server: {:?}", coturn_ice_server);

        for link in link_header(vec![coturn_ice_server]) {
            headers.append(header::LINK, HeaderValue::from_str(&link)?);
        }
    }

    if let Some(cfg) = cfg.cloudflare {
        let cloudflare_ice_servers =
            cloudflare::request_iceserver(cfg.key_id, cfg.api_token, cfg.ttl).await?;
        debug!("cloudflare ice server {:?}", cloudflare_ice_servers);

        for link in link_header(cloudflare_ice_servers) {
            headers.append(header::LINK, HeaderValue::from_str(&link)?);
        }
    }

    Ok(())
}

async fn validate_query_nodes(state: &mut AppState, requested: &[String]) -> Result<()> {
    if requested.is_empty() {
        return Ok(());
    }
    state.storage.nodes().await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        let all_nodes = state.storage.get_map_nodes();
        let matched = requested
            .iter()
            .filter_map(|alias| all_nodes.get(alias))
            .collect::<Vec<_>>();
        if matched.is_empty() {
            return Err(AppError::UnknownNode);
        }
        if matched.iter().any(|node| node.online) {
            return Ok(());
        }
        let has_sse = matched
            .iter()
            .any(|node| node.mode == crate::config::UpdateMode::Sse);
        if !has_sse || tokio::time::Instant::now() >= deadline {
            return Err(AppError::NodeUnhealthy);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

async fn whip(
    State(mut state): State<AppState>,
    Path(stream): Path<String>,
    Query(query_extract): Query<QueryExtract>,
    req: Request,
) -> Result<Response> {
    validate_query_nodes(&mut state, &query_extract.nodes).await?;
    let mut stream_nodes = state.storage.stream_get(stream.clone()).await?;
    state
        .storage
        .retain_active_or_provisioned_hosts(&mut stream_nodes, &stream);
    debug!(nodes = stream_nodes.len(), "stream routing candidates");
    if !query_extract.nodes.is_empty() {
        stream_nodes.retain(|node| query_extract.nodes.contains(&node.alias));
        state.storage.filter_online(&mut stream_nodes);
    } else {
        crate::sync_node_policies(&state.cluster, &state.storage).await;
        state.storage.filter_accepting(&mut stream_nodes);
    }
    let target = match stream_nodes.is_empty() {
        true => {
            let mut nodes = state.storage.nodes().await;
            debug!(nodes = nodes.len(), "available routing candidates");
            if !query_extract.nodes.is_empty() {
                nodes.retain(|x| query_extract.nodes.contains(&x.alias));
            } else {
                state.storage.filter_accepting(&mut nodes);
            }
            maximum_idle_node(state.clone(), nodes, stream.clone(), true).await
        }
        false => stream_nodes.first().cloned(),
    };

    match target {
        Some(server) => {
            let res = request_proxy(state.clone(), req, &server).await?;
            finish_proxy_session(&state, res, &stream, &server, "WHIP").await
        }
        None => Err(AppError::NoAvailableNode),
    }
}

async fn whep(
    State(mut state): State<AppState>,
    Path(stream): Path<String>,
    Query(query_extract): Query<QueryExtract>,
    req: Request,
) -> Result<Response> {
    validate_query_nodes(&mut state, &query_extract.nodes).await?;
    // Serialize admission per stream: the capacity check below and the
    // session creation it justifies must be atomic, or two concurrent
    // viewers both pass a sub_max = 1 check before either session exists.
    let admission_lease = state.whep_locks.lease(&stream);
    let _admission = admission_lease.lock.clone().lock_owned().await;
    let mut servers = state.storage.stream_get(stream.clone()).await?;
    if !query_extract.nodes.is_empty() {
        servers.retain(|x| query_extract.nodes.contains(&x.alias));
    }
    if servers.is_empty() {
        debug!("whep servers is empty");
        return Err(AppError::ResourceNotFound);
    }
    let maximum_idle_node =
        maximum_idle_node(state.clone(), servers.clone(), stream.clone(), false).await;

    let target = match maximum_idle_node {
        Some(server) => Some(server),
        None if !query_extract.nodes.is_empty() => return Err(AppError::NoAvailableNode),
        None => {
            match cascade::cascade_new_node(state.clone(), servers.clone(), stream.clone()).await {
                Ok(server) => Some(server),
                Err(e) => return Err(e),
            }
        }
    };

    match target {
        Some(server) => {
            debug!("{:?}", server);
            let res = request_proxy(state.clone(), req, &server).await?;
            finish_proxy_session(&state, res, &stream, &server, "WHEP").await
        }
        None => Err(AppError::NoAvailableNode),
    }
}

async fn session(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    session_inner(state, stream, session, req, true).await
}

async fn session_layer(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    session_inner(state, stream, session, req, false).await
}

async fn session_inner(
    state: AppState,
    stream: String,
    session: String,
    req: Request,
    allow_session_delete: bool,
) -> Result<Response> {
    let session_path = api::path::session(&stream, &session);
    let is_session_delete = allow_session_delete && req.method() == http::Method::DELETE;
    // Replicated cluster state is authoritative in HA mode. A process-local
    // storage snapshot can outlive a DELETE handled by another replica and
    // must never resurrect that route.
    let route = if is_session_delete {
        state.cluster.session_node_readonly(&session_path).await?
    } else {
        state.cluster.session_node(&session_path).await?
    };
    let server = match route {
        Some(alias) => Some(
            state
                .storage
                .server_by_alias(&alias)
                .map_err(|_| AppError::UnknownNode)?,
        ),
        None => None,
    };
    match server {
        Some(server) => {
            let res = request_proxy(state.clone(), req, &server).await?;
            // A deleted session leaves the routing table immediately; the
            // node snapshot (SSE or poll) only converges later.
            if should_remove_session_route(is_session_delete, res.status()) {
                state.cluster.remove_session(&session_path).await?;
                if let Err(error) = state.storage.session_remove(&session_path).await {
                    tracing::debug!(
                        ?error,
                        session_path,
                        "local session snapshot was already absent after cluster delete"
                    );
                }
            }
            Ok(res)
        }
        None => Err(AppError::ResourceNotFound),
    }
}

fn should_remove_session_route(is_delete: bool, status: http::StatusCode) -> bool {
    is_delete && (status.is_success() || status == http::StatusCode::NOT_FOUND)
}

pub(crate) async fn request_proxy(
    state: AppState,
    mut req: Request,
    target: &Server,
) -> Result<Response> {
    Span::current().record("target_addr", target.url.clone());
    retarget_request(&mut req, target)?;

    let (headers, body) = req.into_parts();
    use http_body_util::BodyExt;
    let body = body
        .collect()
        .await
        .map_err(|_| AppError::BadRequest("failed to read request body".to_string()))?
        .to_bytes();
    let req: Request<axum::body::Bytes> = Request::from_parts(headers, body);
    let req = reqwest::Request::try_from(req)
        .map_err(|_| AppError::BadRequest("invalid proxy request".to_string()))?;

    let res = state
        .client
        .execute(req)
        .await
        .map_err(|_| AppError::RequestProxyError)?;
    let res = http::Response::from(res);
    Ok(res.into_response())
}

fn retarget_request(req: &mut Request, target: &Server) -> Result<()> {
    let path = req.uri().path();
    let path_query = req
        .uri()
        .path_and_query()
        .map(|v| v.as_str())
        .unwrap_or(path);
    let uri = format!("{}{}", target.url.trim_end_matches('/'), path_query);
    *req.uri_mut() =
        Uri::try_from(uri).map_err(|_| AppError::BadRequest("invalid target URI".to_string()))?;
    // The incoming Host belongs to a reverse proxy or Liveman. Keeping it while
    // dialing a remote HTTPS node breaks virtual-host routing at the node's reverse
    // proxy. Let reqwest derive Host from the rewritten absolute URI.
    req.headers_mut().remove(header::HOST);
    req.headers_mut().remove("Authorization");
    if !target.token.is_empty() {
        req.headers_mut().insert(
            &header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", target.token))?,
        );
    };
    Ok(())
}

async fn maximum_idle_node(
    mut state: AppState,
    mut servers: Vec<Server>,
    stream: String,
    publisher_admission: bool,
) -> Option<Server> {
    // Never route a viewer to an offline node: it has the largest apparent
    // remaining capacity (its snapshot is stale) and the proxy would just
    // fail.
    state.storage.filter_online(&mut servers);
    if servers.is_empty() {
        return None;
    }
    let mut max = if publisher_admission { i32::MIN } else { 0 };
    let mut result = None;
    let info = state.storage.info_raw_all().await.unwrap();
    let infos: Vec<(String, Option<Stream>)> = servers
        .clone()
        .iter()
        .map(|i| {
            let streams = info.get(&i.alias).cloned().unwrap_or_default();
            let stream = streams.into_iter().find(|x| x.id == stream);
            (i.alias.clone(), stream)
        })
        .collect();
    debug!(streams = infos.len(), "routing capacity snapshot");

    for (alias, i) in infos {
        for s in servers.clone() {
            if s.alias == alias {
                let remain = route_capacity(
                    i.as_ref(),
                    s.sub_max as i32,
                    state.storage.pending_sub_count(&alias, &stream),
                    publisher_admission,
                );

                if remain > max {
                    max = remain;
                    result = Some(s);
                }
            }
        }
    }
    result
}

fn route_capacity(
    existing: Option<&Stream>,
    sub_max: i32,
    pending_subs: usize,
    publisher_admission: bool,
) -> i32 {
    let Some(existing) = existing else {
        return sub_max - pending_subs as i32;
    };
    // A cascade shell has no media for WHEP, but it can accept a new WHIP
    // publisher immediately after its former source node fails.
    let has_publisher = existing
        .publish
        .sessions
        .iter()
        .any(|session| session.state != api::response::RTCPeerConnectionState::Closed);
    if !publisher_admission && !existing.provisioned && !has_publisher {
        return 0;
    }
    let active = existing
        .subscribe
        .sessions
        .iter()
        .filter(|session| session.state != api::response::RTCPeerConnectionState::Closed)
        .count();
    sub_max - (active + pending_subs) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_cascade_shell_accepts_replacement_publisher_but_not_viewer() {
        let shell: Stream = serde_json::from_value(serde_json::json!({
            "id": "camera",
            "createdAt": 0,
            "publish": { "leaveAt": 0, "sessions": [] },
            "subscribe": { "leaveAt": 0, "sessions": [] },
            "codecs": []
        }))
        .unwrap();
        assert_eq!(route_capacity(Some(&shell), 100, 0, true), 100);
        assert_eq!(route_capacity(Some(&shell), 100, 0, false), 0);
        assert_eq!(route_capacity(None, 100, 3, false), 97);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn failed_cluster_route_persistence_deletes_new_upstream_session() {
        use sea_orm::{ConnectionTrait, DbBackend, Statement};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let deleted = Arc::new(AtomicUsize::new(0));
        let deleted_for_route = deleted.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/session/camera/session-1",
                    delete(move |headers: http::HeaderMap| {
                        let deleted = deleted_for_route.clone();
                        async move {
                            assert_eq!(
                                headers.get(header::AUTHORIZATION).unwrap(),
                                "Bearer node-secret"
                            );
                            deleted.fetch_add(1, Ordering::SeqCst);
                            http::StatusCode::NO_CONTENT
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let mut config = crate::config::Config::default();
        config.database.url = "sqlite::memory:".into();
        config.database.max_connections = 1;
        let database = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        database
            .connection
            .execute(Statement::from_string(
                DbBackend::Sqlite,
                "DROP TABLE liveman_session_routes".to_string(),
            ))
            .await
            .unwrap();
        let storage = crate::store::Storage::new(reqwest::Client::new());
        let mut node = crate::store::Node::new(
            "node-secret".into(),
            crate::store::NodeKind::Static,
            format!("http://{address}"),
            crate::config::UpdateMode::Sse,
        );
        node.online = true;
        storage
            .get_map_nodes_mut()
            .write()
            .unwrap()
            .insert("node-a".into(), node);
        #[cfg(feature = "usage")]
        let usage = crate::usage::Meter::open(&config.usage, database.connection.clone())
            .await
            .unwrap();
        let mut state = crate::AppState {
            #[cfg(feature = "usage")]
            usage,
            config,
            client: reqwest::Client::new(),
            storage,
            cluster: crate::service::cluster_state::ClusterState::new(database.connection.clone()),
            database,
            cancel: tokio_util::sync::CancellationToken::new(),
            whep_locks: crate::WhepAdmissionLocks::default(),
            #[cfg(feature = "recorder")]
            file_storage: None,
        };

        let result = record_session_location(
            &state,
            Some("/session/camera/session-1".into()),
            "camera",
            "node-a",
            "WHEP",
        )
        .await;
        assert!(result.is_err());
        assert_eq!(deleted.load(Ordering::SeqCst), 1);
        assert!(
            state
                .storage
                .stream_get("camera".into())
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            record_session_location(&state, None, "camera", "node-a", "WHEP")
                .await
                .is_err()
        );
        let failed_body = axum::body::Body::from_stream(tokio_stream::once(Err::<
            axum::body::Bytes,
            std::io::Error,
        >(
            std::io::Error::other("client disconnected"),
        )));
        let request = Request::builder()
            .uri("/whip/camera")
            .body(failed_body)
            .unwrap();
        let node = state.storage.server_by_alias("node-a").unwrap();
        assert!(request_proxy(state.clone(), request, &node).await.is_err());
        server.abort();
    }

    #[test]
    fn retargeting_removes_the_original_virtual_host() {
        let mut request = Request::builder()
            .uri("https://meet.example/whip/stream-1?nodes=media-cd")
            .header(header::HOST, "meet.example")
            .header(header::AUTHORIZATION, "Bearer browser-token")
            .body(axum::body::Body::empty())
            .unwrap();
        let target = Server {
            url: "https://media-cd.example:10443/live777".into(),
            token: "node-token".into(),
            ..Default::default()
        };

        retarget_request(&mut request, &target).unwrap();

        assert_eq!(
            request.uri(),
            "https://media-cd.example:10443/live777/whip/stream-1?nodes=media-cd"
        );
        assert!(!request.headers().contains_key(header::HOST));
        assert_eq!(
            request.headers().get(header::AUTHORIZATION).unwrap(),
            "Bearer node-token"
        );
    }

    #[test]
    fn delete_not_found_releases_the_session_route() {
        assert!(should_remove_session_route(
            true,
            http::StatusCode::NOT_FOUND
        ));
        assert!(!should_remove_session_route(
            true,
            http::StatusCode::UNAUTHORIZED
        ));
        assert!(!should_remove_session_route(
            true,
            http::StatusCode::INTERNAL_SERVER_ERROR
        ));
        assert!(!should_remove_session_route(
            false,
            http::StatusCode::NOT_FOUND
        ));
    }

    #[test]
    fn session_location_keeps_the_public_proxy_prefix() {
        assert_eq!(
            advertised_session_location("/liveman", "/session/stream/session-id"),
            "/liveman/session/stream/session-id"
        );
        assert_eq!(
            advertised_session_location("", "/session/stream/session-id"),
            "/session/stream/session-id"
        );
        assert_eq!(
            advertised_session_location("/liveman/", "/session/stream/session-id?foo=1"),
            "/liveman/session/stream/session-id?foo=1"
        );
        let mut res = Response::builder()
            .status(http::StatusCode::CREATED)
            .header(header::LOCATION, "/session/stream/session-id?foo=1")
            .body(axum::body::Body::empty())
            .unwrap();
        let canonical = session_location_of(&mut res, "/liveman", "WHIP");
        assert_eq!(canonical.as_deref(), Some("/session/stream/session-id"));
        assert_eq!(
            res.headers().get(header::LOCATION).unwrap(),
            "/liveman/session/stream/session-id?foo=1"
        );
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn maximum_idle_node_allows_publish_only_zero_sub_max_for_whip_not_whep() {
        let mut config = crate::config::Config::default();
        config.database.url = "sqlite::memory:".into();
        let database = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let storage = crate::store::Storage::new(reqwest::Client::new());
        let mut ingest = crate::store::Node::new(
            "".into(),
            crate::store::NodeKind::Static,
            "http://127.0.0.1:7780".into(),
            crate::config::UpdateMode::Sse,
        );
        ingest.online = true;
        ingest.sub_max = Some(0);
        storage
            .get_map_nodes_mut()
            .write()
            .unwrap()
            .insert("ingest".into(), ingest);
        storage.update_snapshot("ingest", vec![]).await.unwrap();
        #[cfg(feature = "usage")]
        let usage = crate::usage::Meter::open(&config.usage, database.connection.clone())
            .await
            .unwrap();
        let state = crate::AppState {
            #[cfg(feature = "usage")]
            usage,
            config,
            client: reqwest::Client::new(),
            storage,
            cluster: crate::service::cluster_state::ClusterState::new(database.connection.clone()),
            database,
            cancel: tokio_util::sync::CancellationToken::new(),
            whep_locks: crate::WhepAdmissionLocks::default(),
            #[cfg(feature = "recorder")]
            file_storage: None,
        };
        let servers = vec![state.storage.server_by_alias("ingest").unwrap()];
        assert!(
            maximum_idle_node(state.clone(), servers.clone(), "cam".into(), true)
                .await
                .is_some()
        );
        assert!(
            maximum_idle_node(state, servers, "cam".into(), false)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn whep_layer_link_keeps_public_prefix_and_survives_ice_override() {
        let mut headers = http::HeaderMap::new();
        headers.append(
            header::LINK,
            HeaderValue::from_static("<stun:old.example:3478>; rel=\"ice-server\""),
        );
        headers.append(
            header::LINK,
            HeaderValue::from_static(
                "</session/room/s1/layer>; rel=\"urn:ietf:params:whep:ext:core:layer\"",
            ),
        );

        rewrite_whep_layer_links(&mut headers, "/liveman");
        // Calling twice must be idempotent.
        rewrite_whep_layer_links(&mut headers, "/liveman");

        let cfg = crate::config::ExtraIce {
            override_upstream_ice_servers: true,
            ice_servers: vec![iceserver::IceServer {
                urls: vec!["stun:new.example:3478".into()],
                ..Default::default()
            }],
            coturn: None,
            cloudflare: None,
        };
        extra_ice(&mut headers, cfg).await.unwrap();

        let links: Vec<&str> = headers
            .get_all(header::LINK)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(
            links,
            vec![
                "</liveman/session/room/s1/layer>; rel=\"urn:ietf:params:whep:ext:core:layer\"",
                "<stun:new.example:3478>; rel=\"ice-server\"",
            ]
        );
    }
}
