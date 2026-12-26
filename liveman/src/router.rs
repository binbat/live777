use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Request;
use axum::response::Response;
use http::{HeaderValue, Method, StatusCode, Uri, header};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

use api::response::{RTCPeerConnectionState, Stream};
use auth::{
    AuthPrincipal,
    claims::{Access, Claims},
};
use iceserver::{cloudflare, coturn, format_iceserver, link_header};

use crate::cascade::CascadeCoordinator;
use crate::config::{Config, ExtraIce, UpdateMode};
use crate::error::AppError;
use crate::node::client::NodeClient;
use crate::node::{EagerStreamKind, NodeHandle, NodeRegistry};
use crate::result::Result;
use crate::service::cluster_state::{
    ClusterState, SESSION_CLEANUP_BATCH_SIZE, SESSION_CLEANUP_INTERVAL, SESSION_ROUTE_TTL_SECS,
};

const SESSION_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
const SESSION_RECONCILE_GRACE: Duration = Duration::from_secs(30);
const POLICY_SYNC_INTERVAL: Duration = Duration::from_secs(2);
const WHEP_LAYER_REL: &str = "urn:ietf:params:whep:ext:core:layer";

#[derive(Clone)]
pub(crate) struct SessionRouter {
    config: Config,
    nodes: NodeRegistry,
    client: NodeClient,
    cluster: ClusterState,
    cascade: CascadeCoordinator,
    whep_locks: WhepAdmissionLocks,
}

impl SessionRouter {
    pub(crate) fn new(
        config: Config,
        nodes: NodeRegistry,
        client: NodeClient,
        cluster: ClusterState,
        cascade: CascadeCoordinator,
    ) -> Self {
        Self {
            config,
            nodes,
            client,
            cluster,
            cascade,
            whep_locks: WhepAdmissionLocks::default(),
        }
    }

