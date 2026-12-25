use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use glob::Pattern;
use http::header;
use tracing::{error, info, warn};
use url::Url;

use crate::service::cluster_state::LeaderState;
use crate::service::recordings_index::RecordingsIndexService;
use crate::store::{CascadeIntent, Node, Server};
use crate::{AppState, result::Result, route::utils::session_delete};

use api::recorder::{
    AckRecordingsRequest, DeleteRecordingsRequest, PullRecordingsRequest, RecordingKey,
};
use api::response::Stream;

pub async fn cascade_check(state: AppState) {
    loop {
        tokio::select! {
            biased;
            _ = state.cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(
                state.config.cascade.check_tick_time.0,
            )) => {}
        }
        let _ = do_cascade_check(state.clone()).await;
    }
}

async fn do_cascade_check(mut state: AppState) -> Result<()> {
    let servers = state.storage.nodes().await;

    let mut map_url_server = HashMap::new();
    for s in servers.clone() {
        map_url_server.insert(s.url.trim_end_matches('/').to_string(), s.clone());
    }

    let map_server = state.storage.get_map_server();
    let map_nodes = state.storage.get_map_nodes();
    let node_online = |alias: &str| map_nodes.get(alias).is_some_and(|n| n.online);
    let nodes = state.storage.info_raw_all().await?;
    if nodes.is_empty() {
        return Ok(());
    }

    // Tracked intents are torn down when the source no longer hosts the
    // stream at all, or when the destination has had no viewers for longer
    // than maximum_idle_time. The idle mark is maintained here: the
    // supervisor stops re-establishing a dead hop while nobody watches (see
    // `CascadeIntent::idle_since`), and a viewer showing up again clears it.
    for intent in state.storage.cascade_intents() {
        let src_hosts = nodes
            .get(&intent.src)
            .map(|streams| streams.iter().any(|s| s.id == intent.stream))
            .unwrap_or(false);
        let mut intent = intent;
        if node_online(&intent.dst) && has_active_viewers(&nodes, &intent.dst, &intent.stream) {
            intent.idle_since = None;
        } else if intent.idle_since.is_none() {
            intent.idle_since = Some(Instant::now());
        }
        let idle_expired = intent
            .idle_since
            .map(|t| t.elapsed().as_millis() as u64 >= state.config.cascade.maximum_idle_time)
            .unwrap_or(false);
        if !src_hosts || idle_expired {
            teardown_intent(&mut state, &intent, !src_hosts).await;
        } else {
            state.storage.cascade_intent_update(intent);
        }
    }

    // Hops with no current intent are adopted while the destination still has
    // viewers, and reaped otherwise. A hop superseded by a different current
    // intent keeps serving its existing viewers and is reaped once they leave.
    for (alias, streams) in nodes.iter() {
        let Some(node) = map_server.get(alias) else {
            continue;
        };
        if !node_online(alias) {
            continue;
        }
        for stream_info in streams {
            // A push hop is visible on the SOURCE as a subscribe session
            // marked with the target_url. Closed entries linger in the
            // listing for a display TTL; they are not hops to reap.
            for sub in &stream_info.subscribe.sessions {
                if sub.state == api::response::RTCPeerConnectionState::Closed {
                    continue;
                }
                let Some(cascade_info) = &sub.cascade else {
                    continue;
                };
                let Some(target_url) = cascade_info.target_url.clone() else {
                    continue;
                };
                let Some((dst, stream, form)) =
                    resolve_cascade_target(&target_url, &map_server, &map_url_server)
                else {
                    continue;
                };
                // Adopt/reap only liveman's own pinned-form hops: a
                // direct-form push may be a liveion static target whose own
                // supervisor would re-establish it after any teardown here,
                // causing a reap/recreate thrash.
                if form != CascadeUrlForm::Pinned {
                    continue;
                }
                let current_intent = state.storage.cascade_intent_get(&stream);
                if current_intent.as_ref().is_some_and(|intent| {
                    intent.src.as_str() == alias.as_str()
                        && intent.dst.as_str() == dst.alias.as_str()
                }) {
                    continue;
                }
                let has_viewers =
                    node_online(&dst.alias) && has_active_viewers(&nodes, &dst.alias, &stream);
                if current_intent.is_some() && has_viewers {
                    continue;
                }
                if current_intent.is_none() && has_viewers {
                    info!(
                        "adopt untracked push cascade: stream {}, {} -> {}",
                        stream, alias, dst.alias
                    );
                    let mut intent = CascadeIntent::new(stream, alias.clone(), dst.alias.clone());
                    // The hop is already established and its cleanup ran
                    // before the restart; do not kick subscribers again.
                    intent.subs_closed = true;
                    intent.was_healthy = true;
                    state.storage.cascade_intent_insert(intent);
                } else {
                    info!(
                        ?node,
                        stream_info.id, sub.id, "reap untracked push cascade with no viewers"
                    );
                    match session_delete(
                        state.client.clone(),
                        node.clone(),
                        stream_info.id.clone(),
                        sub.id.clone(),
                    )
                    .await
                    {
                        Ok(_) => {}
                        Err(e) => error!("cascade session delete error: {:?}", e),
                    }
                }
            }
            // A pull hop is visible on the DESTINATION as a publish session
            // marked with the source_url.
            for publish in &stream_info.publish.sessions {
                if publish.state == api::response::RTCPeerConnectionState::Closed {
                    continue;
                }
                let Some(cascade_info) = &publish.cascade else {
                    continue;
                };
                let Some(source_url) = cascade_info.source_url.clone() else {
                    continue;
                };
                let Some((src, stream, _)) =
                    resolve_cascade_target(&source_url, &map_server, &map_url_server)
                else {
                    continue;
                };
                let src_stream_present = nodes
                    .get(&src.alias)
                    .is_some_and(|streams| streams.iter().any(|s| s.id == stream));
                let src_hosts = node_online(&src.alias) && src_stream_present;
                let current_intent = state.storage.cascade_intent_get(&stream);
                if current_intent.as_ref().is_some_and(|intent| {
                    intent.src.as_str() == src.alias.as_str()
                        && intent.dst.as_str() == alias.as_str()
                }) {
                    continue;
                }
                let has_viewers = src_hosts && has_active_viewers(&nodes, alias, &stream);
                if current_intent.is_some() && has_viewers {
                    continue;
                }
                if current_intent.is_none() && has_viewers {
                    info!(
                        "adopt untracked pull cascade: stream {}, {} -> {}",
                        stream, src.alias, alias
                    );
                    let mut intent = CascadeIntent::new(stream, src.alias, alias.clone());
                    intent.subs_closed = true;
                    intent.was_healthy = true;
                    state.storage.cascade_intent_insert(intent);
                } else {
                    info!(
                        ?node,
                        stream_info.id, publish.id, "reap untracked pull cascade with no viewers"
                    );
                    match session_delete(
                        state.client.clone(),
                        node.clone(),
                        stream_info.id.clone(),
                        publish.id.clone(),
                    )
                    .await
                    {
                        Ok(_) => {}
                        Err(e) => error!("cascade session delete error: {:?}", e),
                    }
                    if !src_stream_present {
                        // The source no longer hosts the stream: kick zombie
                        // viewers on this superseded/untracked destination
                        // immediately instead of stranding or re-adopting it.
                        delete_stream(&state, node, &stream_info.id).await;
                    } else {
                        // The pull hop auto-created its destination stream; reap
                        // the leftover shell too (no-op while anything is left
                        // on it), so it cannot keep winning WHEP routing with no
                        // publisher.
                        delete_stream_if_idle(&mut state, node, &stream_info.id, &publish.id).await;
                    }
                }
            }
        }
    }

    Ok(())
}

