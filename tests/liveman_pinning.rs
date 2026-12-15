use std::{
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use serde_json::Value;
use tokio::{net::TcpListener, sync::oneshot};
use tokio_stream::wrappers::ReceiverStream;

#[derive(Clone)]
struct UpstreamState {
    alias: &'static str,
    expected_token: &'static str,
    calls: Arc<Mutex<Vec<String>>>,
}

async fn streams() -> impl IntoResponse {
    axum::Json(Vec::<api::response::Stream>::new())
}

async fn upstream(
    State(state): State<UpstreamState>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    assert_eq!(
        headers.get(header::AUTHORIZATION).unwrap(),
        &format!("Bearer {}", state.expected_token)
    );
    assert!(!body.is_empty());
    state
        .calls
        .lock()
        .unwrap()
        .push(format!("{}:{path}", state.alias));
    let stream = path
        .split('/')
        .next_back()
        .filter(|part| !part.is_empty())
        .unwrap_or("test");
    Response::builder()
        .status(StatusCode::CREATED)
        .header(header::LOCATION, format!("/session/{stream}/s1"))
        .header("x-upstream-node", state.alias)
        .body(Body::from("answer"))
        .unwrap()
}

async fn boot_upstream(
    alias: &'static str,
    token: &'static str,
) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/api/streams/", get(streams))
        .route("/whip/{*path}", any(upstream))
        .route("/session/{*path}", any(upstream))
        .with_state(UpstreamState {
            alias,
            expected_token: token,
            calls: calls.clone(),
        });
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, calls)
}