    pub(crate) fn spawn_maintenance_loops(&self, cancel: CancellationToken) {
        {
            let router = self.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(POLICY_SYNC_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = interval.tick() => {
                            crate::sync_node_policies(&router.cluster, &router.nodes).await;
                        }
                    }
                }
            });
        }

        {
            let router = self.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(SESSION_RECONCILE_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = interval.tick() => {
                            router.reconcile_sessions_once(SESSION_CLEANUP_BATCH_SIZE, &cancel).await;
                        }
                    }
                }
            });
        }

        {
            let cluster = self.cluster.clone();
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(SESSION_CLEANUP_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                interval.tick().await;
                loop {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = interval.tick() => {
                            let now = match cluster.db_now_millis().await {
                                Ok(now) => now,
                                Err(error) => {
                                    error!(
                                        ?error,
                                        "failed to read database clock for cluster state cleanup"
                                    );
                                    continue;
                                }
                            };
                            let ttl_ms = SESSION_ROUTE_TTL_SECS
                                .saturating_mul(1000)
                                .min(i64::MAX as u64) as i64;
                            let route_cutoff = now.saturating_sub(ttl_ms);
                            match cluster
                                .cleanup_expired_before(route_cutoff, SESSION_CLEANUP_BATCH_SIZE)
                                .await
                            {
                                Ok(None) => {
                                    debug!(
                                        "cluster state cleanup skipped; another replica owns the sweep"
                                    );
                                }
                                Ok(Some(routes_deleted)) if routes_deleted > 0 => {
                                    info!(
                                        routes_deleted,
                                        "cluster state cleanup completed"
                                    );
                                }
                                Ok(Some(_)) => {
                                    debug!(
                                        "cluster state cleanup completed; no expired routes"
                                    );
                                }
                                Err(error) => {
                                    error!(?error, "cluster state cleanup failed");
                                }
                            }
                        }
                    }
                }
            });
        }
    }

    async fn reconcile_sessions_once(&self, batch_size: u64, cancel: &CancellationToken) {
        let db_now_ms = match self.cluster.db_now_millis().await {
            Ok(now) => now,
            Err(error) => {
                error!(
                    ?error,
                    "failed to read database clock for session reconciliation"
                );
                return;
            }
        };
        let snapshots = self.nodes.authoritative_session_snapshots();
        if snapshots.is_empty() {
            return;
        }
        for mut snap in snapshots {
            if cancel.is_cancelled() {
                return;
            }
            if snap.age >= SESSION_RECONCILE_GRACE
                && self
                    .cluster
                    .has_absent_node_sessions(&snap.alias, &snap.active_paths)
                    .await
                    .unwrap_or(false)
            {
                match self
                    .nodes
                    .refresh_single_node_snapshot(&self.client, &snap.alias)
                    .await
                {
                    Ok(Some(fresh)) => snap = fresh,
                    Ok(None) => {}
                    Err(error) => {
                        debug!(
                            alias = %snap.alias,
                            ?error,
                            "failed to confirm idle node snapshot for reconciliation"
                        );
                    }
                }
            }
            let cutoff =
                ClusterState::reconcile_cutoff_ms(db_now_ms, snap.age, SESSION_RECONCILE_GRACE);
            match self
                .cluster
                .reconcile_node_sessions(&snap.alias, &snap.active_paths, cutoff, batch_size)
                .await
            {
                Ok(0) => {}
                Ok(deleted) => info!(
                    alias = %snap.alias,
                    routes_deleted = deleted,
                    "reconciled shared session routes from node snapshot"
                ),
                Err(error) => {
                    error!(
                        alias = %snap.alias,
                        ?error,
                        "session route reconciliation failed"
                    );
                }
            }
        }
    }

    pub(crate) async fn proxy_pinned_whip(
        &self,
        alias: &str,
        stream: &str,
        mut req: Request,
    ) -> Result<Response> {
        let owner = req
            .extensions()
            .get::<AuthPrincipal>()
            .map(AuthPrincipal::to_storage_key);
        rewrite_upstream_path(&mut req, api::path::whip(stream))?;
        let target = self.pinned_node(alias).await?;
        let res = self.client.proxy_http(&target, req).await?;
        self.finish_proxy_session(res, stream, &target, "WHIP", owner)
            .await
    }

    pub(crate) async fn proxy_pinned_whep(
        &self,
        alias: &str,
        stream: &str,
        mut req: Request,
    ) -> Result<Response> {
        let owner = req
            .extensions()
            .get::<AuthPrincipal>()
            .map(AuthPrincipal::to_storage_key);
        rewrite_upstream_path(&mut req, api::path::whep(stream))?;
        let target = self.pinned_node(alias).await?;
        self.cascade
            .wait_for_destination_stream(stream, alias)
            .await;
        let res = self.client.proxy_http(&target, req).await?;
        self.finish_proxy_session(res, stream, &target, "WHEP", owner)
            .await
    }

    pub(crate) async fn proxy_whip(
        &self,
        stream: &str,
        requested_nodes: &[String],
        req: Request,
    ) -> Result<Response> {
        let owner = req
            .extensions()
            .get::<AuthPrincipal>()
            .map(AuthPrincipal::to_storage_key);
        self.nodes.ensure_poll_fresh(&self.client).await;
        self.validate_query_nodes(requested_nodes).await?;
        crate::sync_node_policies(&self.cluster, &self.nodes).await;
        let mut hosts = self.nodes.active_or_provisioned_stream_hosts(stream);
        if !requested_nodes.is_empty() {
            hosts.retain(|node| requested_nodes.contains(&node.alias));
        }
        hosts.retain(|node| self.pub_capacity(node, stream) > 0);
        let target = match hosts.into_iter().next() {
            Some(node) => Some(node),
            None => {
                let mut candidates = self.nodes.nodes();
                if !requested_nodes.is_empty() {
                    candidates.retain(|node| requested_nodes.contains(&node.alias));
                }
                self.select_publish_node_from(candidates, stream)
            }
        };
        let node = target.ok_or(AppError::NoAvailableNode)?;
        let res = self.client.proxy_http(&node, req).await?;
        self.finish_proxy_session(res, stream, &node, "WHIP", owner)
            .await
    }

    pub(crate) async fn proxy_whep(
        &self,
        stream: &str,
        requested_nodes: &[String],
        req: Request,
    ) -> Result<Response> {
        let owner = req
            .extensions()
            .get::<AuthPrincipal>()
            .map(AuthPrincipal::to_storage_key);
        self.nodes.ensure_poll_fresh(&self.client).await;
        self.validate_query_nodes(requested_nodes).await?;
        crate::sync_node_policies(&self.cluster, &self.nodes).await;
        if requested_nodes.len() == 1 {
            self.cascade
                .wait_for_destination_stream(stream, &requested_nodes[0])
                .await;
        }
        // Serialize admission per stream so concurrent viewers cannot both pass
        // a `sub_max = 1` check before either session exists.
        let admission_lease = self.whep_locks.lease(stream);
        let _admission = admission_lease.lock.clone().lock_owned().await;

        let active_hosts = self.nodes.active_or_provisioned_media_hosts(stream);
        let mut servers = self.nodes.stream_hosts(stream);
        if !requested_nodes.is_empty() {
            servers.retain(|node| requested_nodes.contains(&node.alias));
        }
        if servers.is_empty() {
            debug!(stream, "whep servers is empty");
            return Err(AppError::ResourceNotFound);
        }

        let allow_publisherless = active_hosts.is_empty();
        let target = match self.maximum_idle_node(servers.clone(), stream, allow_publisherless) {
            Some(node) => node,
            None if !requested_nodes.is_empty() || allow_publisherless => {
                return Err(AppError::NoAvailableNode);
            }
            None => {
                self.cascade
                    .allocate_destination(&servers, &active_hosts, stream)
                    .await?
            }
        };
        let res = self.client.proxy_http(&target, req).await?;
        self.finish_proxy_session(res, stream, &target, "WHEP", owner)
            .await
    }

    pub(crate) async fn proxy_session(
        &self,
        stream: &str,
        session: &str,
        req: Request,
        allow_session_delete: bool,
    ) -> Result<Response> {
        let claims = req.extensions().get::<Claims>().cloned();
        let caller_owner = req
            .extensions()
            .get::<AuthPrincipal>()
            .map(AuthPrincipal::to_storage_key);
        let session_path = api::path::session(stream, session);
        let is_session_delete = allow_session_delete && req.method() == Method::DELETE;

        let route = if is_session_delete {
            self.cluster.session_route_readonly(&session_path).await?
        } else {
            self.cluster.session_route(&session_path).await?
        };
        let Some(route) = route else {
            return Err(AppError::ResourceNotFound);
        };
        let management = claims
            .as_ref()
            .is_some_and(|claims| Access::from(claims.mode).x);
        if !management && route.owner != caller_owner {
            return Err(AppError::Forbidden);
        }
        let target = self
            .nodes
            .node(&route.node_alias)
            .ok_or(AppError::UnknownNode)?;
        let res = self.client.proxy_http(&target, req).await?;
        if should_remove_session_route(is_session_delete, res.status()) {
            self.cluster.remove_session(&session_path).await?;
            self.nodes.remove_pending_sub(&session_path);
        }
        Ok(res)
    }

    async fn pinned_node(&self, alias: &str) -> Result<NodeHandle> {
        self.nodes.ensure_poll_fresh(&self.client).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            let node = self.nodes.node(alias).ok_or(AppError::UnknownNode)?;
            if node.online {
                return Ok(node);
            }
            if node.mode != UpdateMode::Sse || tokio::time::Instant::now() >= deadline {
                return Err(AppError::NodeUnhealthy);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(crate) async fn validate_query_nodes(&self, requested: &[String]) -> Result<()> {
        if requested.is_empty() {
            return Ok(());
        }
        self.nodes.ensure_poll_fresh(&self.client).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            let matched: Vec<NodeHandle> = requested
                .iter()
                .filter_map(|alias| self.nodes.node(alias))
                .collect();
            if matched.is_empty() {
                return Err(AppError::UnknownNode);
            }
            if matched.iter().any(|node| node.online) {
                return Ok(());
            }
            let has_sse = matched.iter().any(|node| node.mode == UpdateMode::Sse);
            if !has_sse || tokio::time::Instant::now() >= deadline {
                return Err(AppError::NodeUnhealthy);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub(crate) fn pub_capacity(&self, node: &NodeHandle, stream: &str) -> i32 {
        (node.pub_max as i32) - (self.nodes.active_pub_count_excluding(&node.alias, stream) as i32)
    }

    pub(crate) async fn select_create_stream_node(
        &self,
        stream: &str,
        requested_nodes: &[String],
    ) -> Result<NodeHandle> {
        self.nodes.ensure_poll_fresh(&self.client).await;
        self.validate_query_nodes(requested_nodes).await?;
        crate::sync_node_policies(&self.cluster, &self.nodes).await;
        if !self.nodes.stream_hosts(stream).is_empty() {
            return Err(AppError::ResourceAlreadyExists);
        }
        let mut candidates = self.nodes.nodes();
        if !requested_nodes.is_empty() {
            candidates.retain(|node| requested_nodes.contains(&node.alias));
        }
        self.select_publish_node_from(candidates, stream)
            .ok_or(AppError::NoAvailableNode)
    }

    fn select_publish_node_from(
        &self,
        candidates: Vec<NodeHandle>,
        stream: &str,
    ) -> Option<NodeHandle> {
        let online_streams = self.nodes.online_streams_by_node();
        let mut best_score = (0i32, i32::MIN);
        let mut best = None;
        for node in candidates.into_iter().filter(|node| node.online) {
            let pub_remain = self.pub_capacity(&node, stream);
            if pub_remain <= 0 {
                continue;
            }
            let existing = online_streams
                .get(&node.alias)
                .and_then(|streams| streams.iter().find(|s| s.id == stream));
            let sub_remain = route_capacity(
                existing,
                node.sub_max as i32,
                self.nodes.pending_sub_count(&node.alias, stream),
                CapacityFor::Publisher,
            );
            let score = (pub_remain, sub_remain);
            if score > best_score {
                best_score = score;
                best = Some(node);
            }
        }
        best
    }

    fn maximum_idle_node(
        &self,
        candidates: Vec<NodeHandle>,
        stream: &str,
        allow_publisherless: bool,
    ) -> Option<NodeHandle> {
        let online_candidates: Vec<NodeHandle> =
            candidates.into_iter().filter(|node| node.online).collect();
        if online_candidates.is_empty() {
            return None;
        }
        let online_streams = self.nodes.online_streams_by_node();
        let mut max = 0;
        let mut best = None;
        for node in online_candidates {
            let existing = online_streams
                .get(&node.alias)
                .and_then(|streams| streams.iter().find(|s| s.id == stream));
            let remain = route_capacity(
                existing,
                node.sub_max as i32,
                self.nodes.pending_sub_count(&node.alias, stream),
                CapacityFor::Subscriber {
                    allow_publisherless,
                },
            );
            if remain > max {
                max = remain;
                best = Some(node);
            }
        }
        best
    }

    async fn finish_proxy_session(
        &self,
        mut res: Response,
        stream: &str,
        node: &NodeHandle,
        op: &str,
        owner: Option<String>,
    ) -> Result<Response> {
        if !res.status().is_success() {
            error!("{op} Error: {:?}", res);
            return Ok(res);
        }
        let public_prefix = self.config.http.public_path_prefix();
        let location = session_location_of(&mut res, &public_prefix, op);
        rewrite_whep_layer_links(res.headers_mut(), &public_prefix);
        self.record_session_location(location.clone(), stream, node, op, owner)
            .await?;
        if let Err(error) = extra_ice(res.headers_mut(), self.config.extra_ice.clone()).await {
            if let Some(location) = location.as_deref() {
                let _ = self.cluster.remove_session(location).await;
                self.nodes.remove_pending_sub(location);
                self.rollback_upstream_session(location, node).await;
            }
            return Err(error);
        }
        Ok(res)
    }

    async fn record_session_location(
        &self,
        location: Option<String>,
        stream: &str,
        node: &NodeHandle,
        op: &str,
        owner: Option<String>,
    ) -> Result<()> {
        let Some(location) = location else {
            error!("{op} Error: Location not found");
            return Err(AppError::RequestProxyError);
        };
        if let Err(error) = self
            .cluster
            .put_session_with_owner(&location, &node.alias, stream, Some(owner.as_deref()))
            .await
        {
            let _ = self.cluster.remove_session(&location).await;
            self.nodes.remove_pending_sub(&location);
            self.rollback_upstream_session(&location, node).await;
            return Err(error.into());
        }
        self.nodes.register_eager_stream(
            &node.alias,
            stream,
            if op == "WHIP" {
                EagerStreamKind::Whip
            } else {
                EagerStreamKind::Whep
            },
        );
        if op == "WHEP" {
            self.nodes
                .register_pending_sub(location, &node.alias, stream);
        }
        Ok(())
    }

    async fn rollback_upstream_session(&self, location: &str, node: &NodeHandle) {
        let Ok(request) = Request::builder()
            .method(Method::DELETE)
            .uri(location)
            .body(axum::body::Body::empty())
        else {
            return;
        };
        match self.client.proxy_http(node, request).await {
            Ok(response)
                if response.status().is_success() || response.status() == StatusCode::NOT_FOUND => {
            }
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

fn rewrite_upstream_path(req: &mut Request, path: String) -> Result<()> {
    let uri = match req.uri().query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    *req.uri_mut() =
        Uri::try_from(uri).map_err(|_| AppError::BadRequest("invalid stream".into()))?;
    Ok(())
}

fn should_remove_session_route(is_delete: bool, status: StatusCode) -> bool {
    is_delete && (status.is_success() || status == StatusCode::NOT_FOUND)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CapacityFor {
    Publisher,
    Subscriber { allow_publisherless: bool },
}

fn route_capacity(
    existing: Option<&Stream>,
    sub_max: i32,
    pending_subs: usize,
    mode: CapacityFor,
) -> i32 {
    let Some(existing) = existing else {
        return sub_max - pending_subs as i32;
    };
    let has_publisher = existing
        .publish
        .sessions
        .iter()
        .any(|session| session.state != RTCPeerConnectionState::Closed);
    let is_publisherless_stream =
        existing.publish.leave_at == 0 && existing.publish.sessions.is_empty();
    if let CapacityFor::Subscriber {
        allow_publisherless,
    } = mode
        && !existing.provisioned
        && !has_publisher
        && !(allow_publisherless && is_publisherless_stream)
    {
        return 0;
    }
    let active = existing
        .subscribe
        .sessions
        .iter()
        .filter(|session| session.state != RTCPeerConnectionState::Closed)
        .count();
    sub_max - (active + pending_subs) as i32
}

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

fn rewrite_whep_layer_links(headers: &mut http::HeaderMap, public_prefix: &str) {
    let prefix = public_prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return;
    }
    let existing: Vec<HeaderValue> = headers.get_all(header::LINK).iter().cloned().collect();
    if !existing.iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|text| text.contains(WHEP_LAYER_REL))
    }) {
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
                let (uri_part, rest) = text.trim_start().strip_prefix('<')?.split_once('>')?;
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

async fn extra_ice(headers: &mut http::HeaderMap, cfg: ExtraIce) -> Result<()> {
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
mod tests {
    use super::*;
    #[cfg(feature = "sqlite")]
    use crate::node::{NodeKind, NodeSpec};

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
        assert_eq!(
            route_capacity(Some(&shell), 100, 0, CapacityFor::Publisher),
            100
        );
        assert_eq!(
            route_capacity(
                Some(&shell),
                100,
                0,
                CapacityFor::Subscriber {
                    allow_publisherless: false
                }
            ),
            0
        );
        assert_eq!(
            route_capacity(
                Some(&shell),
                100,
                0,
                CapacityFor::Subscriber {
                    allow_publisherless: true
                }
            ),
            100
        );
        assert_eq!(
            route_capacity(
                None,
                100,
                3,
                CapacityFor::Subscriber {
                    allow_publisherless: false
                }
            ),
            97
        );

        let leaving: Stream = serde_json::from_value(serde_json::json!({
            "id": "camera",
            "createdAt": 0,
            "publish": { "leaveAt": 123, "sessions": [] },
            "subscribe": { "leaveAt": 0, "sessions": [] },
            "codecs": []
        }))
        .unwrap();
        assert_eq!(
            route_capacity(
                Some(&leaving),
                100,
                0,
                CapacityFor::Subscriber {
                    allow_publisherless: true
                }
            ),
            0
        );

        let closed_pub: Stream = serde_json::from_value(serde_json::json!({
            "id": "camera",
            "createdAt": 0,
            "publish": {
                "leaveAt": 0,
                "sessions": [{
                    "id": "pub-1",
                    "createdAt": 1,
                    "leaveAt": 2,
                    "state": "closed",
                    "hasDataChannel": false,
                    "stats": { "bytes": 0, "packets": 0, "bitrate": 0 }
                }]
            },
            "subscribe": { "leaveAt": 0, "sessions": [] },
            "codecs": []
        }))
        .unwrap();
        assert_eq!(
            route_capacity(
                Some(&closed_pub),
                100,
                0,
                CapacityFor::Subscriber {
                    allow_publisherless: true
                }
            ),
            0
        );
    }

    #[test]
    fn delete_not_found_releases_the_session_route() {
        assert!(should_remove_session_route(true, StatusCode::NOT_FOUND));
        assert!(!should_remove_session_route(true, StatusCode::UNAUTHORIZED));
        assert!(!should_remove_session_route(
            true,
            StatusCode::INTERNAL_SERVER_ERROR
        ));
        assert!(!should_remove_session_route(false, StatusCode::NOT_FOUND));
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
        rewrite_whep_layer_links(&mut headers, "/liveman");

        extra_ice(
            &mut headers,
            ExtraIce {
                override_upstream_ice_servers: true,
                ice_servers: vec![iceserver::IceServer {
                    urls: vec!["stun:new.example:3478".into()],
                    ..Default::default()
                }],
                coturn: None,
                cloudflare: None,
            },
        )
        .await
        .unwrap();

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

    #[tokio::test]
    async fn cancelled_waiters_and_finished_requests_release_stream_locks() {
        let locks = WhepAdmissionLocks::default();
        let first = locks.lease("stream-1");
        let held = first.lock.clone().lock_owned().await;
        let second = locks.lease("stream-1");
        assert!(Arc::ptr_eq(&first.lock, &second.lock));
        assert_eq!(locks.entries.lock().unwrap()["stream-1"].users, 2);

        let waiter = tokio::spawn(async move {
            let _guard = second.lock.clone().lock_owned().await;
        });
        tokio::task::yield_now().await;
        waiter.abort();
        let _ = waiter.await;
        drop(held);
        drop(first);
        assert!(locks.entries.lock().unwrap().is_empty());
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
                axum::Router::new().route(
                    "/session/camera/session-1",
                    axum::routing::delete(move |headers: http::HeaderMap| {
                        let deleted = deleted_for_route.clone();
                        async move {
                            assert_eq!(
                                headers.get(header::AUTHORIZATION).unwrap(),
                                "Bearer node-secret"
                            );
                            deleted.fetch_add(1, Ordering::SeqCst);
                            StatusCode::NO_CONTENT
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let mut config = Config::default();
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
        let nodes = NodeRegistry::new();
        nodes.upsert_node(
            "node-a".into(),
            NodeSpec {
                token: "node-secret".into(),
                kind: NodeKind::Static,
                url: format!("http://{address}"),
                mode: UpdateMode::Sse,
                pub_max: None,
                sub_max: None,
            },
        );
        nodes.set_online("node-a", true, None);
        let client = NodeClient::new(reqwest::Client::new(), reqwest::Client::new());
        let cluster = ClusterState::new(database.connection.clone());
        let cascade = CascadeCoordinator::new(
            config.clone(),
            nodes.clone(),
            client.clone(),
            cluster.clone(),
        );
        let router = SessionRouter::new(config, nodes.clone(), client, cluster, cascade);

        let node = nodes.node("node-a").unwrap();
        let result = router
            .record_session_location(
                Some("/session/camera/session-1".into()),
                "camera",
                &node,
                "WHEP",
                None,
            )
            .await;
        assert!(result.is_err());
        assert_eq!(deleted.load(Ordering::SeqCst), 1);
        assert!(nodes.stream_hosts("camera").is_empty());
        assert!(
            router
                .record_session_location(None, "camera", &node, "WHEP", None)
                .await
                .is_err()
        );
        server.abort();
    }
}