/// Tear down an intent's own hop wherever it is visible — on the source
/// side of a push and the destination side of a pull, matched by the hop
/// URL resolving to *this* intent's counterpart (never every marked
/// session, which could belong to another intent or a static target) —
/// then drop the intent.
///
/// `force_stream_delete` is set when the source no longer hosts the stream
/// at all: any viewers left on the destination are zombies waiting on a
/// publisher that is gone, so the destination stream is deleted outright
/// instead of only when idle.
async fn teardown_intent(state: &mut AppState, intent: &CascadeIntent, force_stream_delete: bool) {
    info!(
        "cascade intent teardown: stream {}, {} -> {}",
        intent.stream, intent.src, intent.dst
    );
    let map_server = state.storage.get_map_server();
    let mut map_url_server = HashMap::new();
    for s in map_server.values() {
        map_url_server.insert(s.url.trim_end_matches('/').to_string(), s.clone());
    }
    if let Some(src) = map_server.get(&intent.src).cloned()
        && let Ok(streams) = state.storage.info_get(src.alias.clone()).await
    {
        for stream_info in streams.iter().filter(|s| s.id == intent.stream) {
            for sub in &stream_info.subscribe.sessions {
                let resolves_here = sub
                    .cascade
                    .as_ref()
                    .and_then(|c| c.target_url.as_ref())
                    .and_then(|url| resolve_cascade_target(url, &map_server, &map_url_server))
                    .map(|(node, stream, _)| node.alias == intent.dst && stream == intent.stream)
                    .unwrap_or(false);
                if resolves_here {
                    let _ = session_delete(
                        state.client.clone(),
                        src.clone(),
                        intent.stream.clone(),
                        sub.id.clone(),
                    )
                    .await;
                }
            }
        }
    }
    if let Some(dst) = map_server.get(&intent.dst).cloned() {
        let mut pull_hop_id = None;
        if let Ok(streams) = state.storage.info_get(dst.alias.clone()).await {
            for stream_info in streams.iter().filter(|s| s.id == intent.stream) {
                for publish in &stream_info.publish.sessions {
                    let resolves_here = publish
                        .cascade
                        .as_ref()
                        .and_then(|c| c.source_url.as_ref())
                        .and_then(|url| resolve_cascade_target(url, &map_server, &map_url_server))
                        .map(|(node, stream, _)| {
                            node.alias == intent.src && stream == intent.stream
                        })
                        .unwrap_or(false);
                    if resolves_here {
                        pull_hop_id = Some(publish.id.clone());
                        let _ = session_delete(
                            state.client.clone(),
                            dst.clone(),
                            intent.stream.clone(),
                            publish.id.clone(),
                        )
                        .await;
                    }
                }
            }
        }
        if force_stream_delete {
            // The source is gone: viewers left on the destination can never
            // receive media again — kick them by deleting the stream
            // outright (best-effort; a provisioned stream refuses with 409,
            // which is correct).
            delete_stream(state, &dst, &intent.stream).await;
        } else if let Some(hop_id) = pull_hop_id {
            // A pull hop's destination stream is auto-created with the hop;
            // once it has neither publisher nor viewers it would still host
            // the stream and win routing with its huge remaining capacity,
            // stranding the next viewer on an empty shell.
            delete_stream_if_idle(state, &dst, &intent.stream, &hop_id).await;
        }
    }
    state.storage.cascade_intent_remove(&intent.stream);
}

