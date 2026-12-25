use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use tracing::{error, info};

use crate::config::CascadeMode;
use crate::route::utils::{cascade_pull, cascade_push, session_delete};
use crate::store::{CascadeIntent, Server};
use crate::{AppState, error::AppError, result::Result};

/// First retry delay after a failed (or unconfirmed) cascade issue; doubles
/// per attempt up to `CASCADE_RETRY_MAX` — same pacing as liveion's source
/// and target supervisors.
const CASCADE_RETRY_INITIAL: Duration = Duration::from_secs(5);
const CASCADE_RETRY_MAX: Duration = Duration::from_secs(60);
/// How often the supervisor re-evaluates intents between notifications.
const SUPERVISOR_TICK: Duration = Duration::from_millis(500);

/// Called from the WHEP path when every node hosting the stream is full.
/// Records (or reuses) a cascade *intent* and returns the destination node
/// the viewer should be proxied to; the supervisor establishes the actual
/// hop asynchronously.
pub async fn cascade_new_node(
    mut state: AppState,
    nodes: Vec<Server>,
    stream: String,
) -> Result<Server> {
    crate::sync_node_policies(&state.cluster, &state.storage).await;
    // A stream cascades to at most one destination; an existing intent pins
    // the choice so rapid successive viewers never spawn duplicate hops.
    if let Some(intent) = state.storage.cascade_intent_get(&stream) {
        let map_nodes = state.storage.get_map_nodes();
        let map_server = state.storage.get_map_server();
        let reusable = map_nodes
            .get(&intent.dst)
            .is_some_and(|node| node.online && node.accepting)
            && map_server
                .get(&intent.dst)
                .is_some_and(|server| server.sub_max > 0);
        if reusable {
            // A viewer just arrived: that's demand — reopen the supervisor's
            // no-viewers gates so the hop is (re)established immediately instead
            // of waiting out the idle reaper.
            state.storage.cascade_intent_demand(&stream);
            return map_server
                .get(&intent.dst)
                .cloned()
                .ok_or(AppError::NoAvailableNode);
        }
        state.storage.cascade_intent_remove(&stream);
    }

    let mut all = state.storage.nodes().await;
    state.storage.filter_online(&mut all);
    state.storage.filter_accepting(&mut all);
    let set_all: HashSet<Server> = all.into_iter().collect();
    let set_src: HashSet<Server> = nodes.clone().into_iter().collect();

    let server_src = nodes.first().unwrap().clone();
    let server_dst = pick_cascade_target(&set_all, &set_src).ok_or(AppError::NoAvailableNode)?;

    info!(
        "cascade intent: stream {}, from: {:?}, to: {:?}",
        stream, server_src, server_dst
    );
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
            biased;
            _ = state.cancel.cancelled() => return,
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
        loop {
            let joined = tokio::select! {
                biased;
                _ = state.cancel.cancelled() => {
                    set.abort_all();
                    return;
                }
                joined = set.join_next() => joined,
            };
            let Some(joined) = joined else {
                break;
            };
            let Ok((intent, outcome)) = joined else {
                continue;
            };
            match outcome {
                // Compare-and-store: an intent removed mid-pass (idle
                // teardown, node gone) stays removed.
                IntentOutcome::Keep => state.storage.cascade_intent_update(intent),
                IntentOutcome::Dropped => {
                    state.storage.cascade_intent_remove(&intent.stream);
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
                    // the hop's source-side session id and any active sibling
                    // or superseded draining pull hops on the same source so
                    // cleanup never kills live cascade viewers. If any active
                    // hop's source session id cannot be resolved yet, leave
                    // `subs_closed` unset and retry on a later healthy pass.
                    if let Some(hops) =
                        collect_pull_hop_sessions_on_source(state, &src, &dst, &intent.stream).await
                    {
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
    if intent.was_healthy && !has_viewers {
        return IntentOutcome::Keep;
    }

    if Instant::now() < intent.next_attempt {
        return IntentOutcome::Keep;
    }
    let mode = state.config.cascade.mode.clone();
    let result = match mode {
        CascadeMode::Push => {
            cascade_push(
                state.config.http.public.clone(),
                state.client.clone(),
                src.clone(),
                dst.clone(),
                intent.stream.clone(),
            )
            .await
        }
        CascadeMode::Pull => {
            cascade_pull(
                state.client.clone(),
                src.clone(),
                dst.clone(),
                intent.stream.clone(),
            )
            .await
        }
    };
    intent.attempts += 1;
    intent.next_attempt = Instant::now() + retry_delay(intent.attempts);
    match result {
        Ok(()) => info!(
            "cascade {:?} issued: stream {}, {} -> {} (attempt {})",
            mode, intent.stream, intent.src, intent.dst, intent.attempts
        ),
        Err(e) => error!(
            "cascade {:?} issue error: stream {}, {} -> {}: {:?} (retry in {:?})",
            mode,
            intent.stream,
            intent.src,
            intent.dst,
            e,
            retry_delay(intent.attempts)
        ),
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
    let streams = fetch_node_streams(&client, &server_dst).await?;
    let stream_info = streams.into_iter().find(|s| s.id == stream)?;
    let session_url = stream_info
        .publish
        .sessions
        .into_iter()
        .find(|session| session.state != api::response::RTCPeerConnectionState::Closed)?
        .cascade
        .and_then(|c| c.session_url)?;
    hop_session_id(&session_url).map(str::to_string)
}

async fn fetch_node_streams(
    client: &reqwest::Client,
    server: &Server,
) -> Option<Vec<api::response::Stream>> {
    let url = format!(
        "{}{}",
        server.url.trim_end_matches('/'),
        api::path::streams("")
    );
    let mut req = client.get(url);
    if !server.token.is_empty() {
        req = req.header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", server.token),
        );
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.text().await.ok()?;
    serde_json::from_str(&body).ok()
}

fn stream_has_pull_hop_from_source(
    stream_info: &api::response::Stream,
    src_alias: &str,
    stream: &str,
    map_server: &HashMap<String, Server>,
    map_url_server: &HashMap<String, Server>,
) -> bool {
    stream_info.publish.sessions.iter().any(|publish| {
        publish.state != api::response::RTCPeerConnectionState::Closed
            && publish
                .cascade
                .as_ref()
                .and_then(|cascade| cascade.source_url.as_deref())
                .and_then(|url| {
                    crate::tick::resolve_cascade_target(url, map_server, map_url_server)
                })
                .is_some_and(|(resolved_src, resolved_stream, _)| {
                    resolved_src.alias == src_alias && resolved_stream == stream
                })
    })
}

async fn pull_hop_sessions_from_peer(
    client: &reqwest::Client,
    peer: &Server,
    stream: &str,
    src_alias: &str,
    map_server: &HashMap<String, Server>,
    map_url_server: &HashMap<String, Server>,
) -> Option<Vec<String>> {
    let streams = fetch_node_streams(client, peer).await?;
    let mut session_ids = Vec::new();
    for stream_info in streams.into_iter().filter(|s| s.id == stream) {
        for publish in stream_info.publish.sessions {
            if publish.state == api::response::RTCPeerConnectionState::Closed {
                continue;
            }
            let Some(cascade) = publish.cascade.as_ref() else {
                continue;
            };
            let resolves_to_src = cascade
                .source_url
                .as_deref()
                .and_then(|url| {
                    crate::tick::resolve_cascade_target(url, map_server, map_url_server)
                })
                .is_some_and(|(resolved_src, resolved_stream, _)| {
                    resolved_src.alias == src_alias && resolved_stream == stream
                });
            if !resolves_to_src {
                continue;
            }
            let session_url = cascade.session_url.as_deref()?;
            session_ids.push(hop_session_id(session_url)?.to_string());
        }
    }
    Some(session_ids)
}

/// Collect the source-side session IDs of `dst`'s own pull hop and any other
/// online peer's active pull hop pulling `(src, stream)`. Returns `None` if
/// `dst`'s own hop or any active peer hop cannot be resolved yet so cleanup
/// defers instead of disconnecting live cascade viewers.
async fn collect_pull_hop_sessions_on_source(
    state: &AppState,
    src: &Server,
    dst: &Server,
    stream: &str,
) -> Option<HashSet<String>> {
    let own_hop = hop_session_on_source(state.client.clone(), dst.clone(), stream).await?;
    let mut hops = HashSet::from([own_hop]);

    let map_server = state.storage.get_map_server();
    let map_url_server: HashMap<String, Server> = map_server
        .values()
        .map(|s| (s.url.trim_end_matches('/').to_string(), s.clone()))
        .collect();
    let map_nodes = state.storage.get_map_nodes();
    let all_streams = state.storage.clone().info_raw_all().await.ok()?;

    for (peer_alias, streams) in all_streams {
        if peer_alias == dst.alias || peer_alias == src.alias {
            continue;
        }
        if !map_nodes.get(&peer_alias).is_some_and(|node| node.online) {
            continue;
        }
        let has_snapshot_hop = streams
            .iter()
            .filter(|s| s.id == stream)
            .any(|stream_info| {
                stream_has_pull_hop_from_source(
                    stream_info,
                    &src.alias,
                    stream,
                    &map_server,
                    &map_url_server,
                )
            });
        if !has_snapshot_hop {
            continue;
        }
        let peer_server = map_server.get(&peer_alias)?;
        let peer_hops = pull_hop_sessions_from_peer(
            &state.client,
            peer_server,
            stream,
            &src.alias,
            &map_server,
            &map_url_server,
        )
        .await?;
        hops.extend(peer_hops);
    }

    Some(hops)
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

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn pull_close_other_sub_spares_superseded_draining_hop_and_closes_direct_viewer() {
        use std::sync::{Arc, Mutex};

        let deleted = Arc::new(Mutex::new(Vec::<String>::new()));
        let deleted_handler = deleted.clone();
        let src_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let src_addr = src_listener.local_addr().unwrap();
        let src_server = tokio::spawn(async move {
            axum::serve(
                src_listener,
                axum::Router::new().route(
                    "/session/room/{session}",
                    axum::routing::delete(
                        move |axum::extract::Path(session): axum::extract::Path<String>| {
                            let deleted = deleted_handler.clone();
                            async move {
                                deleted.lock().unwrap().push(session);
                                http::StatusCode::NO_CONTENT
                            }
                        },
                    ),
                ),
            )
            .await
            .unwrap();
        });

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
        let make_pull_stream = |pub_id: &str, hop_id: &str, viewer_id: &str| {
            let mut subscribe_sessions = Vec::new();
            if !viewer_id.is_empty() {
                subscribe_sessions.push(session(viewer_id, None));
            }
            api::response::Stream {
                id: "room".into(),
                created_at: 1,
                publish: api::response::PubSub {
                    leave_at: 0,
                    sessions: vec![session(
                        pub_id,
                        Some(api::response::CascadeInfo {
                            source_url: Some(format!("http://{src_addr}/whep/room")),
                            target_url: None,
                            session_url: Some(format!("http://{src_addr}/session/room/{hop_id}")),
                        }),
                    )],
                },
                subscribe: api::response::PubSub {
                    leave_at: 0,
                    sessions: subscribe_sessions,
                },
                codecs: vec![],
                provisioned: false,
                on_demand: false,
                stats: Default::default(),
                stats_scope: Default::default(),
                cables: vec![],
            }
        };

        let old_streams = vec![make_pull_stream("pub-old", "hop-old", "viewer-old")];
        let old_streams_resp = old_streams.clone();
        let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_addr = old_listener.local_addr().unwrap();
        let old_server = tokio::spawn(async move {
            axum::serve(
                old_listener,
                axum::Router::new().route(
                    "/api/streams/",
                    axum::routing::get(move || {
                        let body = old_streams_resp.clone();
                        async move { axum::Json(body) }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let new_streams = vec![make_pull_stream("pub-new", "hop-new", "viewer-new")];
        let new_streams_resp = new_streams.clone();
        let new_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let new_addr = new_listener.local_addr().unwrap();
        let new_server = tokio::spawn(async move {
            axum::serve(
                new_listener,
                axum::Router::new().route(
                    "/api/streams/",
                    axum::routing::get(move || {
                        let body = new_streams_resp.clone();
                        async move { axum::Json(body) }
                    }),
                ),
            )
            .await
            .unwrap();
        });

        let mut config = crate::config::Config::default();
        config.database.url = "sqlite::memory:".into();
        config.database.max_connections = 1;
        config.cascade.mode = CascadeMode::Pull;
        config.cascade.close_other_sub = true;
        let database = crate::service::database::DatabaseService::new(&config.database)
            .await
            .unwrap();
        let storage = crate::store::Storage::new(reqwest::Client::new());
        for (alias, url, accepting) in [
            ("src", format!("http://{src_addr}"), true),
            ("old", format!("http://{old_addr}"), false),
            ("new", format!("http://{new_addr}"), true),
        ] {
            let mut node = crate::store::Node::new(
                String::new(),
                crate::store::NodeKind::Static,
                url,
                crate::config::UpdateMode::Sse,
            );
            node.online = true;
            node.accepting = accepting;
            storage
                .get_map_nodes_mut()
                .write()
                .unwrap()
                .insert(alias.into(), node);
        }

        let source_stream = api::response::Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session("publisher", None)],
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: vec![
                    session("direct-viewer", None),
                    session("hop-old", None),
                    session("hop-new", None),
                ],
            },
            codecs: vec![],
            provisioned: false,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        };
        storage
            .update_snapshot("src", vec![source_stream])
            .await
            .unwrap();
        storage.update_snapshot("old", old_streams).await.unwrap();
        storage.update_snapshot("new", new_streams).await.unwrap();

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

        let mut intent = CascadeIntent::new("room".into(), "src".into(), "new".into());
        let outcome = supervise_intent(&state, &mut intent).await;
        src_server.abort();
        old_server.abort();
        new_server.abort();

        assert!(matches!(outcome, IntentOutcome::Keep));
        assert!(intent.subs_closed);
        assert_eq!(*deleted.lock().unwrap(), vec!["direct-viewer".to_string()]);
    }
}
