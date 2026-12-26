#![cfg(any(feature = "sqlite", feature = "postgres"))]

use std::{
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
    method: axum::http::Method,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    assert_eq!(
        headers.get(header::AUTHORIZATION).unwrap(),
        &format!("Bearer {}", state.expected_token)
    );
    if method != axum::http::Method::DELETE {
        assert!(!body.is_empty());
    }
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
        .header(header::LOCATION, api::path::session(stream, "s1"))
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
        .route("/whep/{*path}", any(upstream))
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

#[cfg(feature = "sqlite")]
async fn boot_upstream_with_streams(
    alias: &'static str,
    token: &'static str,
    stream_list: Vec<api::response::Stream>,
) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/api/streams/",
            get(move || {
                let body = stream_list.clone();
                async move { axum::Json(body) }
            }),
        )
        .route("/whip/{*path}", any(upstream))
        .route("/whep/{*path}", any(upstream))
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

#[cfg(feature = "sqlite")]
fn sqlite_file_url(dir: &tempfile::TempDir, name: &str) -> String {
    let path = dir.path().join(name).to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        format!("sqlite:///{path}?mode=rwc")
    } else {
        format!("sqlite://{path}?mode=rwc")
    }
}

#[cfg(feature = "sqlite")]
async fn boot_sse_upstream() -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                if socket.write_all(header.as_bytes()).await.is_err() {
                    return;
                }
                loop {
                    if socket.write_all(b": keepalive\n\n").await.is_err() {
                        return;
                    }
                    let _ = socket.flush().await;
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            });
        }
    });
    addr
}