/// Delete a cascade destination stream when nothing is left on it. The
/// just-deleted hop session (`exclude_session`) is ignored: the cached
/// snapshot may still list it until the node's next SSE push.
async fn delete_stream_if_idle(
    state: &mut AppState,
    node: &Server,
    stream: &str,
    exclude_session: &str,
) {
    let Ok(streams) = state.storage.info_get(node.alias.clone()).await else {
        return;
    };
    let Some(info) = streams.iter().find(|s| s.id == stream) else {
        return;
    };
    let has_pub = info.publish.sessions.iter().any(|p| {
        p.id != exclude_session && p.state != api::response::RTCPeerConnectionState::Closed
    });
    let has_sub = info
        .subscribe
        .sessions
        .iter()
        .any(|s| s.state != api::response::RTCPeerConnectionState::Closed);
    if has_pub || has_sub {
        return;
    }
    delete_stream(state, node, stream).await;
}

/// Best-effort DELETE of a stream on a node; a provisioned stream refuses
/// with 409, which is correct.
async fn delete_stream(state: &AppState, node: &Server, stream: &str) {
    let url = format!("{}{}", node.url, api::path::streams(stream));
    let mut req = state.client.delete(url);
    if !node.token.is_empty() {
        req = req.bearer_auth(&node.token);
    }
    let _ = req.send().await;
}

fn has_active_viewers(nodes: &HashMap<String, Vec<Stream>>, alias: &str, stream: &str) -> bool {
    nodes
        .get(alias)
        .and_then(|streams| streams.iter().find(|s| s.id == stream))
        .map(|s| {
            s.subscribe
                .sessions
                .iter()
                .any(|x| x.state != api::response::RTCPeerConnectionState::Closed)
        })
        .unwrap_or(false)
}

/// Resolve a cascade `target_url`/`source_url` to its peer node and stream.
/// Push cascades point at liveman's node-pinned endpoint
/// (`{public}/api/whip/{alias}/{stream}`), so the node is resolved by alias;
/// direct node addresses (`{node}/whip/{stream}`, `{node}/whep/{stream}`)
/// are resolved by origin.
pub(crate) fn resolve_cascade_target(
    target_url: &str,
    map_server: &HashMap<String, Server>,
    map_url_server: &HashMap<String, Server>,
) -> Option<(Server, String, CascadeUrlForm)> {
    let url = Url::parse(target_url).ok()?;
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["api", "whip", alias, stream] => map_server
            .get(*alias)
            .cloned()
            .map(|node| (node, stream.to_string(), CascadeUrlForm::Pinned)),
        ["whip", stream] | ["whep", stream] => {
            let addr = format!(
                "{}://{}:{}",
                url.scheme(),
                url.host_str()?,
                url.port_or_known_default()?
            );
            map_url_server
                .get(&addr)
                .cloned()
                .map(|node| (node, stream.to_string(), CascadeUrlForm::Direct))
        }
        _ => None,
    }
}

