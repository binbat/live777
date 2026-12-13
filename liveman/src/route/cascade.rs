use std::collections::HashSet;
use std::time::{Duration, Instant};

use tracing::{error, info};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;

use crate::config::CascadeMode;
use crate::route::utils::{CascadeIssueError, cascade_pull, cascade_push, session_delete};
use crate::store::{CascadeIntent, Server};
use crate::{AppState, error::AppError, result::Result};

/// First retry delay after a failed (or unconfirmed) cascade issue; doubles
/// per attempt up to `CASCADE_RETRY_MAX` — same pacing as liveion's source
/// and target supervisors.
const CASCADE_RETRY_INITIAL: Duration = Duration::from_secs(5);
const CASCADE_RETRY_MAX: Duration = Duration::from_secs(60);
/// How often the supervisor re-evaluates intents between notifications.
const SUPERVISOR_TICK: Duration = Duration::from_millis(500);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PutCascadeIntent {
    source_node: String,
    #[serde(default)]
    recording_required: Option<bool>,
}

pub async fn put_intent(
    State(mut state): State<AppState>,
    Path((stream, destination)): Path<(String, String)>,
    Json(request): Json<PutCascadeIntent>,
) -> Result<StatusCode> {
    if request.source_node == destination {
        return Err(AppError::NoAvailableNode);
    }
    state.storage.nodes().await;
    let nodes = state.storage.get_map_nodes();
    for alias in [&request.source_node, &destination] {
        let Some(node) = nodes.get(alias) else {
            return Err(AppError::UnknownNode);
        };
        if !node.online {
            return Err(AppError::NodeUnhealthy);
        }
    }
    state
        .cluster
        .put_cascade_intent(
            &stream,
            &request.source_node,
            &destination,
            request.recording_required,
        )
        .await?;
    if state
        .storage
        .cascade_intent_get(&stream, &destination)
        .is_none()
    {
        state.storage.cascade_intent_insert(CascadeIntent::new(
            stream.clone(),
            request.source_node,
            destination.clone(),
        ));
    } else {
        state.storage.cascade_intent_demand(&stream, &destination);
    }
    if let Some(required) = request.recording_required {
        state
            .storage
            .cascade_intent_recording_required(&stream, &destination, required);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn release_recording(
    State(state): State<AppState>,
    Path((stream, destination)): Path<(String, String)>,
) -> Result<StatusCode> {
    state
        .cluster
        .set_cascade_recording_required(&stream, &destination, false)
        .await?;
    state
        .storage
        .cascade_intent_recording_required(&stream, &destination, false);
    Ok(StatusCode::NO_CONTENT)
}

/// A topology-controlled WHEP can arrive immediately after its cascade
/// intent. Give the supervisor a bounded window to materialize the stream on
/// the pinned destination instead of returning a transient 404 to the client.
pub async fn wait_for_destination_stream(state: &mut AppState, stream: &str, destination: &str) {
    if state
        .storage
        .cascade_intent_get(stream, destination)
        .is_none()
    {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if state
            .storage
            .info_get(destination.to_string())
            .await
            .is_ok_and(|streams| {
                streams.iter().any(|info| {
                    info.id == stream
                        && info.publish.sessions.iter().any(|session| {
                            session.state == api::response::RTCPeerConnectionState::Connected
                        })
                })
            })
        {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Called from the WHEP path when every node hosting the stream is full.
/// Records (or reuses) a cascade *intent* and returns the destination node
/// the viewer should be proxied to; the supervisor establishes the actual
/// hop asynchronously.
pub async fn cascade_new_node(
    mut state: AppState,
    nodes: Vec<Server>,
    stream: String,
) -> Result<Server> {
    let hosting: HashSet<&str> = nodes.iter().map(|node| node.alias.as_str()).collect();
    // Reuse only a destination whose hop is still being established. If its
    // stream is already in `nodes`, that destination participated in the
    // failed capacity check and a new destination is required.
    if let Some(intent) = state
        .storage
        .cascade_intents_for_stream(&stream)
        .into_iter()
        .find(|intent| !hosting.contains(intent.dst.as_str()))
    {
        // A viewer just arrived: that's demand — reopen the supervisor's
        // no-viewers gates so the hop is (re)established immediately instead
        // of waiting out the idle reaper.
        state.storage.cascade_intent_demand(&stream, &intent.dst);
        return state
            .storage
            .get_map_server()
            .get(&intent.dst)
            .cloned()
            .ok_or(AppError::NoAvailableNode);
    }

    let mut all = state.storage.nodes().await;
    state.storage.filter_online(&mut all);
    let set_all: HashSet<Server> = all.into_iter().collect();
    let set_src: HashSet<Server> = nodes.clone().into_iter().collect();

    let server_src = nodes.first().unwrap().clone();
    let server_dst = pick_cascade_target(&set_all, &set_src).ok_or(AppError::NoAvailableNode)?;

    info!(
        "cascade intent: stream {}, from: {:?}, to: {:?}",
        stream, server_src, server_dst
    );
    state
        .cluster
        .put_cascade_intent(&stream, &server_src.alias, &server_dst.alias, None)
        .await?;
    state.storage.cascade_intent_insert(CascadeIntent::new(
        stream,
        server_src.alias,
        server_dst.alias.clone(),
    ));
    Ok(server_dst)
}

/// Pick the cascade destination among the nodes that do not host the stream
/// yet: the one with the largest subscriber capacity (`sub_max` comes from
/// the node's `[[nodes]] sub_max` config), ties broken by alias so the
/// choice is deterministic across calls. `sub_max = 0` nodes never serve a
/// viewer directly (the catch-all `[[node_rules]]` idiom for unrecognized
/// nodes), so they are pointless as cascade destinations too.
fn pick_cascade_target(set_all: &HashSet<Server>, set_src: &HashSet<Server>) -> Option<Server> {
    set_all
        .difference(set_src)
        .filter(|s| s.sub_max > 0)
        .max_by(|a, b| a.sub_max.cmp(&b.sub_max).then(a.alias.cmp(&b.alias)))
        .cloned()
}

fn retry_delay(attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(10);
    (CASCADE_RETRY_INITIAL * 2u32.pow(shift)).min(CASCADE_RETRY_MAX)
}

/// What the supervisor loop should do with an intent after a pass.
enum IntentOutcome {
    /// Write the (possibly mutated) intent back, if it still exists.
    Keep,
    /// Remove the intent entirely (one of its nodes is gone).
    Dropped,
}

fn issue_error_is_terminal(error: &CascadeIssueError, was_healthy: bool) -> bool {
    was_healthy && matches!(error, CascadeIssueError::SourceStreamGone)
}

/// Keeps every cascade intent's actual hop converged to the desired state:
/// (re)issues the cascade with exponential backoff while the destination
/// lacks a connected publisher for the stream, and runs the one-time
/// `close_other_sub` cleanup when the hop first establishes. Health is read
/// from the SSE/poll-fed storage snapshots — no extra HTTP probing.
///
/// Intents are supervised concurrently: node calls have no bounded latency
/// of their own, and one stalled node must not freeze the convergence of
/// every other intent cluster-wide.
pub async fn cascade_supervisor(state: AppState) {
    let notify = state.storage.cascade_notify_waiter();
    loop {
        tokio::select! {
            _ = notify.notified() => {}
            _ = tokio::time::sleep(SUPERVISOR_TICK) => {}
        }
        let mut set = tokio::task::JoinSet::new();
        for intent in state.storage.cascade_intents() {
            let state = state.clone();
            set.spawn(async move {
                let mut intent = intent;
                let outcome = supervise_intent(&state, &mut intent).await;
                (intent, outcome)
            });
        }
        while let Some(joined) = set.join_next().await {
            let Ok((intent, outcome)) = joined else {
                continue;
            };
            match outcome {
                // Compare-and-store: an intent removed mid-pass (idle
                // teardown, node gone) stays removed.
                IntentOutcome::Keep => state.storage.cascade_intent_update(intent),
                IntentOutcome::Dropped => {
                    if let Err(error) = state
                        .cluster
                        .remove_cascade_intent(&intent.stream, &intent.dst)
                        .await
                    {
                        error!(?error, "failed to remove dropped shared cascade intent");
                        continue;
                    }
                    state
                        .storage
                        .cascade_intent_remove(&intent.stream, &intent.dst);
                }
            }
        }
    }
}

async fn supervise_intent(state: &AppState, intent: &mut CascadeIntent) -> IntentOutcome {
    let map_server = state.storage.get_map_server();
    let (src, dst) = match (map_server.get(&intent.src), map_server.get(&intent.dst)) {
        (Some(src), Some(dst)) => (src.clone(), dst.clone()),
        // A node is gone: drop the intent. The hop (if any) dies with the
        // node's own session cleanup, and a future viewer re-triggers a
        // fresh cascade onto a live node.
        _ => {
            info!(
                "cascade intent dropped (node gone): stream {}, {} -> {}",
                intent.stream, intent.src, intent.dst
            );
            return IntentOutcome::Dropped;
        }
    };

    let mut storage = state.storage.clone();
    let (healthy, has_viewers) = match storage.info_get(dst.alias.clone()).await {
        Ok(streams) => match streams.iter().find(|s| s.id == intent.stream) {
            Some(s) => (
                s.publish
                    .sessions
                    .iter()
                    .any(|p| p.state == api::response::RTCPeerConnectionState::Connected),
                s.subscribe
                    .sessions
                    .iter()
                    .any(|x| x.state != api::response::RTCPeerConnectionState::Closed),
            ),
            None => (false, false),
        },
        Err(_) => (false, false),
    };

    if healthy {
        intent.attempts = 0;
        intent.next_attempt = Instant::now();
        intent.was_healthy = true;
        if !intent.subs_closed && state.config.cascade.close_other_sub {
            match state.config.cascade.mode {
                CascadeMode::Pull => {
                    // Pull mode: the destination's outgoing pull arrives at
                    // the source as an unmarked, ordinary subscriber. Learn
                    // the hop's source-side session id from the
                    // destination's publish session (`cascade.session_url`)
                    // so the cleanup spares the hop itself. If that lookup
                    // fails transiently, skip the cleanup and leave
                    // `subs_closed` unset so a later healthy pass retries —
                    // running it blind would delete the hop's own source
                    // session along with the real subscribers.
                    let mut hops = HashSet::new();
                    for sibling in state.storage.cascade_intents_for_stream(&intent.stream) {
                        let Some(sibling_dst) = map_server.get(&sibling.dst).cloned() else {
                            continue;
                        };
                        if let Some(hop) =
                            hop_session_on_source(state.client.clone(), sibling_dst, &intent.stream)
                                .await
                        {
                            hops.insert(hop);
                        }
                    }
                    if !hops.is_empty() {
                        cascade_close_other_sub(state.clone(), src, intent.stream.clone(), hops)
                            .await;
                        intent.subs_closed = true;
                    }
                }
                // Push mode needs nothing: the source marks its own outgoing
                // push session.
                CascadeMode::Push => {
                    cascade_close_other_sub(
                        state.clone(),
                        src,
                        intent.stream.clone(),
                        HashSet::new(),
                    )
                    .await;
                    intent.subs_closed = true;
                }
            }
        }
        return IntentOutcome::Keep;
    }

    // Nobody is watching the destination and the hop was healthy before its
    // death (its death dropped everyone): do not re-establish it. The idle
    // reaper owns the teardown; a viewer showing up later clears the idle
    // mark and resumes the hop here. Keying off `was_healthy` instead of
    // `attempts` keeps the gate closed after a healthy observation reset
    // the counter — otherwise a dead hop would be rebuilt exactly once into
    // a viewer-less stream and thrash with the destination's
    // auto_delete_whep.
    if intent.was_healthy && !has_viewers && !intent.recording_required {
        return IntentOutcome::Keep;
    }

    if Instant::now() < intent.next_attempt {
        return IntentOutcome::Keep;
    }
    let mode = state.config.cascade.mode.clone();
    let result: std::result::Result<(), CascadeIssueError> = match mode {
        CascadeMode::Push => {
            cascade_push(
                state.config.http.public.clone(),
                // Push re-enters liveman through its protected alias-pinned
                // WHIP proxy. `auth.tokens` are equivalent accepted static
                // credentials; the first is the service identity used by
                // internal cascade clients.
                state.config.auth.tokens.first().cloned(),
                state.client.clone(),
                src.clone(),
                dst.clone(),
                intent.stream.clone(),
            )
            .await
        }
        CascadeMode::Pull => cascade_pull(
            state.client.clone(),
            src.clone(),
            dst.clone(),
            intent.stream.clone(),
        )
        .await
        .map_err(CascadeIssueError::Other),
    };
    match result {
        Ok(()) => {
            intent.attempts += 1;
            intent.next_attempt = Instant::now() + retry_delay(intent.attempts);
            info!(
                "cascade {:?} issued: stream {}, {} -> {} (attempt {})",
                mode, intent.stream, intent.src, intent.dst, intent.attempts
            );
        }
        Err(error) if issue_error_is_terminal(&error, intent.was_healthy) => {
            info!(
                "cascade intent completed (source stream gone): stream {}, {} -> {}",
                intent.stream, intent.src, intent.dst
            );
            return IntentOutcome::Dropped;
        }
        Err(error) => {
            intent.attempts += 1;
            intent.next_attempt = Instant::now() + retry_delay(intent.attempts);
            error!(
                "cascade {:?} issue error: stream {}, {} -> {}: {} (retry in {:?})",
                mode,
                intent.stream,
                intent.src,
                intent.dst,
                error,
                retry_delay(intent.attempts)
            );
        }
    }
    IntentOutcome::Keep
}

/// Find the session id that a pull-mode cascade created on the source node.
/// The destination's publish session records the upstream WHEP session URL
/// (`cascade.session_url`, e.g. `http://edge0:7780/session/cam0/<uuid>`),
/// whose last path segment is that session id.
async fn hop_session_on_source(
    client: reqwest::Client,
    server_dst: Server,
    stream: &str,
) -> Option<String> {
    let url = format!("{}{}", server_dst.url, api::path::streams(""));
    let mut req = client.get(url);
    if !server_dst.token.is_empty() {
        req = req.header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", server_dst.token),
        );
    }
    let body = req.send().await.ok()?.text().await.ok()?;
    let streams: Vec<api::response::Stream> = serde_json::from_str(&body).ok()?;
    let stream_info = streams.into_iter().find(|s| s.id == stream)?;
    let session_url = stream_info
        .publish
        .sessions
        .into_iter()
        .next()?
        .cascade
        .and_then(|c| c.session_url)?;
    hop_session_id(&session_url).map(str::to_string)
}

fn hop_session_id(session_url: &str) -> Option<&str> {
    session_url.rsplit('/').next().filter(|s| !s.is_empty())
}

async fn cascade_close_other_sub(
    mut state: AppState,
    server: Server,
    stream: String,
    known_hop_sessions: HashSet<String>,
) {
    match state.storage.info_get(server.clone().alias).await {
        Ok(streams) => {
            for stream_info in streams.into_iter() {
                if stream_info.id == stream {
                    for sub_info in stream_info.subscribe.sessions.into_iter() {
                        // A hop is either self-marked by the node (push mode)
                        // or identified by liveman (pull mode, see above).
                        let is_hop = sub_info.cascade.is_some()
                            || known_hop_sessions.contains(sub_info.id.as_str());
                        if is_hop {
                            info!("Skip. Is cascade hop: {:?}", sub_info.id);
                        } else {
                            match session_delete(
                                state.client.clone(),
                                server.clone(),
                                stream.clone(),
                                sub_info.id,
                            )
                            .await
                            {
                                Ok(_) => {}
                                Err(e) => error!("cascade close other sub error: {:?}", e),
                            }
                        }
                    }
                }
            }
        }
        Err(e) => error!("cascade don't closed other sub: {:?}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(alias: &str, sub_max: u16) -> Server {
        Server {
            alias: alias.to_string(),
            sub_max,
            ..Default::default()
        }
    }

    #[test]
    fn pick_target_prefers_largest_sub_max() {
        let all: HashSet<_> = [
            server("edge0", 1),
            server("edge1", 1),
            server("cloud", u16::MAX),
        ]
        .into_iter()
        .collect();
        let src: HashSet<_> = [server("edge0", 1)].into_iter().collect();
        let target = pick_cascade_target(&all, &src).unwrap();
        assert_eq!(target.alias, "cloud");
    }

    #[test]
    fn pick_target_tie_breaks_by_alias() {
        let all: HashSet<_> = [server("b", 10), server("a", 10), server("src", 1)]
            .into_iter()
            .collect();
        let src: HashSet<_> = [server("src", 1)].into_iter().collect();
        let target = pick_cascade_target(&all, &src).unwrap();
        assert_eq!(target.alias, "b");
    }

    #[test]
    fn pick_target_none_when_every_node_hosts_the_stream() {
        let all: HashSet<_> = [server("edge0", 1)].into_iter().collect();
        let src = all.clone();
        assert!(pick_cascade_target(&all, &src).is_none());
    }

    #[test]
    fn pick_target_skips_sub_max_zero_nodes() {
        // The catch-all `[[node_rules]]` idiom gives unrecognized nodes
        // sub_max = 0: they may publish but must never serve a viewer, so a
        // cascade must not land on them either.
        let all: HashSet<_> = [server("edge0", 1), server("stranger", 0)]
            .into_iter()
            .collect();
        let src: HashSet<_> = [server("edge0", 1)].into_iter().collect();
        assert!(pick_cascade_target(&all, &src).is_none());
    }

    #[test]
    fn hop_session_id_parses_last_path_segment() {
        assert_eq!(
            hop_session_id("http://127.0.0.1:7780/session/cam0/abc-123"),
            Some("abc-123")
        );
        assert_eq!(hop_session_id("/session/cam0/abc-123"), Some("abc-123"));
        assert_eq!(hop_session_id("http://127.0.0.1:7780/"), None);
    }

    #[test]
    fn retry_delay_doubles_with_cap() {
        assert_eq!(retry_delay(1), CASCADE_RETRY_INITIAL);
        assert_eq!(retry_delay(2), CASCADE_RETRY_INITIAL * 2);
        assert_eq!(retry_delay(3), CASCADE_RETRY_INITIAL * 4);
        assert_eq!(retry_delay(100), CASCADE_RETRY_MAX);
    }

    #[test]
    fn missing_source_is_terminal_only_after_the_hop_was_healthy() {
        assert!(issue_error_is_terminal(
            &CascadeIssueError::SourceStreamGone,
            true
        ));
        assert!(!issue_error_is_terminal(
            &CascadeIssueError::SourceStreamGone,
            false
        ));
        assert!(!issue_error_is_terminal(
            &CascadeIssueError::Other(anyhow::anyhow!("network")),
            true
        ));
    }
}