async fn sse_keepalive() -> Response {
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(4);
    tokio::spawn(async move {
        loop {
            if sender
                .send(Ok(Bytes::from_static(b": keepalive\n\n")))
                .await
                .is_err()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(ReceiverStream::new(receiver)))
        .unwrap()
}

async fn boot_sse_upstream() -> SocketAddr {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route(api::path::streams_sse(), get(sse_keepalive));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn boot_liveman(nodes: Vec<liveman::config::Node>) -> (SocketAddr, oneshot::Sender<()>) {
    boot_liveman_with_database(nodes, "sqlite::memory:").await
}

async fn boot_liveman_with_database(
    nodes: Vec<liveman::config::Node>,
    database_url: &str,
) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = liveman::config::Config::default();
    cfg.http.listen = addr;
    cfg.database.url = database_url.to_string();
    cfg.nodes = nodes;
    cfg.validate().unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(liveman::serve(cfg, listener, async {
        let _ = rx.await;
    }));
    (addr, tx)
}

async fn boot_liveman_with_lifecycle(
    nodes: Vec<liveman::config::Node>,
    database_url: &str,
    route_ttl_secs: u64,
) -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let mut cfg = liveman::config::Config::default();
    cfg.http.listen = addr;
    cfg.database.url = database_url.to_string();
    cfg.nodes = nodes;
    cfg.cluster_state.session_route_ttl_secs = route_ttl_secs;
    cfg.cluster_state.node_lease_ttl_secs = 1;
    cfg.cluster_state.cleanup_interval_secs = 1;
    cfg.cluster_state.cleanup_batch_size = 500;
    cfg.validate().unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(liveman::serve(cfg, listener, async {
        let _ = rx.await;
    }));
    (addr, tx)
}

#[tokio::test]
async fn postgres_replicas_share_session_routes() {
    let Ok(database_url) = std::env::var("LIVEMAN_TEST_DATABASE_URL") else {
        return;
    };
    let (upstream, calls) = boot_upstream("a", "token-a").await;
    let configured = vec![node("a", upstream, "token-a")];
    let (replica_a, _shutdown_a) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    let (replica_b, _shutdown_b) = boot_liveman_with_database(configured, &database_url).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, replica_a).await;
    wait_for_nodes(&client, replica_b).await;

    let cluster_state = client
        .get(format!("http://{replica_a}/api/cluster-state"))
        .send()
        .await
        .unwrap();
    assert_eq!(cluster_state.status(), StatusCode::OK);
    let cluster_state = cluster_state.json::<Value>().await.unwrap();
    assert_eq!(cluster_state["sessionRouteCount"], 0);
    assert!(cluster_state.get("cleanupFailuresTotal").is_some());

    let created = client
        .post(format!("http://{replica_a}/api/whip/a/test"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let patched = client
        .patch(format!("http://{replica_b}/session/test/s1"))
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(patched.status(), StatusCode::CREATED);
    assert_eq!(patched.headers()["x-upstream-node"], "a");
    assert_eq!(calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn postgres_replicas_share_drain_policy_across_restart() {
    let Ok(database_url) = std::env::var("LIVEMAN_TEST_DATABASE_URL") else {
        return;
    };
    let (upstream, calls) = boot_upstream("a", "token-a").await;
    let configured = vec![node("a", upstream, "token-a")];
    let (replica_a, _shutdown_a) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    let (replica_b, _shutdown_b) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, replica_a).await;
    wait_for_nodes(&client, replica_b).await;

    let drained = client
        .put(format!("http://{replica_a}/api/nodes/a/state"))
        .json(&serde_json::json!({"accepting": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let observed = client
        .get(format!("http://{replica_b}/api/nodes/"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(observed[0]["accepting"], false);
    assert_eq!(observed[0]["draining"], true);

    let (replica_c, _shutdown_c) = boot_liveman_with_database(configured, &database_url).await;
    wait_for_nodes(&client, replica_c).await;
    let restarted = client
        .get(format!("http://{replica_c}/api/nodes/"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(restarted[0]["accepting"], false);

    let pinned = client
        .post(format!("http://{replica_b}/api/whip/a/existing-meeting"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(pinned.status(), StatusCode::CREATED);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn two_replicas_keep_two_hundred_sessions_pinned_through_failure_and_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let database_url = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("liveman.db").display()
    );
    let (upstream, calls) = boot_upstream("a", "token-a").await;
    let configured = vec![node("a", upstream, "token-a")];
    let (replica_a, shutdown_a) =
        boot_liveman_with_lifecycle(configured.clone(), &database_url, 5).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, replica_a).await;
    let (replica_b, _shutdown_b) =
        boot_liveman_with_lifecycle(configured.clone(), &database_url, 5).await;
    wait_for_nodes(&client, replica_b).await;

    for index in 0..200 {
        let creator = if index % 2 == 0 { replica_a } else { replica_b };
        let signaler = if index % 2 == 0 { replica_b } else { replica_a };
        let created = client
            .post(format!("http://{creator}/api/whip/a/meeting-{index}"))
            .body("offer")
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        assert_eq!(created.headers()["x-upstream-node"], "a");
        let patched = client
            .patch(format!("http://{signaler}/session/meeting-{index}/s1"))
            .body("candidate")
            .send()
            .await
            .unwrap();
        assert_eq!(patched.status(), StatusCode::CREATED);
        assert_eq!(patched.headers()["x-upstream-node"], "a");
    }

    // Graceful sessions leave the shared route table immediately.
    for index in (0..200).step_by(2) {
        let deleted = client
            .delete(format!("http://{replica_b}/session/meeting-{index}/s1"))
            .body("end")
            .send()
            .await
            .unwrap();
        assert!(deleted.status().is_success());
        let gone = client
            .patch(format!("http://{replica_a}/session/meeting-{index}/s1"))
            .body("candidate")
            .send()
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    }

    // Drain is shared before one replica is lost.
    let drained = client
        .put(format!("http://{replica_a}/api/nodes/a/state"))
        .json(&serde_json::json!({"accepting": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let observed = client
        .get(format!("http://{replica_b}/api/nodes/"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(observed[0]["draining"], true);

    shutdown_a.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let survivor = client
        .patch(format!("http://{replica_b}/session/meeting-199/s1"))
        .body("candidate-after-failure")
        .send()
        .await
        .unwrap();
    assert_eq!(survivor.status(), StatusCode::CREATED);
    assert_eq!(survivor.headers()["x-upstream-node"], "a");

    let (replica_c, _shutdown_c) = boot_liveman_with_lifecycle(configured, &database_url, 5).await;
    wait_for_nodes(&client, replica_c).await;
    let restarted = client
        .get(format!("http://{replica_c}/api/nodes/"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(restarted[0]["draining"], true);

    // Odd sessions emulate abrupt browser closure. They eventually expire,
    // while the surviving replicas and heartbeat loop remain available.
    tokio::time::sleep(Duration::from_secs(7)).await;
    let expired = client
        .patch(format!("http://{replica_b}/session/meeting-197/s1"))
        .body("late-candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
    assert_eq!(calls.lock().unwrap().len(), 501);
}

fn node(alias: &str, addr: SocketAddr, token: &str) -> liveman::config::Node {
    liveman::config::Node {
        alias: alias.to_string(),
        token: token.to_string(),
        url: format!("http://{addr}"),
        mode: liveman::config::UpdateMode::Poll,
        ..Default::default()
    }
}

async fn wait_for_nodes(client: &reqwest::Client, liveman: SocketAddr) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let value: Value = client
                .get(format!("http://{liveman}/api/nodes/"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if value
                .as_array()
                .unwrap()
                .iter()
                .filter(|node| node["alias"] == "a" || node["alias"] == "b")
                .all(|node| node["status"] == "running")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn sse_keepalive_refreshes_node_last_seen() {
    let upstream = boot_sse_upstream().await;
    let mut configured = node("a", upstream, "token-a");
    configured.mode = liveman::config::UpdateMode::Sse;
    let (liveman, _shutdown) = boot_liveman(vec![configured]).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;
    let first: Value = client
        .get(format!("http://{liveman}/api/nodes/"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let first_seen = first[0]["lastSeenAt"].as_i64().unwrap();

    tokio::time::sleep(Duration::from_millis(120)).await;
    let second: Value = client
        .get(format!("http://{liveman}/api/nodes/"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(second[0]["lastSeenAt"].as_i64().unwrap() > first_seen);
}

#[tokio::test]
async fn pinned_whip_and_session_never_cross_nodes() {
    let (a, calls_a) = boot_upstream("a", "token-a").await;
    let (b, calls_b) = boot_upstream("b", "token-b").await;
    let (liveman, _shutdown) =
        boot_liveman(vec![node("a", a, "token-a"), node("b", b, "token-b")]).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    for _ in 0..50 {
        let response = client
            .post(format!("http://{liveman}/api/whip/a/test"))
            .header(header::AUTHORIZATION, "Bearer browser-token")
            .body("offer")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["x-upstream-node"], "a");
    }
    // External callers may keep the public /whip route and pin Liveman through
    // the existing nodes query parameter. Keep this compatibility seam as
    // strict as the explicit control-plane route above.
    for _ in 0..50 {
        let response = client
            .post(format!("http://{liveman}/whip/test?nodes=a"))
            .header(header::AUTHORIZATION, "Bearer browser-token")
            .body("offer")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(response.headers()["x-upstream-node"], "a");
    }

    let response = client
        .patch(format!("http://{liveman}/session/test/s1"))
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()["x-upstream-node"], "a");
    assert_eq!(calls_a.lock().unwrap().len(), 101);
    assert!(calls_b.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pinned_route_returns_typed_errors_without_fallback() {
    let (healthy, calls) = boot_upstream("healthy", "token").await;
    let offline = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    let (liveman, _shutdown) = boot_liveman(vec![
        node("healthy", healthy, "token"),
        node("offline", offline, "offline-token"),
    ])
    .await;
    let client = reqwest::Client::new();

    let unknown = client
        .post(format!("http://{liveman}/api/whip/missing/test"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        unknown.json::<Value>().await.unwrap()["code"],
        "unknown_node"
    );

    let unavailable = client
        .post(format!("http://{liveman}/api/whip/offline/test"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        unavailable.json::<Value>().await.unwrap()["code"],
        "node_unhealthy"
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn drain_stops_new_placement_but_keeps_pinned_signaling_available() {
    let (a, calls) = boot_upstream("a", "token-a").await;
    let (liveman, _shutdown) = boot_liveman(vec![node("a", a, "token-a")]).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    let before: Value = client
        .get(format!("http://{liveman}/api/nodes/"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before[0]["accepting"], true);
    assert_eq!(before[0]["draining"], false);
    assert_eq!(before[0]["peerConnectionCount"], 0);
    assert!(before[0].get("ingressBps").is_some());
    assert!(before[0].get("egressBps").is_some());
    assert!(before[0].get("lastSeenAt").is_some());

    let drained = client
        .put(format!("http://{liveman}/api/nodes/a/state"))
        .json(&serde_json::json!({"accepting": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let state: Value = drained.json().await.unwrap();
    assert_eq!(state["accepting"], false);
    assert_eq!(state["draining"], true);

    // Unknown node aliases must fail with 404 without leaving policy rows.
    let unknown_drain = client
        .put(format!("http://{liveman}/api/nodes/missing/state"))
        .json(&serde_json::json!({"accepting": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_drain.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        unknown_drain.json::<Value>().await.unwrap()["code"],
        "unknown_node"
    );

    // Unpinned placement skips draining nodes, while pinned signaling continues.
    let unpinned = client
        .post(format!("http://{liveman}/whip/new-unpinned"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(unpinned.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        unpinned.json::<Value>().await.unwrap()["code"],
        "no_available_node"
    );

    // Drain affects new meeting placement, not a meeting already pinned to
    // the node. Liveman cannot infer that lifecycle itself, so the pinned
    // signaling route remains available.
    let response = client
        .post(format!("http://{liveman}/api/whip/a/test"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn pinned_whep_query_never_cascades_to_another_node() {
    let listener_a = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let full_stream = vec![api::response::Stream {
        id: "room".to_string(),
        created_at: 1,
        provisioned: false,
        on_demand: false,
        codecs: Vec::new(),
        cables: Vec::new(),
        publish: api::response::PubSub {
            leave_at: 0,
            sessions: vec![api::response::Session {
                id: "pub-1".to_string(),
                created_at: 1,
                leave_at: 0,
                state: api::response::RTCPeerConnectionState::Connected,
                cascade: None,
                has_data_channel: false,
                stats: Default::default(),
            }],
        },
        subscribe: api::response::PubSub {
            leave_at: 0,
            sessions: vec![api::response::Session {
                id: "sub-1".to_string(),
                created_at: 1,
                leave_at: 0,
                state: api::response::RTCPeerConnectionState::Connected,
                cascade: None,
                has_data_channel: false,
                stats: Default::default(),
            }],
        },
        stats: Default::default(),
        stats_scope: Default::default(),
    }];
    let app_a = Router::new().route(
        "/api/streams/",
        get(move || {
            let body = full_stream.clone();
            async move { axum::Json(body) }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener_a, app_a).await.unwrap();
    });

    let (addr_b, calls_b) = boot_upstream("b", "token-b").await;
    let mut node_a = node("a", addr_a, "token-a");
    node_a.sub_max = Some(1);
    let mut node_b = node("b", addr_b, "token-b");
    node_b.sub_max = Some(10);

    let (liveman, _shutdown) = boot_liveman(vec![node_a, node_b]).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    let response = client
        .post(format!("http://{liveman}/whep/room?nodes=a"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response.json::<Value>().await.unwrap()["code"],
        "no_available_node"
    );
    assert!(calls_b.lock().unwrap().is_empty());
}
