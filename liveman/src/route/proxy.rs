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
            get(session).post(session).delete(session),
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
        .route(
            "/api/cascades/{stream}/{destination}",
            put(cascade::put_intent),
        )
        .route(
            "/api/cascades/{stream}/{destination}/recording",
            delete(cascade::release_recording),
        )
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
    *req.uri_mut() = Uri::try_from(uri).unwrap();

    let server = pinned_server(&mut state, &alias).await?;
    let res = request_proxy(state.clone(), req, &server).await?;
    let location = session_location_of(&res, "WHIP");
    record_session_location(&state, location, &stream, &server.alias, "WHIP").await?;
    Ok(res)
}

async fn api_whep(
    State(mut state): State<AppState>,
    Path((alias, stream)): Path<(String, String)>,
    mut req: Request,
) -> Result<Response> {
    let uri = format!("/whep/{stream}");
    *req.uri_mut() = Uri::try_from(uri).unwrap();

    let server = pinned_server(&mut state, &alias).await?;
    cascade::wait_for_destination_stream(&mut state, &stream, &alias).await;
    let res = request_proxy(state.clone(), req, &server).await?;
    let location = session_location_of(&res, "WHEP");
    record_session_location(&state, location, &stream, &server.alias, "WHEP").await?;
    Ok(res)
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
        if tokio::time::Instant::now() >= deadline {
            return Err(AppError::NodeUnhealthy);
        }
        // SSE-mode nodes start offline and flip online as soon as their
        // initial stream subscription is established. Preserve strict
        // health routing while avoiding a startup race for the first pinned
        // publisher after liveman itself has begun accepting requests.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Eagerly record the stream -> node and session -> node mappings from a
/// proxied WHIP/WHEP response, so session routing (trickle PATCH, DELETE)
/// and capacity accounting work before the next node snapshot (SSE or poll)
/// arrives. `location` is the response's Location header, extracted by the
/// caller (`Response<Body>` is not `Sync`, so it must not cross an `.await`).
async fn record_session_location(
    state: &AppState,
    location: Option<String>,
    stream: &str,
    alias: &str,
    op: &str,
) -> Result<()> {
    let Some(location) = location else {
        error!("{op} Error: Location not found");
        return Ok(());
    };
    state
        .storage
        .stream_put(stream.to_string(), alias.to_string())
        .await
        .unwrap();
    state
        .storage
        .session_put(location.clone(), alias.to_string())
        .await
        .unwrap();
    state.cluster.put_session(&location, alias, stream).await?;
    // Overlay the session on capacity accounting until the next snapshot
    // makes it authoritative (publishers don't consume subscriber capacity).
    if op == "WHEP" {
        state
            .storage
            .pending_sub_add(location, alias.to_string(), stream.to_string());
    }
    Ok(())
}

/// Pull the fields `record_session_location` needs out of a proxied
/// response, logging non-success responses.
fn session_location_of(res: &Response, op: &str) -> Option<String> {
    if !res.status().is_success() {
        error!("{op} Error: {:?}", res);
        return None;
    }
    res.headers()
        .get(header::LOCATION)
        .map(|v| String::from(v.to_str().unwrap()))
}

async fn extra_ice(
    headers: &mut reqwest::header::HeaderMap,
    cfg: crate::config::ExtraIce,
) -> Result<()> {
    if cfg.override_upstream_ice_servers {
        headers.remove(header::LINK);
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

async fn whip(
    State(mut state): State<AppState>,
    Path(stream): Path<String>,
    Query(query_extract): Query<QueryExtract>,
    req: Request,
) -> Result<Response> {
    let stream_nodes = state.storage.stream_get(stream.clone()).await?;
    debug!(nodes = stream_nodes.len(), "stream routing candidates");
    let target = match stream_nodes.is_empty() {
        true => {
            let mut nodes = state.storage.nodes().await;
            debug!(nodes = nodes.len(), "available routing candidates");
            if !query_extract.nodes.is_empty() {
                nodes.retain(|x| query_extract.nodes.contains(&x.alias));
            } else {
                state.storage.filter_accepting(&mut nodes);
            }
            maximum_idle_node(state.clone(), nodes, stream.clone()).await
        }
        false => {
            let mut nodes = stream_nodes.clone();
            if !query_extract.nodes.is_empty() {
                nodes.retain(|x| query_extract.nodes.contains(&x.alias));
            }
            nodes.first().cloned()
        }
    };

    match target {
        Some(server) => {
            let resp = request_proxy(state.clone(), req, &server).await;
            match resp {
                Ok(mut res) => {
                    let location = session_location_of(&res, "WHIP");
                    record_session_location(&state, location, &stream, &server.alias, "WHIP")
                        .await?;
                    extra_ice(res.headers_mut(), state.config.extra_ice).await?;
                    Ok(res)
                }
                Err(e) => Err(e),
            }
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
    // Serialize admission per stream: the capacity check below and the
    // session creation it justifies must be atomic, or two concurrent
    // viewers both pass a sub_max = 1 check before either session exists.
    let _admission = state.whep_lock(&stream).lock_owned().await;
    let mut servers = state.storage.stream_get(stream.clone()).await.unwrap();
    if !query_extract.nodes.is_empty() {
        servers.retain(|x| query_extract.nodes.contains(&x.alias));
    }
    if servers.is_empty() {
        debug!("whep servers is empty");
        return Err(AppError::ResourceNotFound);
    }
    let maximum_idle_node = maximum_idle_node(state.clone(), servers.clone(), stream.clone()).await;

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
            let resp = request_proxy(state.clone(), req, &server).await;
            match resp {
                Ok(mut res) => {
                    let location = session_location_of(&res, "WHEP");
                    record_session_location(&state, location, &stream, &server.alias, "WHEP")
                        .await?;
                    extra_ice(res.headers_mut(), state.config.extra_ice).await?;
                    Ok(res)
                }
                Err(e) => Err(e),
            }
        }
        None => Err(AppError::NoAvailableNode),
    }
}

async fn session(
    State(state): State<AppState>,
    Path((stream, session)): Path<(String, String)>,
    req: Request,
) -> Result<Response> {
    let session_path = api::path::session(&stream, &session);
    let is_delete = req.method() == http::Method::DELETE;
    // Replicated cluster state is authoritative in HA mode. A process-local
    // storage snapshot can outlive a DELETE handled by another replica and
    // must never resurrect that route.
    let route = if is_delete {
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
            if is_delete && res.status().is_success() {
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

pub(crate) async fn request_proxy(
    state: AppState,
    mut req: Request,
    target: &Server,
) -> Result<Response> {
    Span::current().record("target_addr", target.url.clone());
    retarget_request(&mut req, target)?;

    let (headers, body) = req.into_parts();
    use http_body_util::BodyExt;
    let body = body.collect().await.unwrap().to_bytes();
    let req: Request<axum::body::Bytes> = Request::from_parts(headers, body);
    let req = reqwest::Request::try_from(req).unwrap();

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
    let uri = format!("{}{}", target.url, path_query);
    *req.uri_mut() = Uri::try_from(uri).unwrap();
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
) -> Option<Server> {
    // Never route a viewer to an offline node: it has the largest apparent
    // remaining capacity (its snapshot is stale) and the proxy would just
    // fail.
    state.storage.filter_online(&mut servers);
    if servers.is_empty() {
        return None;
    }
    let mut max = 0;
    let mut result = None;
    let info = state.storage.info_raw_all().await.unwrap();
    let infos: Vec<(String, Option<Stream>)> = servers
        .clone()
        .iter()
        .map(|i| {
            let streams = info.get(&i.alias).unwrap().clone();
            let stream = streams.into_iter().find(|x| x.id == stream);
            (i.alias.clone(), stream)
        })
        .collect();
    debug!(streams = infos.len(), "routing capacity snapshot");

    for (alias, i) in infos {
        for s in servers.clone() {
            if s.alias == alias {
                let remain = match i.clone() {
                    Some(x) => {
                        // A publisher-less, non-provisioned stream is a shell
                        // left behind by a torn-down cascade: no media to
                        // offer, so it must never win routing (remain = 0 is
                        // never picked). Provisioned standby streams (e.g.
                        // on-demand) are exempt — their source starts when a
                        // viewer arrives.
                        let has_publisher = x
                            .publish
                            .sessions
                            .iter()
                            .any(|p| p.state != api::response::RTCPeerConnectionState::Closed);
                        if !x.provisioned && !has_publisher {
                            0
                        } else {
                            // Closed sessions linger in the node snapshot for
                            // display (a 30 s TTL); they no longer hold capacity.
                            let active = x
                                .subscribe
                                .sessions
                                .iter()
                                .filter(|s| {
                                    s.state != api::response::RTCPeerConnectionState::Closed
                                })
                                .count()
                                + state.storage.pending_sub_count(&alias, &stream);
                            s.sub_max as i32 - active as i32
                        }
                    }
                    None => {
                        s.sub_max as i32 - state.storage.pending_sub_count(&alias, &stream) as i32
                    }
                };

                if remain > max {
                    max = remain;
                    result = Some(s);
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