/// Whether a cascade URL is liveman's own node-pinned form
/// (`{public}/api/whip/{alias}/{stream}`) or a direct node address
/// (`{node}/whip|whep/{stream}`). Only pinned-form hops are provably
/// liveman-issued: direct-form pushes may be liveion static
/// `[[stream.<name>.targets]]` or operator cascades, whose own supervisors
/// would fight any adoption or teardown here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CascadeUrlForm {
    Pinned,
    Direct,
}

/// How often the node-info pass runs.
const NODE_INFO_TICK: Duration = Duration::from_secs(10);
/// Even without a reconnect, a node's build info is refetched once it is
/// this old (a safety net; offline transitions already force a re-fetch).
const NODE_INFO_TTL: Duration = Duration::from_secs(300);

/// Refresh every reachable node's `GET /api/info` (version/git hash/build
/// time/features) for the dashboard nodes table. The first pass runs
/// immediately, and a node coming online without a fresh fetch wakes a
/// pass via the store's notify. Info is display-only, so a fetch failure
/// leaves the old value (or `None`) in place and is retried on the next
/// pass — it never affects the node's observed reachability.
pub async fn node_info_check(state: AppState) {
    let notify = state.storage.info_notify_waiter();
    loop {
        if state.cancel.is_cancelled() {
            return;
        }
        do_node_info_check(&state).await;
        tokio::select! {
            biased;
            _ = state.cancel.cancelled() => return,
            _ = tokio::time::sleep(NODE_INFO_TICK) => {}
            _ = notify.notified() => {}
        }
    }
}

async fn do_node_info_check(state: &AppState) {
    let stale: Vec<(String, Node)> = state
        .storage
        .get_map_nodes()
        .into_iter()
        .filter(|(_, node)| {
            node.online
                && node
                    .info_fetched_at
                    .map(|at| at.elapsed() >= NODE_INFO_TTL)
                    .unwrap_or(true)
        })
        .collect();

    // Fetches run concurrently so one stalling node cannot delay the rest;
    // bodies are read inside the spawned tasks like the streams poll does.
    // Each successful fetch's round-trip is recorded as a contact RTT
    // sample — for SSE and net4mqtt nodes it is the only periodic one.
    let handles = stale
        .into_iter()
        .map(|(alias, node)| {
            let client = state.client.clone();
            tokio::spawn(async move {
                let start = Instant::now();
                let mut req = client.get(format!(
                    "{}{}",
                    node.url.trim_end_matches('/'),
                    api::path::INFO
                ));
                if !node.token.is_empty() {
                    req = req.bearer_auth(node.token);
                }
                let info = req
                    .send()
                    .await
                    .ok()?
                    .json::<api::response::ServerInfo>()
                    .await
                    .ok()?;
                Some((alias, info, start.elapsed()))
            })
        })
        .collect::<Vec<_>>();

    for handle in handles {
        if let Ok(Some((alias, info, rtt))) = handle.await {
            state.storage.node_set_info(&alias, info, rtt);
        }
    }
}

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
        let _ = do_auto_record_check(state.clone(), &leader).await;
    }
}