#[cfg(feature = "sqlite")]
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
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(liveman::serve(cfg, listener, async {
        let _ = rx.await;
    }));
    (addr, tx)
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

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_replicas_share_session_routes() {
    let Ok(admin_url) = std::env::var("LIVEMAN_TEST_DATABASE_URL") else {
        return;
    };
    let (database_url, db_name) =
        liveman::service::database::create_test_postgres_database(&admin_url)
            .await
            .unwrap();
    let (upstream, calls) = boot_upstream("a", "token-a").await;
    let configured = vec![node("a", upstream, "token-a")];
    let (replica_a, shutdown_a) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    let (replica_b, shutdown_b) = boot_liveman_with_database(configured, &database_url).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, replica_a).await;
    wait_for_nodes(&client, replica_b).await;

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

    let _ = shutdown_a.send(());
    let _ = shutdown_b.send(());
    tokio::time::sleep(Duration::from_millis(50)).await;
    liveman::service::database::drop_test_postgres_database(&admin_url, &db_name)
        .await
        .unwrap();
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_replicas_share_drain_policy_across_restart() {
    let Ok(admin_url) = std::env::var("LIVEMAN_TEST_DATABASE_URL") else {
        return;
    };
    let (database_url, db_name) =
        liveman::service::database::create_test_postgres_database(&admin_url)
            .await
            .unwrap();
    let (upstream, calls) = boot_upstream("a", "token-a").await;
    let configured = vec![node("a", upstream, "token-a")];
    let (replica_a, shutdown_a) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    let (replica_b, shutdown_b) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, replica_a).await;
    wait_for_nodes(&client, replica_b).await;

    let drained = client
        .put(format!("http://{replica_a}/api/nodes/a/policy"))
        .json(&serde_json::json!({"pubMax": 0, "subMax": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let observed = client
        .get(format!("http://{replica_b}/api/nodes/a/policy"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(observed["pubMax"], 0);
    assert_eq!(observed["subMax"], 0);

    let (replica_c, shutdown_c) = boot_liveman_with_database(configured, &database_url).await;
    wait_for_nodes(&client, replica_c).await;
    let restarted = client
        .get(format!("http://{replica_c}/api/nodes/a/policy"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(restarted["pubMax"], 0);
    assert_eq!(restarted["subMax"], 0);

    let pinned = client
        .post(format!("http://{replica_b}/api/whip/a/existing-meeting"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(pinned.status(), StatusCode::CREATED);
    assert_eq!(calls.lock().unwrap().len(), 1);

    let _ = shutdown_a.send(());
    let _ = shutdown_b.send(());
    let _ = shutdown_c.send(());
    tokio::time::sleep(Duration::from_millis(50)).await;
    liveman::service::database::drop_test_postgres_database(&admin_url, &db_name)
        .await
        .unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn two_replicas_keep_two_hundred_sessions_pinned_through_failure_and_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let database_url = sqlite_file_url(&directory, "liveman.db");
    let (upstream, calls) = boot_upstream("a", "token-a").await;
    let configured = vec![node("a", upstream, "token-a")];
    let (replica_a, shutdown_a) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, replica_a).await;
    let (replica_b, _shutdown_b) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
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
        .put(format!("http://{replica_a}/api/nodes/a/policy"))
        .json(&serde_json::json!({"pubMax": 0, "subMax": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let observed = client
        .get(format!("http://{replica_b}/api/nodes/a/policy"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(observed["pubMax"], 0);
    assert_eq!(observed["subMax"], 0);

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

    let (replica_c, _shutdown_c) = boot_liveman_with_database(configured, &database_url).await;
    wait_for_nodes(&client, replica_c).await;
    let restarted = client
        .get(format!("http://{replica_c}/api/nodes/a/policy"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(restarted["pubMax"], 0);
    assert_eq!(restarted["subMax"], 0);

    // Odd sessions emulate abrupt browser closure. Once aged past the
    // reconciliation grace window, the 5s snapshot sweep removes them while
    // surviving replicas remain available.
    use liveman::migration::sea_orm::{ConnectionTrait, DbBackend, EntityTrait, Statement};
    let db = liveman::service::database::DatabaseService::new(&liveman::config::Database {
        url: database_url,
        ..Default::default()
    })
    .await
    .unwrap();
    db.get_connection()
        .execute(Statement::from_string(
            DbBackend::Sqlite,
            "UPDATE liveman_session_routes SET updated_at = updated_at - 60000".to_string(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if liveman::entity::cluster_session_route::Entity::find_by_id("/session/meeting-197/s1")
                .one(db.get_connection())
                .await
                .unwrap()
                .is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("snapshot reconciliation did not remove aged abandoned session route");
    let expired = client
        .patch(format!("http://{replica_b}/session/meeting-197/s1"))
        .body("late-candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
    assert_eq!(calls.lock().unwrap().len(), 501);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sse_keepalive_keeps_node_running_without_data_events() {
    let upstream = boot_sse_upstream().await;
    let mut configured = node("a", upstream, "token-a");
    configured.mode = liveman::config::UpdateMode::Sse;
    let (liveman, _shutdown) = boot_liveman(vec![configured]).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    tokio::time::sleep(Duration::from_millis(120)).await;
    let second: Value = client
        .get(format!("http://{liveman}/api/nodes/"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(second[0]["status"], "running");
    for removed in [
        "accepting",
        "draining",
        "peerConnectionCount",
        "peerConnectionLimit",
        "activeStreamCount",
        "ingressBps",
        "egressBps",
        "lastSeenAt",
    ] {
        assert!(second[0].get(removed).is_none(), "unexpected {removed}");
    }
}

#[cfg(feature = "sqlite")]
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

#[cfg(feature = "sqlite")]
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
    assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        unknown.text().await.unwrap(),
        "requested media node does not exist"
    );

    let unavailable = client
        .post(format!("http://{liveman}/api/whip/offline/test"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(unavailable.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        unavailable.text().await.unwrap(),
        "requested media node is unhealthy"
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[cfg(feature = "sqlite")]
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
    for removed in [
        "accepting",
        "draining",
        "peerConnectionCount",
        "peerConnectionLimit",
        "activeStreamCount",
        "ingressBps",
        "egressBps",
        "lastSeenAt",
    ] {
        assert!(before[0].get(removed).is_none(), "unexpected {removed}");
    }

    let drained = client
        .put(format!("http://{liveman}/api/nodes/a/policy"))
        .json(&serde_json::json!({"pubMax": 0, "subMax": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let policy: Value = drained.json().await.unwrap();
    assert_eq!(policy["pubMax"], 0);
    assert_eq!(policy["subMax"], 0);

    // Unknown node aliases must fail with 422 without leaving policy rows.
    let unknown_drain = client
        .put(format!("http://{liveman}/api/nodes/missing/policy"))
        .json(&serde_json::json!({"pubMax": 0, "subMax": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_drain.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        unknown_drain.text().await.unwrap(),
        "requested media node does not exist"
    );

    // Unpinned placement skips draining nodes, while pinned signaling continues.
    let unpinned = client
        .post(format!("http://{liveman}/whip/new-unpinned"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(unpinned.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(unpinned.text().await.unwrap(), "no available node");

    let response = client
        .post(format!("http://{liveman}/api/whip/a/test"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[cfg(feature = "sqlite")]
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
    assert_eq!(response.text().await.unwrap(), "no available node");
    assert!(calls_b.lock().unwrap().is_empty());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn delete_session_layer_preserves_route_while_delete_session_removes_it() {
    let (a, calls_a) = boot_upstream("a", "token-a").await;
    let (liveman, _shutdown) = boot_liveman(vec![node("a", a, "token-a")]).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    let created = client
        .post(format!("http://{liveman}/api/whip/a/room"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(created.headers()[header::LOCATION], "/session/room/s1");

    let layer_deleted = client
        .delete(format!("http://{liveman}/session/room/s1/layer"))
        .send()
        .await
        .unwrap();
    assert!(layer_deleted.status().is_success());

    let layer_selected = client
        .post(format!("http://{liveman}/session/room/s1/layer"))
        .body("{\"encodingId\":\"high\"}")
        .send()
        .await
        .unwrap();
    assert!(layer_selected.status().is_success());

    let patched = client
        .patch(format!("http://{liveman}/session/room/s1"))
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert!(patched.status().is_success());

    let session_deleted = client
        .delete(format!("http://{liveman}/session/room/s1"))
        .send()
        .await
        .unwrap();
    assert!(session_deleted.status().is_success());

    let after_delete = client
        .patch(format!("http://{liveman}/session/room/s1"))
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(after_delete.status(), StatusCode::NOT_FOUND);
    assert_eq!(calls_a.lock().unwrap().len(), 5);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn unpinned_placement_on_second_replica_observes_drain_without_nodes_poll() {
    let directory = tempfile::tempdir().unwrap();
    let database_url = sqlite_file_url(&directory, "liveman.db");
    let (a, calls_a) = boot_upstream("a", "token-a").await;
    let configured = vec![node("a", a, "token-a")];
    let (replica_a, _shutdown_a) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, replica_a).await;
    let (replica_b, _shutdown_b) = boot_liveman_with_database(configured, &database_url).await;
    wait_for_nodes(&client, replica_b).await;

    let drained = client
        .put(format!("http://{replica_a}/api/nodes/a/policy"))
        .json(&serde_json::json!({"pubMax": 0, "subMax": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);

    // Without calling GET /api/nodes/ on replica_b first, unpinned WHIP
    // placement on replica_b must respect the shared drain policy.
    let unpinned = client
        .post(format!("http://{replica_b}/whip/new-meeting"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(unpinned.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(unpinned.text().await.unwrap(), "no available node");
    assert!(calls_a.lock().unwrap().is_empty());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn percent_encoded_session_delete_and_api_whip_extra_ice_work() {
    let (a, _calls_a) = boot_upstream("a", "token-a").await;
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let liveman = listener.local_addr().unwrap();
    let mut cfg: liveman::config::Config = toml::from_str(
        r#"
        [[extra_ice.ice_servers]]
        urls = ["stun:stun.example.org:3478"]
        "#,
    )
    .unwrap();
    cfg.http.listen = liveman;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![node("a", a, "token-a")];
    cfg.validate().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(liveman::serve(cfg, listener, async {
        let _ = rx.await;
    }));
    let _shutdown = tx;

    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    let created = client
        .post(format!("http://{liveman}/api/whip/a/room%3A1"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let links: Vec<&str> = created
        .headers()
        .get_all(header::LINK)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert!(
        links
            .iter()
            .any(|l| l.contains("stun:stun.example.org:3478")),
        "expected extra_ice Link header on /api/whip, got: {links:?}"
    );

    let layer_deleted = client
        .delete(format!("http://{liveman}/session/room%3A1/s1/layer"))
        .send()
        .await
        .unwrap();
    assert!(layer_deleted.status().is_success());

    let patched = client
        .patch(format!("http://{liveman}/session/room%3A1/s1"))
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert!(patched.status().is_success());

    let session_deleted = client
        .delete(format!("http://{liveman}/session/room%3A1/s1"))
        .send()
        .await
        .unwrap();
    assert!(session_deleted.status().is_success());

    let after_delete = client
        .patch(format!("http://{liveman}/session/room%3A1/s1"))
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(after_delete.status(), StatusCode::NOT_FOUND);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn query_nodes_returns_typed_unknown_and_unhealthy_errors() {
    let (a, _calls_a) = boot_upstream("a", "token-a").await;
    let dead_listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let offline_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let (liveman, _shutdown) = boot_liveman(vec![
        node("a", a, "token-a"),
        node("offline", offline_addr, "token-off"),
    ])
    .await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    for path in ["whip/room?nodes=ghost", "whep/room?nodes=ghost"] {
        let res = client
            .post(format!("http://{liveman}/{path}"))
            .body("offer")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            res.text().await.unwrap(),
            "requested media node does not exist"
        );
    }

    for path in ["whip/room?nodes=offline", "whep/room?nodes=offline"] {
        let res = client
            .post(format!("http://{liveman}/{path}"))
            .body("offer")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            res.text().await.unwrap(),
            "requested media node is unhealthy"
        );
    }

    let mixed = client
        .post(format!("http://{liveman}/whip/room?nodes=ghost&nodes=a"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(mixed.status(), StatusCode::CREATED);
    assert_eq!(mixed.headers()["x-upstream-node"], "a");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn node_policy_pub_max_drain_whep_cascade_and_clear_work() {
    let directory = tempfile::tempdir().unwrap();
    let database_url = sqlite_file_url(&directory, "liveman.db");
    let active_room = vec![api::response::Stream {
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
            sessions: Vec::new(),
        },
        stats: Default::default(),
        stats_scope: Default::default(),
    }];
    let (a, _calls_a) = boot_upstream_with_streams("a", "token-a", active_room).await;
    let (b, _calls_b) = boot_upstream("b", "token-b").await;
    let client = reqwest::Client::new();

    // Base `pub_max = 1` blocks a second distinct unpinned stream while
    // allowing republishing the active stream and pinned publishes.
    let mut single_a = node("a", a, "token-a");
    single_a.pub_max = Some(1);
    single_a.sub_max = Some(10);
    let (single, shutdown_single) = boot_liveman(vec![single_a]).await;
    wait_for_nodes(&client, single).await;

    let same_stream = client
        .post(format!("http://{single}/whip/room"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(same_stream.status(), StatusCode::CREATED);

    let second_stream = client
        .post(format!("http://{single}/whip/room-2"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(second_stream.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(second_stream.text().await.unwrap(), "no available node");

    let pinned_second = client
        .post(format!("http://{single}/api/whip/a/room-2"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(pinned_second.status(), StatusCode::CREATED);
    let _ = shutdown_single.send(());

    // Two replicas sharing SQLite: draining node `a` via policy forces new
    // unpinned WHEP viewers of `a`'s active stream to cascade onto `b`.
    let mut node_a = node("a", a, "token-a");
    node_a.pub_max = Some(1);
    node_a.sub_max = Some(10);
    let mut node_b = node("b", b, "token-b");
    node_b.pub_max = Some(10);
    node_b.sub_max = Some(10);
    let configured = vec![node_a, node_b];

    let (replica_a, shutdown_a) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    wait_for_nodes(&client, replica_a).await;
    let (replica_b, shutdown_b) =
        boot_liveman_with_database(configured.clone(), &database_url).await;
    wait_for_nodes(&client, replica_b).await;

    let drained = client
        .put(format!("http://{replica_a}/api/nodes/a/policy"))
        .json(&serde_json::json!({"pubMax": 0, "subMax": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let drained_body: Value = drained.json().await.unwrap();
    assert_eq!(drained_body["pubMax"], 0);
    assert_eq!(drained_body["subMax"], 0);

    let viewer = client
        .post(format!("http://{replica_b}/whep/room"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(viewer.status(), StatusCode::CREATED);
    assert_eq!(viewer.headers()["x-upstream-node"], "b");

    let _ = shutdown_a.send(());
    let _ = shutdown_b.send(());
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Restart preserves the runtime override; DELETE restores configured policy.
    let (replica_c, _shutdown_c) = boot_liveman_with_database(configured, &database_url).await;
    wait_for_nodes(&client, replica_c).await;
    let persisted: Value = client
        .get(format!("http://{replica_c}/api/nodes/a/policy"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(persisted["pubMax"], 0);
    assert_eq!(persisted["subMax"], 0);

    let cleared = client
        .delete(format!("http://{replica_c}/api/nodes/a/policy"))
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.status(), StatusCode::OK);
    let restored: Value = cleared.json().await.unwrap();
    assert_eq!(restored["pubMax"], 1);
    assert_eq!(restored["subMax"], 10);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn snapshot_reconciliation_removes_stale_routes_without_dropping_fresh_sessions() {
    use liveman::migration::sea_orm::{ConnectionTrait, DbBackend, EntityTrait, Statement};

    let directory = tempfile::tempdir().unwrap();
    let database_url = sqlite_file_url(&directory, "liveman.db");
    let (a, _calls_a) = boot_upstream("a", "token-a").await;
    let (liveman, _shutdown) =
        boot_liveman_with_database(vec![node("a", a, "token-a")], &database_url).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    // Seed an old route absent from node `a`'s empty snapshot.
    let db_cfg = liveman::config::Database {
        url: database_url,
        ..Default::default()
    };
    let db = liveman::service::database::DatabaseService::new(&db_cfg)
        .await
        .unwrap();
    db.get_connection()
        .execute(Statement::from_string(
            DbBackend::Sqlite,
            "INSERT INTO liveman_session_routes (session_path, node_alias, stream, owner, updated_at) \
             VALUES ('/session/stale/s0', 'a', 'stale', NULL, 1000)"
                .to_string(),
        ))
        .await
        .unwrap();

    // Create a fresh route just before the reconciliation sweep; grace window must protect it.
    let created = client
        .post(format!("http://{liveman}/api/whip/a/fresh"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if liveman::entity::cluster_session_route::Entity::find_by_id("/session/stale/s0")
                .one(db.get_connection())
                .await
                .unwrap()
                .is_none()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("reconciliation did not remove stale route absent from node snapshot");

    let fresh = client
        .patch(format!("http://{liveman}/session/fresh/s1"))
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(fresh.status(), StatusCode::CREATED);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn unpinned_whip_republish_escapes_empty_cascade_shell_and_draining_nodes() {
    let empty_shell = vec![api::response::Stream {
        id: "room".to_string(),
        created_at: 1,
        provisioned: false,
        on_demand: false,
        codecs: Vec::new(),
        cables: Vec::new(),
        publish: api::response::PubSub {
            leave_at: 0,
            sessions: Vec::new(),
        },
        subscribe: api::response::PubSub {
            leave_at: 0,
            sessions: Vec::new(),
        },
        stats: Default::default(),
        stats_scope: Default::default(),
    }];
    let (a, _calls_a) = boot_upstream_with_streams("a", "token-a", empty_shell).await;
    let (b, _calls_b) = boot_upstream("b", "token-b").await;
    let mut node_a = node("a", a, "token-a");
    node_a.sub_max = Some(1);
    let mut node_b = node("b", b, "token-b");
    node_b.sub_max = Some(10);
    let (liveman, _shutdown) = boot_liveman(vec![node_a, node_b]).await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    // Even though node `a` still lists `room` as a publisher-less cascade shell,
    // unpinned WHIP republish drops the shell and picks higher-capacity node `b`.
    let republished = client
        .post(format!("http://{liveman}/whip/room"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(republished.status(), StatusCode::CREATED);
    assert_eq!(republished.headers()["x-upstream-node"], "b");

    // Draining node `b` routes subsequent unpinned WHIP publishes back to `a`.
    let drained = client
        .put(format!("http://{liveman}/api/nodes/b/policy"))
        .json(&serde_json::json!({"pubMax": 0, "subMax": 0}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let redirected = client
        .post(format!("http://{liveman}/whip/room"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(redirected.status(), StatusCode::CREATED);
    assert_eq!(redirected.headers()["x-upstream-node"], "a");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn cross_replica_session_ownership_enforces_auth_principal() {
    use auth::{Keys, claims::Claims};

    let directory = tempfile::tempdir().unwrap();
    let database_url = sqlite_file_url(&directory, "liveman.db");
    let (a, _calls_a) = boot_upstream("a", "token-a").await;
    let secret = "ha-ownership-secret";
    let admin_token = "static-admin-token";

    let boot_auth_liveman = |db_url: String| async move {
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let mut cfg = liveman::config::Config::default();
        cfg.http.listen = addr;
        cfg.database.url = db_url;
        cfg.auth.secret = secret.to_string();
        cfg.auth.tokens = vec![admin_token.to_string()];
        cfg.nodes = vec![node("a", a, "token-a")];
        cfg.validate().unwrap();
        let (tx, rx) = oneshot::channel::<()>();
        tokio::spawn(liveman::serve(cfg, listener, async {
            let _ = rx.await;
        }));
        (addr, tx)
    };

    let client = reqwest::Client::new();
    let wait_ready = |liveman: SocketAddr| {
        let client = client.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(resp) = client
                        .get(format!("http://{liveman}/api/nodes/"))
                        .bearer_auth(admin_token)
                        .send()
                        .await
                        && let Ok(value) = resp.json::<Value>().await
                        && value[0]["status"] == "running"
                    {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();
        }
    };

    // Let replica A finish SQLite migrations before starting replica B.
    let (replica_a, _shutdown_a) = boot_auth_liveman(database_url.clone()).await;
    wait_ready(replica_a).await;
    let (replica_b, _shutdown_b) = boot_auth_liveman(database_url).await;
    wait_ready(replica_b).await;

    let mint = |sub: &str, exp: u64, mode: u8| {
        Keys::new(secret.as_bytes())
            .token(Claims {
                id: "room".to_string(),
                exp,
                mode,
                sub: Some(sub.to_string()),
            })
            .unwrap()
    };
    let viewer_a_v1 = mint("viewer-a", 4_102_444_800, 4);
    let viewer_a_v2 = mint("viewer-a", 4_102_445_400, 4);
    let viewer_b = mint("viewer-b", 4_102_444_800, 4);

    let created = client
        .post(format!("http://{replica_a}/api/whep/a/room"))
        .bearer_auth(&viewer_a_v1)
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    // Different principal on replica B must be rejected with 403.
    let denied_patch = client
        .patch(format!("http://{replica_b}/session/room/s1"))
        .bearer_auth(&viewer_b)
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(denied_patch.status(), StatusCode::FORBIDDEN);
    let denied_delete = client
        .delete(format!("http://{replica_b}/session/room/s1"))
        .bearer_auth(&viewer_b)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_delete.status(), StatusCode::FORBIDDEN);

    // Renewed token with the same `sub` succeeds on replica B.
    let allowed_patch = client
        .patch(format!("http://{replica_b}/session/room/s1"))
        .bearer_auth(&viewer_a_v2)
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(allowed_patch.status(), StatusCode::CREATED);

    // Management token may tear down any session on replica B.
    let admin_delete = client
        .delete(format!("http://{replica_b}/session/room/s1"))
        .bearer_auth(admin_token)
        .send()
        .await
        .unwrap();
    assert!(admin_delete.status().is_success());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn explicit_multi_destination_cascade_delete_tears_down_idle_and_spares_active_viewers() {
    let directory = tempfile::tempdir().unwrap();
    let database_url = sqlite_file_url(&directory, "liveman.db");
    let session = |id: &str, cascade: Option<api::response::CascadeInfo>| api::response::Session {
        id: id.into(),
        created_at: 1,
        leave_at: 0,
        state: api::response::RTCPeerConnectionState::Connected,
        cascade,
        has_data_channel: false,
        stats: Default::default(),
    };
    let (a, _calls_a) = boot_upstream("a", "token-a").await;
    let pull_stream = |pub_id: &str, viewer_id: Option<&str>| {
        vec![api::response::Stream {
            id: "room".into(),
            created_at: 1,
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: vec![session(
                    pub_id,
                    Some(api::response::CascadeInfo {
                        source_url: Some(format!("http://{a}/whep/room")),
                        target_url: None,
                        session_url: None,
                    }),
                )],
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: viewer_id
                    .map(|id| vec![session(id, None)])
                    .unwrap_or_default(),
            },
            codecs: vec![],
            provisioned: false,
            on_demand: false,
            stats: Default::default(),
            stats_scope: Default::default(),
            cables: vec![],
        }]
    };
    let (b, calls_b) = boot_upstream_with_streams("b", "token-b", pull_stream("hop-b", None)).await;
    let (c, calls_c) =
        boot_upstream_with_streams("c", "token-c", pull_stream("hop-c", Some("viewer-c"))).await;
    let dead_listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let offline_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let (liveman, _shutdown) = boot_liveman_with_database(
        vec![
            node("a", a, "token-a"),
            node("b", b, "token-b"),
            node("c", c, "token-c"),
            node("offline", offline_addr, "token-off"),
        ],
        &database_url,
    )
    .await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;
    // Wait until node `c` reports its active viewer in Liveman's snapshot.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let list: Vec<api::response::Stream> = client
                .get(format!("http://{liveman}/api/streams/?nodes=c"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if list.iter().any(|s| s.id == "room") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let same_node = client
        .put(format!("http://{liveman}/api/cascades/room/a"))
        .json(&serde_json::json!({ "sourceNode": "a" }))
        .send()
        .await
        .unwrap();
    assert_eq!(same_node.status(), StatusCode::BAD_REQUEST);

    let missing_node = client
        .put(format!("http://{liveman}/api/cascades/room/ghost"))
        .json(&serde_json::json!({ "sourceNode": "a" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_node.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let missing_delete = client
        .delete(format!("http://{liveman}/api/cascades/room/ghost"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_delete.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let offline_node = client
        .put(format!("http://{liveman}/api/cascades/room/offline"))
        .json(&serde_json::json!({ "sourceNode": "a" }))
        .send()
        .await
        .unwrap();
    assert_eq!(offline_node.status(), StatusCode::BAD_GATEWAY);

    let first = client
        .put(format!("http://{liveman}/api/cascades/room/b"))
        .json(&serde_json::json!({ "sourceNode": "a", "persistent": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::NO_CONTENT);

    let second = client
        .put(format!("http://{liveman}/api/cascades/room/c"))
        .json(&serde_json::json!({ "sourceNode": "a", "persistent": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::NO_CONTENT);

    use liveman::migration::sea_orm::EntityTrait;
    let db_cfg = liveman::config::Database {
        url: database_url,
        ..Default::default()
    };
    let db = liveman::service::database::DatabaseService::new(&db_cfg)
        .await
        .unwrap();
    let intents = liveman::entity::cluster_cascade_intent::Entity::find()
        .all(db.get_connection())
        .await
        .unwrap();
    assert_eq!(intents.len(), 2);
    assert!(
        liveman::entity::cluster_cascade_intent::Entity::find_by_id((
            "room".to_string(),
            "b".to_string(),
        ))
        .one(db.get_connection())
        .await
        .unwrap()
        .unwrap()
        .persistent
    );
    assert!(
        !liveman::entity::cluster_cascade_intent::Entity::find_by_id((
            "room".to_string(),
            "c".to_string(),
        ))
        .one(db.get_connection())
        .await
        .unwrap()
        .unwrap()
        .persistent
    );

    // Upgrade `c` to persistent so we can verify viewer-sparing downgrade on DELETE.
    let persist_c = client
        .put(format!("http://{liveman}/api/cascades/room/c"))
        .json(&serde_json::json!({ "sourceNode": "a", "persistent": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(persist_c.status(), StatusCode::NO_CONTENT);

    // Idle destination `b`: DELETE immediately removes the intent and tears down the hop.
    let deleted_idle = client
        .delete(format!("http://{liveman}/api/cascades/room/b"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted_idle.status(), StatusCode::NO_CONTENT);
    assert!(
        liveman::entity::cluster_cascade_intent::Entity::find_by_id((
            "room".to_string(),
            "b".to_string(),
        ))
        .one(db.get_connection())
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        calls_b
            .lock()
            .unwrap()
            .iter()
            .any(|call| call == "b:room/hop-b"),
        "expected immediate teardown of idle hop on b, got {:?}",
        *calls_b.lock().unwrap()
    );

    // Idempotent second DELETE returns 204.
    let deleted_again = client
        .delete(format!("http://{liveman}/api/cascades/room/b"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted_again.status(), StatusCode::NO_CONTENT);

    // Active viewer on destination `c`: DELETE downgrades persistent=false without teardown.
    let downgraded = client
        .delete(format!("http://{liveman}/api/cascades/room/c"))
        .send()
        .await
        .unwrap();
    assert_eq!(downgraded.status(), StatusCode::NO_CONTENT);
    assert!(
        !liveman::entity::cluster_cascade_intent::Entity::find_by_id((
            "room".to_string(),
            "c".to_string(),
        ))
        .one(db.get_connection())
        .await
        .unwrap()
        .unwrap()
        .persistent
    );
    assert!(
        calls_c.lock().unwrap().is_empty(),
        "expected active viewer hop on c to be spared, got {:?}",
        *calls_c.lock().unwrap()
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn nodes_sse_pushes_initial_snapshot_and_online_transitions() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (drop_tx, drop_rx) = oneshot::channel::<()>();
    let listener_up = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let up_addr = listener_up.local_addr().unwrap();
    let up_task = tokio::spawn(async move {
        let mut drop_rx = drop_rx;
        loop {
            tokio::select! {
                _ = &mut drop_rx => return,
                accepted = listener_up.accept() => {
                    let Ok((mut socket, _)) = accepted else { return };
                    let mut buf = [0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else { continue };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if !req.starts_with("GET /api/sse/streams") {
                        let _ = socket
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        continue;
                    }
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                    if socket.write_all(header.as_bytes()).await.is_err() {
                        continue;
                    }
                    loop {
                        tokio::select! {
                            _ = &mut drop_rx => return,
                            res = socket.write_all(b": keepalive\n\n") => {
                                if res.is_err() {
                                    break;
                                }
                                let _ = socket.flush().await;
                                tokio::time::sleep(Duration::from_millis(40)).await;
                            }
                        }
                    }
                }
            }
        }
    });

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let liveman = listener.local_addr().unwrap();
    let mut cfg = liveman::config::Config::default();
    cfg.http.listen = liveman;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![liveman::config::Node {
        alias: "sse-a".to_string(),
        url: format!("http://{up_addr}"),
        mode: liveman::config::UpdateMode::Sse,
        ..Default::default()
    }];
    cfg.validate().unwrap();
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(liveman::serve(cfg, listener, async {
        let _ = stop_rx.await;
    }));

    let client = reqwest::Client::new();
    let mut resp = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(resp) = client
                .get(format!("http://{liveman}/api/sse/nodes"))
                .send()
                .await
                && resp.status().is_success()
            {
                return resp;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let mut buffer = String::new();
    async fn next_nodes(resp: &mut reqwest::Response, buf: &mut String) -> Value {
        loop {
            if let Some(pos) = buf.find("\n\n") {
                let frame = buf[..pos].to_string();
                buf.drain(..pos + 2);
                let data: Vec<&str> = frame
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(str::trim_start)
                    .collect();
                if !data.is_empty() {
                    return serde_json::from_str(&data.join("\n")).unwrap();
                }
                continue;
            }
            let chunk = resp.chunk().await.unwrap().expect("sse ended early");
            buf.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let nodes = next_nodes(&mut resp, &mut buffer).await;
            if nodes.as_array().is_some_and(|arr| {
                arr.len() == 1 && arr[0]["alias"] == "sse-a" && arr[0]["status"] == "running"
            }) {
                return;
            }
        }
    })
    .await
    .expect("did not observe sse-a running via /api/sse/nodes");

    let _ = drop_tx.send(());
    up_task.await.unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let nodes = next_nodes(&mut resp, &mut buffer).await;
            if nodes.as_array().is_some_and(|arr| {
                arr.len() == 1 && arr[0]["alias"] == "sse-a" && arr[0]["status"] == "stopped"
            }) {
                return;
            }
        }
    })
    .await
    .expect("did not observe sse-a stopped transition via /api/sse/nodes");

    // Graceful shutdown must complete promptly even while the SSE stream is open.
    let _ = stop_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), server_task)
        .await
        .expect("liveman graceful shutdown hung with open /api/sse/nodes client")
        .unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn push_cascade_mints_stream_scoped_jwt_for_internal_whip_and_session_delete() {
    use axum::Json;
    use tokio::sync::Mutex as AsyncMutex;

    let captured_token = Arc::new(AsyncMutex::new(None::<String>));
    let captured_handler = captured_token.clone();
    let src_listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let src_addr = src_listener.local_addr().unwrap();
    let src_app = Router::new().route("/api/streams/", get(streams)).route(
        "/api/cascade/{stream}",
        axum::routing::post(move |Json(payload): Json<api::request::Cascade>| {
            let captured = captured_handler.clone();
            async move {
                *captured.lock().await = payload.token;
                StatusCode::NO_CONTENT
            }
        }),
    );
    tokio::spawn(async move {
        axum::serve(src_listener, src_app).await.unwrap();
    });
    let (dst_addr, _calls_dst) = boot_upstream("b", "token-b").await;

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let liveman = listener.local_addr().unwrap();
    let mut cfg = liveman::config::Config::default();
    cfg.http.listen = liveman;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.auth.secret = "internal-cascade-secret".to_string();
    cfg.auth.tokens = vec!["admin-token".to_string()];
    cfg.cascade.mode = liveman::config::CascadeMode::Push;
    cfg.nodes = vec![
        node("a", src_addr, "token-a"),
        node("b", dst_addr, "token-b"),
    ];
    cfg.validate().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(liveman::serve(cfg, listener, async {
        let _ = rx.await;
    }));
    let _shutdown = tx;

    let client = reqwest::Client::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let value: Value = client
                .get(format!("http://{liveman}/api/nodes/"))
                .bearer_auth("admin-token")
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
                .all(|n| n["status"] == "running")
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let created_intent = client
        .put(format!("http://{liveman}/api/cascades/room/b"))
        .bearer_auth("admin-token")
        .json(&serde_json::json!({ "sourceNode": "a" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created_intent.status(), StatusCode::NO_CONTENT);

    let cascade_jwt = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(token) = captured_token.lock().await.clone() {
                return token;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("push cascade did not issue internal token");

    let forbidden_other = client
        .post(format!("http://{liveman}/api/whip/b/other"))
        .bearer_auth(&cascade_jwt)
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_other.status(), StatusCode::FORBIDDEN);

    let whip = client
        .post(format!("http://{liveman}/api/whip/b/room"))
        .bearer_auth(&cascade_jwt)
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(whip.status(), StatusCode::CREATED);

    let delete = client
        .delete(format!("http://{liveman}/session/room/s1"))
        .bearer_auth(&cascade_jwt)
        .send()
        .await
        .unwrap();
    assert!(delete.status().is_success());
}

#[cfg(all(feature = "sqlite", feature = "recorder"))]
#[tokio::test]
async fn recorder_api_parity_start_range_and_delete_recordings() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap().to_string();
    for (record_id, seg_bytes) in [
        ("1001", b"0123456789abcdef".as_slice()),
        ("2002", b"active-segment!!".as_slice()),
    ] {
        let rec_dir = dir.path().join("room").join(record_id);
        std::fs::create_dir_all(&rec_dir).unwrap();
        std::fs::write(rec_dir.join("manifest.mpd"), b"<MPD/>").unwrap();
        std::fs::write(rec_dir.join("a_seg_0001.m4s"), seg_bytes).unwrap();
    }

    let make_stream = |with_publisher: bool| {
        vec![api::response::Stream {
            id: "room".to_string(),
            created_at: 1,
            provisioned: false,
            on_demand: false,
            codecs: Vec::new(),
            cables: Vec::new(),
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: if with_publisher {
                    vec![api::response::Session {
                        id: "pub-1".to_string(),
                        created_at: 1,
                        leave_at: 0,
                        state: api::response::RTCPeerConnectionState::Connected,
                        cascade: None,
                        has_data_channel: false,
                        stats: Default::default(),
                    }]
                } else {
                    Vec::new()
                },
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: Vec::new(),
            },
            stats: Default::default(),
            stats_scope: Default::default(),
        }]
    };

    let start_calls_a = Arc::new(AtomicUsize::new(0));
    let start_calls_b = Arc::new(AtomicUsize::new(0));
    let acked_records = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let deleted_records = Arc::new(Mutex::new(Vec::<(String, String)>::new()));

    let boot_recorder_node =
        |alias: &'static str,
         with_publisher: bool,
         start_calls: Arc<AtomicUsize>,
         acked_records: Arc<Mutex<Vec<(String, String)>>>,
         deleted_records: Arc<Mutex<Vec<(String, String)>>>| async move {
            let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let streams_payload = make_stream(with_publisher);
            let app = Router::new()
                .route(
                    "/api/streams/",
                    get(move || {
                        let payload = streams_payload.clone();
                        async move { axum::Json(payload) }
                    }),
                )
                .route(
                    "/api/record/{stream}",
                    axum::routing::post(move |Path(stream): Path<String>| {
                        let start_calls = start_calls.clone();
                        async move {
                            let call_idx = start_calls.fetch_add(1, Ordering::SeqCst);
                            let record_id = if alias == "b" && call_idx == 1 {
                                "2002"
                            } else {
                                "1001"
                            };
                            axum::Json(api::recorder::StartRecordResponse {
                                id: stream.clone(),
                                record_id: record_id.to_string(),
                                record_dir: format!("{stream}/{record_id}"),
                                mpd_path: format!("{stream}/{record_id}/manifest.mpd"),
                                audio: true,
                                video: false,
                            })
                        }
                    }),
                )
                .route(
                    "/api/recordings",
                    get(move || async move {
                        let sessions = if alias == "b" {
                            vec![api::recorder::RecordingSession {
                                id: Some("2002".to_string()),
                                stream: "room".to_string(),
                                start_ts: 1,
                                end_ts: None,
                                duration_ms: None,
                                mpd_path: "room/2002/manifest.mpd".to_string(),
                                status: api::recorder::RecordingStatus::Active,
                            }]
                        } else {
                            Vec::new()
                        };
                        axum::Json(api::recorder::PullRecordingsResponse {
                            sessions,
                            last_ts: None,
                        })
                    })
                    .patch({
                        let acked_records = acked_records.clone();
                        move |axum::Json(req): axum::Json<api::recorder::AckRecordingsRequest>| {
                            let acked_records = acked_records.clone();
                            async move {
                                let mut acked = 0;
                                if alias == "b" {
                                    for key in req.records {
                                        if key.stream == "room" && key.record == "1001" {
                                            acked_records
                                                .lock()
                                                .unwrap()
                                                .push((key.stream, key.record));
                                            acked += 1;
                                        }
                                    }
                                }
                                axum::Json(api::recorder::AckRecordingsResponse { acked })
                            }
                        }
                    })
                    .delete({
                        let deleted_records = deleted_records.clone();
                        move |axum::Json(req): axum::Json<
                            api::recorder::DeleteRecordingsRequest,
                        >| {
                            let deleted_records = deleted_records.clone();
                            async move {
                                let mut deleted = 0;
                                if alias == "b" {
                                    for key in req.records {
                                        deleted_records
                                            .lock()
                                            .unwrap()
                                            .push((key.stream, key.record));
                                        deleted += 1;
                                    }
                                }
                                axum::Json(api::recorder::DeleteRecordingsResponse {
                                    deleted,
                                    removed_dirs: 0,
                                })
                            }
                        }
                    }),
                );
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            });
            addr
        };

    let addr_a = boot_recorder_node(
        "a",
        false,
        start_calls_a.clone(),
        acked_records.clone(),
        deleted_records.clone(),
    )
    .await;
    let addr_b = boot_recorder_node(
        "b",
        true,
        start_calls_b.clone(),
        acked_records.clone(),
        deleted_records.clone(),
    )
    .await;

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let liveman = listener.local_addr().unwrap();
    let mut cfg = liveman::config::Config::default();
    cfg.http.listen = liveman;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.recorder.storage = storage::StorageConfig::Fs { root };
    cfg.nodes = vec![node("a", addr_a, "token-a"), node("b", addr_b, "token-b")];
    cfg.validate().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(liveman::serve(cfg, listener, async {
        let _ = shutdown_rx.await;
    }));

    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    // Unknown stream returns 404 instead of picking an arbitrary node.
    let missing = client
        .post(format!("http://{liveman}/api/record/missing"))
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    for query in ["nodes=a", "node=a"] {
        let missing = client
            .post(format!("http://{liveman}/api/record/missing?{query}"))
            .json(&serde_json::json!({ "audio": true, "video": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(start_calls_a.load(Ordering::SeqCst), 0);

    // Without `?nodes=`, prefer active publisher `b` over empty cascade shell `a`.
    let started: api::recorder::StartRecordResponse = client
        .post(format!("http://{liveman}/api/record/room"))
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started.id, "room");
    assert_eq!(started.record_id, "1001");
    assert_eq!(started.record_dir, "room/1001");
    assert_eq!(started.mpd_path, "room/1001/manifest.mpd");
    assert!(started.audio);
    assert!(!started.video);
    assert_eq!(start_calls_a.load(Ordering::SeqCst), 0);
    assert_eq!(start_calls_b.load(Ordering::SeqCst), 1);

    // Record the second (active) entry `2002` on node `b`.
    let started_active: api::recorder::StartRecordResponse = client
        .post(format!("http://{liveman}/api/record/room"))
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started_active.record_id, "2002");

    // Explicit `?nodes=a` pins to node `a`.
    let pinned = client
        .post(format!("http://{liveman}/api/record/room?nodes=a"))
        .json(&serde_json::json!({ "audio": true, "video": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(pinned.status(), StatusCode::OK);
    assert_eq!(start_calls_a.load(Ordering::SeqCst), 1);

    // Streaming object reads with RFC 7233 Range support and traversal rejection.
    let object_url = format!("http://{liveman}/api/record/object/room/1001/a_seg_0001.m4s");
    let full = client.get(&object_url).send().await.unwrap();
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(full.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(full.bytes().await.unwrap().as_ref(), b"0123456789abcdef");

    let mid = client
        .get(&object_url)
        .header(header::RANGE, "bytes=5-9")
        .send()
        .await
        .unwrap();
    assert_eq!(mid.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(mid.headers()[header::CONTENT_RANGE], "bytes 5-9/16");
    assert_eq!(mid.bytes().await.unwrap().as_ref(), b"56789");

    let suffix = client
        .get(&object_url)
        .header(header::RANGE, "bytes=-4")
        .send()
        .await
        .unwrap();
    assert_eq!(suffix.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(suffix.headers()[header::CONTENT_RANGE], "bytes 12-15/16");
    assert_eq!(suffix.bytes().await.unwrap().as_ref(), b"cdef");

    let unsat = client
        .get(&object_url)
        .header(header::RANGE, "bytes=99-120")
        .send()
        .await
        .unwrap();
    assert_eq!(unsat.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(unsat.headers()[header::CONTENT_RANGE], "bytes */16");

    let absent = client
        .get(format!(
            "http://{liveman}/api/record/object/room/1001/missing.m4s"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(absent.status(), StatusCode::NOT_FOUND);

    // Send raw path so reqwest/url does not collapse `%2e%2e` before it hits liveman.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(liveman).await.unwrap();
        stream
            .write_all(
                format!(
                    "GET /api/record/object/room/%2e%2e/secret HTTP/1.1\r\nHost: {liveman}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let raw = String::from_utf8_lossy(&buf);
        assert!(
            raw.starts_with("HTTP/1.1 400 "),
            "expected 400 for traversal path, got: {raw}"
        );
    }

    // GET /api/recordings returns indexed entries.
    let pulled: api::recorder::PullRecordingsResponse = client
        .get(format!("http://{liveman}/api/recordings?limit=10"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pulled.sessions.len(), 2);

    // PATCH /api/recordings forwards acks and counts matching rows.
    let acked: api::recorder::AckRecordingsResponse = client
        .patch(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "1001" }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(acked.acked, 1);
    assert_eq!(
        *acked_records.lock().unwrap(),
        vec![("room".to_string(), "1001".to_string())]
    );

    // Active recording `2002` can neither be acked nor deleted (files included).
    let ack_active: api::recorder::AckRecordingsResponse = client
        .patch(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "2002" }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ack_active.acked, 0);

    let protected: api::recorder::DeleteRecordingsResponse = client
        .delete(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "2002" }],
            "delete_files": true,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(protected.deleted, 0);
    assert_eq!(protected.removed_dirs, 0);
    assert!(dir.path().join("room/2002").exists());

    // Acked recording `1001` is removed from DB, nodes, and storage.
    let deleted: api::recorder::DeleteRecordingsResponse = client
        .delete(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "1001" }],
            "delete_files": true,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted.deleted, 1);
    assert_eq!(deleted.removed_dirs, 1);
    assert!(!dir.path().join("room/1001").exists());
    assert_eq!(
        *deleted_records.lock().unwrap(),
        vec![("room".to_string(), "1001".to_string())]
    );

    let _ = shutdown_tx.send(());
}

#[cfg(all(feature = "sqlite", feature = "recorder"))]
#[tokio::test]
async fn recorder_sync_preserves_active_recordings_until_completion() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Copy)]
    enum NodeRecording {
        Active,
        Completed,
        Acked,
    }

    let dir = tempfile::tempdir().unwrap();
    let record_dir = dir.path().join("room/1001");
    std::fs::create_dir_all(&record_dir).unwrap();
    std::fs::write(record_dir.join("manifest.mpd"), b"<MPD/>").unwrap();
    std::fs::write(record_dir.join("v_seg_0001.m4s"), b"media").unwrap();

    let node_recording = Arc::new(Mutex::new(NodeRecording::Active));
    let fail_pull = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ack_calls = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/api/streams/",
            get(|| async {
                axum::Json(vec![api::response::Stream {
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
                        sessions: Vec::new(),
                    },
                    stats: Default::default(),
                    stats_scope: Default::default(),
                }])
            }),
        )
        .route(
            "/api/record/room",
            get({
                let node_recording = node_recording.clone();
                move || {
                    let node_recording = node_recording.clone();
                    async move {
                        axum::Json(api::recorder::RecordStatusResponse {
                            recording: matches!(
                                *node_recording.lock().unwrap(),
                                NodeRecording::Active
                            ),
                            audio: Some(false),
                            video: Some(true),
                        })
                    }
                }
            }),
        )
        .route(
            "/api/recordings",
            get({
                let node_recording = node_recording.clone();
                let fail_pull = fail_pull.clone();
                move || {
                    let node_recording = node_recording.clone();
                    let fail_pull = fail_pull.clone();
                    async move {
                        if fail_pull.load(Ordering::SeqCst) {
                            return (StatusCode::INTERNAL_SERVER_ERROR, "pull boom")
                                .into_response();
                        }
                        let (status, last_ts) = match *node_recording.lock().unwrap() {
                            NodeRecording::Active => {
                                (Some(api::recorder::RecordingStatus::Active), Some(1))
                            }
                            NodeRecording::Completed => {
                                (Some(api::recorder::RecordingStatus::Completed), Some(2))
                            }
                            NodeRecording::Acked => (None, None),
                        };
                        let sessions = status
                            .map(|status| {
                                vec![api::recorder::RecordingSession {
                                    id: Some("1001".to_string()),
                                    stream: "room".to_string(),
                                    start_ts: 1,
                                    end_ts: None,
                                    duration_ms: None,
                                    mpd_path: "room/1001/manifest.mpd".to_string(),
                                    status,
                                }]
                            })
                            .unwrap_or_default();
                        axum::Json(api::recorder::PullRecordingsResponse { sessions, last_ts })
                            .into_response()
                    }
                }
            })
            .patch({
                let node_recording = node_recording.clone();
                let ack_calls = ack_calls.clone();
                move |axum::Json(req): axum::Json<api::recorder::AckRecordingsRequest>| {
                    let node_recording = node_recording.clone();
                    let ack_calls = ack_calls.clone();
                    async move {
                        *node_recording.lock().unwrap() = NodeRecording::Acked;
                        ack_calls.fetch_add(1, Ordering::SeqCst);
                        axum::Json(api::recorder::AckRecordingsResponse {
                            acked: req.records.len(),
                        })
                    }
                }
            })
            .delete(|| async {
                axum::Json(api::recorder::DeleteRecordingsResponse {
                    deleted: 1,
                    removed_dirs: 0,
                })
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let liveman = listener.local_addr().unwrap();
    let mut cfg = liveman::config::Config::default();
    cfg.http.listen = liveman;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.recorder.storage = storage::StorageConfig::Fs {
        root: dir.path().to_string_lossy().into_owned(),
    };
    cfg.record_sync.enabled = true;
    cfg.record_sync.tick_ms = 20;
    cfg.nodes = vec![node("a", addr, "token-a")];
    cfg.validate().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(liveman::serve(cfg, listener, async {
        let _ = shutdown_rx.await;
    }));

    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let pulled: api::recorder::PullRecordingsResponse = client
                .get(format!("http://{liveman}/api/recordings?limit=10"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if pulled
                .sessions
                .iter()
                .any(|session| session.id.as_deref() == Some("1001"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(ack_calls.load(Ordering::SeqCst), 0);

    let ack_active: api::recorder::AckRecordingsResponse = client
        .patch(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "1001" }],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ack_active.acked, 0);
    assert_eq!(ack_calls.load(Ordering::SeqCst), 0);

    let protected: api::recorder::DeleteRecordingsResponse = client
        .delete(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "1001" }],
            "delete_files": true,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(protected.deleted, 0);
    assert_eq!(protected.removed_dirs, 0);
    assert!(record_dir.exists());

    // Fail closed with 502 if an online node cannot be queried for safety state.
    fail_pull.store(true, Ordering::SeqCst);
    let patch_failed = client
        .patch(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "1001" }],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(patch_failed.status(), StatusCode::BAD_GATEWAY);
    let delete_failed = client
        .delete(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "1001" }],
            "delete_files": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(delete_failed.status(), StatusCode::BAD_GATEWAY);
    assert!(record_dir.exists());
    fail_pull.store(false, Ordering::SeqCst);

    *node_recording.lock().unwrap() = NodeRecording::Completed;
    tokio::time::timeout(Duration::from_secs(5), async {
        while ack_calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    let deleted: api::recorder::DeleteRecordingsResponse = client
        .delete(format!("http://{liveman}/api/recordings"))
        .json(&serde_json::json!({
            "records": [{ "stream": "room", "record": "1001" }],
            "delete_files": true,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted.deleted, 1);
    assert_eq!(deleted.removed_dirs, 1);
    assert!(!record_dir.exists());

    let _ = shutdown_tx.send(());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn cable_messages_api_parity_broadcast_targeted_and_sse() {
    let make_stream = |pub_id: Option<&str>, sub_id: Option<&str>| {
        vec![api::response::Stream {
            id: "room".to_string(),
            created_at: 1,
            provisioned: false,
            on_demand: false,
            codecs: Vec::new(),
            cables: Vec::new(),
            publish: api::response::PubSub {
                leave_at: 0,
                sessions: pub_id
                    .into_iter()
                    .map(|id| api::response::Session {
                        id: id.to_string(),
                        created_at: 1,
                        leave_at: 0,
                        state: api::response::RTCPeerConnectionState::Connected,
                        cascade: None,
                        has_data_channel: false,
                        stats: Default::default(),
                    })
                    .collect(),
            },
            subscribe: api::response::PubSub {
                leave_at: 0,
                sessions: sub_id
                    .into_iter()
                    .map(|id| api::response::Session {
                        id: id.to_string(),
                        created_at: 1,
                        leave_at: 0,
                        state: api::response::RTCPeerConnectionState::Connected,
                        cascade: None,
                        has_data_channel: false,
                        stats: Default::default(),
                    })
                    .collect(),
            },
            stats: Default::default(),
            stats_scope: Default::default(),
        }]
    };

    let targeted_calls = Arc::new(Mutex::new(Vec::<String>::new()));

    let boot_cable_node = |alias: &'static str,
                           streams_payload: Vec<api::response::Stream>,
                           receivers: usize,
                           sse_b64: &'static str,
                           targeted_calls: Arc<Mutex<Vec<String>>>| async move {
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route(
                "/api/streams/",
                get(move || {
                    let payload = streams_payload.clone();
                    async move { axum::Json(payload) }
                }),
            )
            .route(
                api::path::route::STREAM_CABLE_MESSAGES,
                axum::routing::post(
                    move |Path((stream, _label)): Path<(String, String)>,
                          axum_extra::extract::Query(q): axum_extra::extract::Query<
                        api::request::CableMessageInjectQuery,
                    >,
                          axum::Json(_body): axum::Json<api::request::CableMessageInject>| {
                        let targeted_calls = targeted_calls.clone();
                        async move {
                            if stream != "room" {
                                return (StatusCode::NOT_FOUND, "stream not found").into_response();
                            }
                            if let Some(session) = q.session {
                                targeted_calls.lock().unwrap().push(format!("{alias}:{session}"));
                            }
                            axum::Json(api::response::CableMessageInjected { receivers })
                                .into_response()
                        }
                    },
                )
                .get(move |Path((stream, _label)): Path<(String, String)>| async move {
                    if stream != "room" {
                        return (StatusCode::NOT_FOUND, "stream not found").into_response();
                    }
                    let payload = serde_json::to_string(&api::response::CableMessage {
                        data: Some(sse_b64.to_string()),
                        lagged: None,
                    })
                    .unwrap();
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(format!("data: {payload}\n\n")))
                        .unwrap()
                }),
            );
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    };

    let addr_a = boot_cable_node(
        "a",
        make_stream(Some("pub-a"), None),
        2,
        "YQ==",
        targeted_calls.clone(),
    )
    .await;
    let addr_b = boot_cable_node(
        "b",
        make_stream(None, Some("sub-b")),
        3,
        "Yg==",
        targeted_calls.clone(),
    )
    .await;

    let (liveman, shutdown_tx) = boot_liveman(vec![
        node("a", addr_a, "token-a"),
        node("b", addr_b, "token-b"),
    ])
    .await;
    let client = reqwest::Client::new();
    wait_for_nodes(&client, liveman).await;

    // Missing stream returns 404.
    let missing = client
        .post(format!(
            "http://{liveman}/api/streams/missing/cables/events/messages"
        ))
        .json(&serde_json::json!({ "data": "hi" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // Invalid body returns 400.
    let invalid = client
        .post(format!(
            "http://{liveman}/api/streams/room/cables/events/messages"
        ))
        .header(header::CONTENT_TYPE, "application/json")
        .body("{bad json")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    // Broadcast fans out to both hosting nodes and sums receivers.
    let broadcast: api::response::CableMessageInjected = client
        .post(format!(
            "http://{liveman}/api/streams/room/cables/events/messages"
        ))
        .json(&serde_json::json!({ "data": "hello" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(broadcast.receivers, 5);

    // Targeted injection routes strictly to the node owning the session.
    let targeted: api::response::CableMessageInjected = client
        .post(format!(
            "http://{liveman}/api/streams/room/cables/events/messages?session=sub-b"
        ))
        .json(&serde_json::json!({ "data": "direct" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(targeted.receivers, 3);
    assert_eq!(*targeted_calls.lock().unwrap(), vec!["b:sub-b".to_string()]);

    let missing_session = client
        .post(format!(
            "http://{liveman}/api/streams/room/cables/events/messages?session=no-such"
        ))
        .json(&serde_json::json!({ "data": "direct" }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_session.status(), StatusCode::NOT_FOUND);

    // SSE returns 404 on unknown stream and merges events from both nodes.
    let sse_missing = client
        .get(format!(
            "http://{liveman}/api/streams/missing/cables/events/messages"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_missing.status(), StatusCode::NOT_FOUND);

    let mut sse_resp = client
        .get(format!(
            "http://{liveman}/api/streams/room/cables/events/messages"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let body = tokio::time::timeout(Duration::from_secs(5), async {
        let mut buf = String::new();
        while !buf.contains("YQ==") || !buf.contains("Yg==") {
            let chunk = sse_resp.chunk().await.unwrap().expect("SSE ended early");
            buf.push_str(&String::from_utf8_lossy(&chunk));
        }
        buf
    })
    .await
    .unwrap();
    assert!(body.contains("YQ=="));
    assert!(body.contains("Yg=="));

    let _ = shutdown_tx.send(());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn publisherless_cable_stream_routes_whep_up_to_sub_max_without_cascading() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let events_stream = vec![api::response::Stream {
        id: "room-events".to_string(),
        created_at: 1,
        provisioned: false,
        on_demand: false,
        codecs: Vec::new(),
        cables: Vec::new(),
        publish: api::response::PubSub {
            leave_at: 0,
            sessions: Vec::new(),
        },
        subscribe: api::response::PubSub {
            leave_at: 0,
            sessions: Vec::new(),
        },
        stats: Default::default(),
        stats_scope: Default::default(),
    }];

    let next_session = Arc::new(AtomicUsize::new(0));
    let next_for_whep = next_session.clone();
    let listener_a = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let app_a = Router::new()
        .route(
            "/api/streams/",
            get(move || {
                let body = events_stream.clone();
                async move { axum::Json(body) }
            }),
        )
        .route(
            "/whep/{stream}",
            axum::routing::post(move |Path(stream): Path<String>| {
                let next = next_for_whep.clone();
                async move {
                    let id = next.fetch_add(1, Ordering::SeqCst);
                    Response::builder()
                        .status(StatusCode::CREATED)
                        .header(
                            header::LOCATION,
                            api::path::session(&stream, &format!("s-{id}")),
                        )
                        .header("x-upstream-node", "a")
                        .body(Body::from("answer"))
                        .unwrap()
                }
            }),
        )
        .route(
            "/session/{stream}/{session}",
            axum::routing::patch(|| async { StatusCode::NO_CONTENT })
                .delete(|| async { StatusCode::NO_CONTENT }),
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

    let first = client
        .post(format!("http://{liveman}/whep/room-events"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);
    assert_eq!(first.headers()["x-upstream-node"], "a");
    let location = first.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_string();

    let patched = client
        .patch(format!("http://{liveman}{location}"))
        .body("candidate")
        .send()
        .await
        .unwrap();
    assert_eq!(patched.status(), StatusCode::NO_CONTENT);

    // Exhausting sub_max on the publisher-less host must fail with 503 rather
    // than allocating a broken RTP cascade to node `b`.
    let second = client
        .post(format!("http://{liveman}/whep/room-events"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(second.text().await.unwrap(), "no available node");
    assert!(calls_b.lock().unwrap().is_empty());

    let deleted = client
        .delete(format!("http://{liveman}{location}"))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    let third = client
        .post(format!("http://{liveman}/whep/room-events"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(third.status(), StatusCode::CREATED);
    assert_eq!(third.headers()["x-upstream-node"], "a");
    assert!(calls_b.lock().unwrap().is_empty());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn whep_overflow_cascades_from_active_publisher_not_empty_shell() {
    let empty_shell = vec![api::response::Stream {
        id: "room".to_string(),
        created_at: 1,
        provisioned: false,
        on_demand: false,
        codecs: Vec::new(),
        cables: Vec::new(),
        publish: api::response::PubSub {
            leave_at: 0,
            sessions: Vec::new(),
        },
        subscribe: api::response::PubSub {
            leave_at: 0,
            sessions: Vec::new(),
        },
        stats: Default::default(),
        stats_scope: Default::default(),
    }];
    let active_full = vec![api::response::Stream {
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

    let cascade_calls_a = Arc::new(Mutex::new(Vec::<String>::new()));
    let cascade_calls_b = Arc::new(Mutex::new(Vec::<String>::new()));

    let listener_a = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let a_cascades = cascade_calls_a.clone();
    let app_a = Router::new()
        .route(
            "/api/streams/",
            get(move || {
                let body = empty_shell.clone();
                async move { axum::Json(body) }
            }),
        )
        .route(
            "/api/cascade/{stream}",
            axum::routing::post(move |Path(stream): Path<String>| {
                let calls = a_cascades.clone();
                async move {
                    calls.lock().unwrap().push(stream);
                    StatusCode::OK
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener_a, app_a).await.unwrap();
    });

    let listener_b = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let b_cascades = cascade_calls_b.clone();
    let app_b = Router::new()
        .route(
            "/api/streams/",
            get(move || {
                let body = active_full.clone();
                async move { axum::Json(body) }
            }),
        )
        .route(
            "/api/cascade/{stream}",
            axum::routing::post(move |Path(stream): Path<String>| {
                let calls = b_cascades.clone();
                async move {
                    calls.lock().unwrap().push(stream);
                    StatusCode::OK
                }
            }),
        );
    tokio::spawn(async move {
        axum::serve(listener_b, app_b).await.unwrap();
    });

    let (addr_c, _calls_c) = boot_upstream("c", "token-c").await;
    let mut node_a = node("a", addr_a, "token-a");
    node_a.sub_max = Some(10);
    let mut node_b = node("b", addr_b, "token-b");
    node_b.sub_max = Some(1);
    let mut node_c = node("c", addr_c, "token-c");
    node_c.sub_max = Some(10);

    let (liveman, _shutdown) = boot_liveman(vec![node_a, node_b, node_c]).await;
    let client = reqwest::Client::new();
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
            let nodes = value.as_array().unwrap();
            if nodes.len() == 3 && nodes.iter().all(|n| n["status"] == "running") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let viewer = client
        .post(format!("http://{liveman}/whep/room"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(viewer.status(), StatusCode::CREATED);
    assert_eq!(viewer.headers()["x-upstream-node"], "c");

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !cascade_calls_b.lock().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(cascade_calls_a.lock().unwrap().is_empty());
    assert_eq!(*cascade_calls_b.lock().unwrap(), vec!["room".to_string()]);
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn publisherless_eager_stream_does_not_cascade_before_snapshot() {
    let listener_a = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let app_a = Router::new()
        .route("/api/streams/", get(streams))
        .route(
            "/api/streams/room-events",
            axum::routing::post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/whep/room-events",
            axum::routing::post(|| async {
                Response::builder()
                    .status(StatusCode::CREATED)
                    .header(header::LOCATION, "/session/room-events/s-a")
                    .header("x-upstream-node", "a")
                    .body(Body::from("answer"))
                    .unwrap()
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

    let created = client
        .post(format!("http://{liveman}/api/streams/room-events?nodes=a"))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::NO_CONTENT);

    let first = client
        .post(format!("http://{liveman}/whep/room-events"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::CREATED);
    assert_eq!(first.headers()["x-upstream-node"], "a");

    let second = client
        .post(format!("http://{liveman}/whep/room-events"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(second.text().await.unwrap(), "no available node");
    assert!(calls_b.lock().unwrap().is_empty());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn whep_overflow_does_not_reuse_full_draining_shell() {
    let session = |id: &str| api::response::Session {
        id: id.to_string(),
        created_at: 1,
        leave_at: 0,
        state: api::response::RTCPeerConnectionState::Connected,
        cascade: None,
        has_data_channel: false,
        stats: Default::default(),
    };
    let stream = |leave_at, publish, subscribe| api::response::Stream {
        id: "room".to_string(),
        created_at: 1,
        provisioned: false,
        on_demand: false,
        codecs: Vec::new(),
        cables: Vec::new(),
        publish: api::response::PubSub {
            leave_at,
            sessions: publish,
        },
        subscribe: api::response::PubSub {
            leave_at: 0,
            sessions: subscribe,
        },
        stats: Default::default(),
        stats_scope: Default::default(),
    };
    let draining_full = stream(
        123,
        Vec::new(),
        vec![session("old-sub-1"), session("old-sub-2")],
    );
    let active_full = stream(0, vec![session("pub")], vec![session("sub")]);

    let (addr_a, _calls_a) = boot_upstream_with_streams("a", "token-a", vec![draining_full]).await;
    let (addr_b, _calls_b) = boot_upstream_with_streams("b", "token-b", vec![active_full]).await;
    let (addr_c, _calls_c) = boot_upstream("c", "token-c").await;
    let mut node_a = node("a", addr_a, "token-a");
    node_a.sub_max = Some(2);
    let mut node_b = node("b", addr_b, "token-b");
    node_b.sub_max = Some(1);
    let mut node_c = node("c", addr_c, "token-c");
    node_c.sub_max = Some(1);

    let (liveman, _shutdown) = boot_liveman(vec![node_a, node_b, node_c]).await;
    let client = reqwest::Client::new();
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
            let nodes = value.as_array().unwrap();
            if nodes.len() == 3 && nodes.iter().all(|n| n["status"] == "running") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();

    let viewer = client
        .post(format!("http://{liveman}/whep/room"))
        .body("offer")
        .send()
        .await
        .unwrap();
    assert_eq!(viewer.status(), StatusCode::CREATED);
    assert_eq!(viewer.headers()["x-upstream-node"], "c");
}