async fn do_auto_record_check(mut state: AppState, leader: &LeaderState) -> Result<()> {
    let patterns = state.config.auto_record.auto_streams.clone();
    if patterns.is_empty() {
        return Ok(());
    }

    let streams = state.storage.stream_all().await;
    let base_prefix = state.config.auto_record.base_prefix.clone();

    for (stream_id, nodes) in streams.into_iter() {
        if state.cancel.is_cancelled() || !leader.is_valid() {
            return Ok(());
        }
        if !should_record(&patterns, &stream_id) {
            continue;
        }
        if let Some(first_node_alias) = nodes.first() {
            let node = state
                .storage
                .get_map_server()
                .get(first_node_alias)
                .cloned();
            if let Some(server) = node {
                let record_url = format!(
                    "{}{}",
                    server.url.trim_end_matches('/'),
                    api::path::record(&stream_id)
                );
                let is_recording = match state
                    .client
                    .get(record_url.as_str())
                    .header(header::AUTHORIZATION, format!("Bearer {}", server.token))
                    .send()
                    .await
                {
                    Ok(resp) => {
                        if !resp.status().is_success() {
                            error!(
                                stream = %stream_id,
                                status = %resp.status(),
                                "record status request failed"
                            );
                            false
                        } else {
                            match resp.json::<api::recorder::RecordStatusResponse>().await {
                                Ok(v) => v.recording,
                                Err(e) => {
                                    error!(stream = %stream_id, error = ?e, "parse record status failed");
                                    false
                                }
                            }
                        }
                    }
                    Err(_) => false,
                };

                if !is_recording {
                    let requested_ts = crate::utils::timestamp_dir();
                    let base_dir = if base_prefix.is_empty() {
                        None
                    } else {
                        Some(format!("{base_prefix}/{requested_ts}"))
                    };
                    let body = api::recorder::StartRecordRequest {
                        base_dir,
                        ..Default::default()
                    };
                    let start_url = format!(
                        "{}{}",
                        server.url.trim_end_matches('/'),
                        api::path::record(&stream_id)
                    );
                    let resp = state
                        .client
                        .post(start_url)
                        .header(header::AUTHORIZATION, format!("Bearer {}", server.token))
                        .json(&body)
                        .send()
                        .await;

                    if let Ok(r) = resp {
                        if r.status().is_success() {
                            // Prefer server-returned metadata, fallback to deterministic values
                            let fallback_mpd_path = if let Some(prefix) = &body.base_dir {
                                format!("{prefix}/manifest.mpd")
                            } else {
                                format!("{stream_id}/{requested_ts}/manifest.mpd")
                            };

                            let mut record_ts = String::new();
                            let mut mpd_path = fallback_mpd_path;

                            if let Ok(v) = r.json::<api::recorder::StartRecordResponse>().await {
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
                                tracing::error!("{}", err);
                            }
                        } else {
                            let status = r.status();
                            let text = r.text().await.unwrap_or_default();
                            error!(
                                stream = %stream_id,
                                %status,
                                body = %text,
                                "record start failed"
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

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

/// Rotate recordings when they exceed the configured max duration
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

        let _ = do_auto_record_rotate(state.clone(), &leader).await;
    }
}

/// Pull recording index from liveion nodes and ack after syncing to DB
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
        let _ = do_record_sync(state.clone(), &leader).await;
    }
}

async fn do_record_sync(mut state: AppState, leader: &LeaderState) -> Result<()> {
    let servers = state.storage.nodes().await;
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

        let url = format!(
            "{}{}",
            server.url.trim_end_matches('/'),
            api::path::recordings()
        );
        let resp = match state
            .client
            .get(url)
            .header(header::AUTHORIZATION, format!("Bearer {}", server.token))
            .query(&req)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                warn!(node = %server.alias, error = ?e, "record_sync pull failed");
                continue;
            }
        };

        if !resp.status().is_success() {
            warn!(
                node = %server.alias,
                status = %resp.status(),
                "record_sync pull failed"
            );
            continue;
        }

        let pull = match resp.json::<api::recorder::PullRecordingsResponse>().await {
            Ok(v) => v,
            Err(e) => {
                warn!(node = %server.alias, error = ?e, "record_sync parse failed");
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

        for session in pull.sessions.iter() {
            let record = if let Some(id) = session.id.as_ref()
                && !id.trim().is_empty()
            {
                id.clone()
            } else {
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
                &record,
                &session.mpd_path,
            )
            .await
            {
                error!("{}", err);
                continue;
            }

            ack_records.push(RecordingKey {
                stream: session.stream.clone(),
                record,
            });
        }

        let mut should_advance = false;

        if ack_records.is_empty() {
            should_advance = pull.last_ts.is_some();
        } else {
            let ack_url = format!(
                "{}{}",
                server.url.trim_end_matches('/'),
                api::path::recordings_ack()
            );
            let ack_req = AckRecordingsRequest {
                records: ack_records,
            };
            match state
                .client
                .patch(ack_url)
                .header(header::AUTHORIZATION, format!("Bearer {}", server.token))
                .json(&ack_req)
                .send()
                .await
            {
                Ok(r) if r.status().is_success() => {
                    should_advance = true;
                }
                Ok(r) => {
                    warn!(
                        node = %server.alias,
                        status = %r.status(),
                        "record_sync ack failed"
                    );
                }
                Err(e) => {
                    warn!(node = %server.alias, error = ?e, "record_sync ack failed");
                }
            }

            if should_advance {
                let delete_url = format!(
                    "{}{}",
                    server.url.trim_end_matches('/'),
                    api::path::recordings_delete()
                );
                let delete_req = DeleteRecordingsRequest {
                    records: ack_req.records,
                    // Index-sync only: file retention stays with the node's
                    // own policy, not the cluster sync pass.
                    delete_files: false,
                };
                match state
                    .client
                    .delete(delete_url)
                    .header(header::AUTHORIZATION, format!("Bearer {}", server.token))
                    .json(&delete_req)
                    .send()
                    .await
                {
                    Ok(r) if r.status().is_success() => {}
                    Ok(r) => {
                        warn!(
                            node = %server.alias,
                            status = %r.status(),
                            "record_sync delete failed"
                        );
                    }
                    Err(e) => {
                        warn!(node = %server.alias, error = ?e, "record_sync delete failed");
                    }
                }
            }
        }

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

async fn do_auto_record_rotate(mut state: AppState, leader: &LeaderState) -> Result<()> {
    let patterns = state.config.auto_record.auto_streams.clone();
    if patterns.is_empty() {
        return Ok(());
    }

    let streams = state.storage.stream_all().await; // HashMap<stream, Vec<alias>>
    let base_prefix = state.config.auto_record.base_prefix.clone();
    let map_server = state.storage.get_map_server();

    // Build new timestamp-based prefix for the next recording window
    let requested_ts = crate::utils::timestamp_dir();
    let base_dir = if base_prefix.is_empty() {
        None
    } else {
        Some(format!("{base_prefix}/{requested_ts}"))
    };

    for (stream_id, aliases) in streams.iter() {
        if state.cancel.is_cancelled() || !leader.is_valid() {
            return Ok(());
        }
        if !should_record(&patterns, stream_id) {
            continue;
        }

        // Stop recording on all nodes where it's active, remembering its track selection
        let mut active_tracks: Option<(bool, bool)> = None;
        for alias in aliases {
            if let Some(server) = map_server.get(alias) {
                let record_url = format!(
                    "{}{}",
                    server.url.trim_end_matches('/'),
                    api::path::record(stream_id)
                );
                let status = match state
                    .client
                    .get(record_url.as_str())
                    .header(header::AUTHORIZATION, format!("Bearer {}", server.token))
                    .send()
                    .await
                {
                    Ok(resp) => resp
                        .json::<api::recorder::RecordStatusResponse>()
                        .await
                        .ok(),
                    Err(_) => None,
                };

                if let Some(status) = status
                    && status.recording
                {
                    if active_tracks.is_none() && (status.audio.is_some() || status.video.is_some())
                    {
                        let audio = status.audio.unwrap_or(true);
                        let video = status.video.unwrap_or(true);
                        if audio || video {
                            active_tracks = Some((audio, video));
                        }
                    }
                    let _ = state
                        .client
                        .delete(record_url)
                        .header(header::AUTHORIZATION, format!("Bearer {}", server.token))
                        .send()
                        .await;
                }
            }
        }

        // Start new recording on the preferred node (first alias or any available)
        let target_server = if let Some(first_alias) = aliases.first() {
            map_server.get(first_alias).cloned()
        } else {
            state.storage.get_cluster().first().cloned()
        };

        if let Some(server) = target_server {
            let url = format!("{}{}", server.url, api::path::record(stream_id));
            let (audio, video) = active_tracks.unwrap_or((true, true));
            let body = api::recorder::StartRecordRequest {
                base_dir: base_dir.clone(),
                audio,
                video,
            };
            let resp = state
                .client
                .post(url)
                .header(header::AUTHORIZATION, format!("Bearer {}", server.token))
                .json(&body)
                .send()
                .await;

            if let Ok(r) = resp
                && r.status().is_success()
            {
                let fallback_mpd_path = if let Some(prefix) = &body.base_dir {
                    format!("{prefix}/manifest.mpd")
                } else {
                    format!("{stream_id}/{requested_ts}/manifest.mpd")
                };

                let mut record_ts = String::new();
                let mut mpd_path = fallback_mpd_path;

                if let Ok(v) = r.json::<api::recorder::StartRecordResponse>().await {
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

                // Upsert index
                if let Err(err) = RecordingsIndexService::upsert(
                    state.database.get_connection(),
                    stream_id,
                    &record_ts,
                    &mpd_path,
                )
                .await
                {
                    tracing::error!("{}", err);
                };
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(alias: &str, url: &str) -> Server {
        Server {
            alias: alias.to_string(),
            url: url.to_string(),
            ..Default::default()
        }
    }

    fn maps() -> (HashMap<String, Server>, HashMap<String, Server>) {
        let cloud = server("cloud", "http://127.0.0.1:7782");
        let map_server = HashMap::from([("cloud".to_string(), cloud.clone())]);
        let map_url_server = HashMap::from([(cloud.url.clone(), cloud)]);
        (map_server, map_url_server)
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn replacing_drained_cascade_destination_retains_then_reaps_old_hop() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let deleted = Arc::new(AtomicUsize::new(0));
        let deleted_handler = deleted.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_addr = listener.local_addr().unwrap();
        let source_server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route(
                    "/session/room/hop-old",
                    axum::routing::delete(move || {
                        let deleted = deleted_handler.clone();
                        async move {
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
        let storage = crate::store::Storage::new(reqwest::Client::new());
        for (alias, url, accepting) in [
            ("src", format!("http://{source_addr}"), true),
            ("old", "http://127.0.0.1:9".into(), false),
            ("new", "http://127.0.0.1:10".into(), true),
        ] {
            let mut node = Node::new(
                String::new(),
                crate::store::NodeKind::Static,
                url,
                crate::config::UpdateMode::Sse,
            );
            node.online = true;
            node.accepting = accepting;
            node.sub_max = Some(10);
            storage
                .get_map_nodes_mut()
                .write()
                .unwrap()
                .insert(alias.into(), node);
        }

        let session = |id: &str, target_url: Option<String>| api::response::Session {
            id: id.into(),
            created_at: 1,
            leave_at: 0,
            state: api::response::RTCPeerConnectionState::Connected,
            cascade: target_url.map(|target_url| api::response::CascadeInfo {
                source_url: None,
                target_url: Some(target_url),
                session_url: None,
            }),
            has_data_channel: false,
            stats: Default::default(),
        };
        let source_stream = Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session("publisher", None)],
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session(
                    "hop-old",
                    Some("http://liveman/api/whip/old/room".into()),
                )],
            },
            codecs: vec![],
            provisioned: false,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        };
        let mut old_stream = source_stream.clone();
        old_stream.publish.sessions.clear();
        old_stream.subscribe.sessions = vec![session("viewer-old", None)];
        storage
            .update_snapshot("src", vec![source_stream])
            .await
            .unwrap();
        storage.cascade_intent_insert(CascadeIntent::new(
            "room".into(),
            "src".into(),
            "old".into(),
        ));

        #[cfg(feature = "usage")]
        let usage = crate::usage::Meter::open(&config.usage, database.connection.clone())
            .await
            .unwrap();
        let state = crate::AppState {
            #[cfg(feature = "usage")]
            usage,
            config,
            client: reqwest::Client::new(),
            cluster: crate::service::cluster_state::ClusterState::new(database.connection.clone()),
            storage,
            database,
            cancel: tokio_util::sync::CancellationToken::new(),
            whep_locks: crate::WhepAdmissionLocks::default(),
            #[cfg(feature = "recorder")]
            file_storage: None,
        };

        let destination = crate::route::cascade::cascade_new_node(
            state.clone(),
            vec![state.storage.server_by_alias("src").unwrap()],
            "room".into(),
        )
        .await
        .unwrap();
        assert_eq!(destination.alias, "new");

        state
            .storage
            .update_snapshot("old", vec![old_stream])
            .await
            .unwrap();
        do_cascade_check(state.clone()).await.unwrap();
        assert_eq!(deleted.load(Ordering::SeqCst), 0);

        state.storage.update_snapshot("old", vec![]).await.unwrap();
        do_cascade_check(state).await.unwrap();
        source_server.abort();
        assert_eq!(deleted.load(Ordering::SeqCst), 1);
    }

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn superseded_hops_reap_when_old_dst_offline_or_source_gone() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        let src_deleted = Arc::new(AtomicUsize::new(0));
        let src_deleted_handler = src_deleted.clone();
        let src_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let src_addr = src_listener.local_addr().unwrap();
        let src_server = tokio::spawn(async move {
            axum::serve(
                src_listener,
                axum::Router::new().route(
                    "/session/room/hop-old",
                    axum::routing::delete(move || {
                        let deleted = src_deleted_handler.clone();
                        async move {
                            deleted.fetch_add(1, Ordering::SeqCst);
                            http::StatusCode::NO_CONTENT
                        }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let old_calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let old_session_calls = old_calls.clone();
        let old_stream_calls = old_calls.clone();
        let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_addr = old_listener.local_addr().unwrap();
        let old_server = tokio::spawn(async move {
            axum::serve(
                old_listener,
                axum::Router::new()
                    .route(
                        "/session/room/hop-old-pull",
                        axum::routing::delete(move || {
                            let calls = old_session_calls.clone();
                            async move {
                                calls.lock().unwrap().push("session".into());
                                http::StatusCode::NO_CONTENT
                            }
                        }),
                    )
                    .route(
                        "/api/streams/room",
                        axum::routing::delete(move || {
                            let calls = old_stream_calls.clone();
                            async move {
                                calls.lock().unwrap().push("stream".into());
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
        let storage = crate::store::Storage::new(reqwest::Client::new());
        for (alias, url, online) in [
            ("src", format!("http://{src_addr}"), true),
            ("old", format!("http://{old_addr}"), false),
            ("new", "http://127.0.0.1:10".into(), true),
        ] {
            let mut node = Node::new(
                String::new(),
                crate::store::NodeKind::Static,
                url,
                crate::config::UpdateMode::Sse,
            );
            node.online = online;
            node.accepting = alias != "old";
            storage
                .get_map_nodes_mut()
                .write()
                .unwrap()
                .insert(alias.into(), node);
        }

        let session =
            |id: &str, cascade: Option<api::response::CascadeInfo>| api::response::Session {
                id: id.into(),
                created_at: 1,
                leave_at: 0,
                state: api::response::RTCPeerConnectionState::Connected,
                cascade,
                has_data_channel: false,
                stats: Default::default(),
            };
        let source_stream = Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session("publisher", None)],
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session(
                    "hop-old",
                    Some(api::response::CascadeInfo {
                        source_url: None,
                        target_url: Some("http://liveman/api/whip/old/room".into()),
                        session_url: None,
                    }),
                )],
            },
            codecs: vec![],
            provisioned: false,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        };
        let mut stale_old_stream = source_stream.clone();
        stale_old_stream.publish.sessions.clear();
        stale_old_stream.subscribe.sessions = vec![session("viewer-old", None)];
        storage
            .update_snapshot("src", vec![source_stream])
            .await
            .unwrap();
        storage
            .update_snapshot("old", vec![stale_old_stream])
            .await
            .unwrap();
        storage.cascade_intent_insert(CascadeIntent::new(
            "room".into(),
            "src".into(),
            "new".into(),
        ));

        #[cfg(feature = "usage")]
        let usage = crate::usage::Meter::open(&config.usage, database.connection.clone())
            .await
            .unwrap();
        let state = crate::AppState {
            #[cfg(feature = "usage")]
            usage,
            config,
            client: reqwest::Client::new(),
            cluster: crate::service::cluster_state::ClusterState::new(database.connection.clone()),
            storage,
            database,
            cancel: tokio_util::sync::CancellationToken::new(),
            whep_locks: crate::WhepAdmissionLocks::default(),
            #[cfg(feature = "recorder")]
            file_storage: None,
        };

        // Part A: offline old destination's stale viewer snapshot must not keep
        // the superseded push hop alive on the online source.
        do_cascade_check(state.clone()).await.unwrap();
        assert_eq!(src_deleted.load(Ordering::SeqCst), 1);

        // Part B: once the source stops hosting `room`, an untracked/superseded
        // pull hop with zombie viewers must be reaped and deleted outright,
        // never re-adopted into cascade_intents.
        state.storage.cascade_intent_remove("room");
        state.storage.node_set_online("old", true, None);
        state.storage.update_snapshot("src", vec![]).await.unwrap();
        let old_pull_stream = Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session(
                    "hop-old-pull",
                    Some(api::response::CascadeInfo {
                        source_url: Some(format!("http://{src_addr}/whep/room")),
                        target_url: None,
                        session_url: Some(format!("http://{src_addr}/session/room/src-sub")),
                    }),
                )],
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session("zombie-viewer", None)],
            },
            codecs: vec![],
            provisioned: false,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        };
        state
            .storage
            .update_snapshot("old", vec![old_pull_stream])
            .await
            .unwrap();

        do_cascade_check(state.clone()).await.unwrap();
        src_server.abort();
        old_server.abort();

        assert!(state.storage.cascade_intent_get("room").is_none());
        assert_eq!(
            *old_calls.lock().unwrap(),
            vec!["session".to_string(), "stream".to_string()]
        );
    }

    #[test]
    fn resolve_pinned_push_target_by_alias() {
        let (map_server, map_url_server) = maps();
        let (node, stream, form) = resolve_cascade_target(
            "http://127.0.0.1:8890/api/whip/cloud/cam0",
            &map_server,
            &map_url_server,
        )
        .unwrap();
        assert_eq!(node.alias, "cloud");
        assert_eq!(stream, "cam0");
        assert_eq!(form, CascadeUrlForm::Pinned);
    }

    #[test]
    fn resolve_direct_push_target_by_origin() {
        let (map_server, map_url_server) = maps();
        let (node, stream, form) = resolve_cascade_target(
            "http://127.0.0.1:7782/whip/cam0",
            &map_server,
            &map_url_server,
        )
        .unwrap();
        assert_eq!(node.alias, "cloud");
        assert_eq!(stream, "cam0");
        assert_eq!(form, CascadeUrlForm::Direct);
    }

    #[test]
    fn resolve_pull_source_by_origin() {
        let (map_server, map_url_server) = maps();
        let (node, stream, form) = resolve_cascade_target(
            "http://127.0.0.1:7782/whep/cam0",
            &map_server,
            &map_url_server,
        )
        .unwrap();
        assert_eq!(node.alias, "cloud");
        assert_eq!(stream, "cam0");
        assert_eq!(form, CascadeUrlForm::Direct);
    }

    #[test]
    fn resolve_unknown_target_returns_none() {
        let (map_server, map_url_server) = maps();
        assert!(
            resolve_cascade_target(
                "http://127.0.0.1:8890/api/whip/ghost/cam0",
                &map_server,
                &map_url_server,
            )
            .is_none()
        );
        assert!(
            resolve_cascade_target(
                "http://9.9.9.9:7782/whip/cam0",
                &map_server,
                &map_url_server,
            )
            .is_none()
        );
    }
}
