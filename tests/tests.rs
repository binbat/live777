use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(feature = "metrics")]
use std::sync::Once;

use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use tokio::net::TcpListener;
use tokio::sync::Notify;
#[cfg(any(feature = "rsmpeg", feature = "metrics"))]
use tokio_util::sync::CancellationToken;
use webrtc::media_stream::MediaStreamTrack;
#[cfg(any(feature = "metrics", feature = "usage", feature = "target-whip"))]
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::peer_connection::{PeerConnection, RTCSessionDescription};

mod common;
use common::shutdown_signal;

#[cfg(any(feature = "rsmpeg", feature = "metrics"))]
const CONNECTION_WAIT_ATTEMPTS: usize = 300;

/// Metrics registration is process-global and panics on a second call;
/// nextest isolates test processes, but plain `cargo test` shares one, so
/// every test that needs the registry must go through this single `Once`.
#[cfg(feature = "metrics")]
static METRICS_REGISTER: Once = Once::new();

#[tokio::test]
async fn test_liveion_simple() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
        .await
        .unwrap();

    assert_eq!(http::StatusCode::OK, res.status());

    let body = res.json::<Vec<api::response::Stream>>().await.unwrap();

    assert!(body.is_empty());
}

#[tokio::test]
async fn test_live777_env_config_binary() {
    let port = portpicker::pick_unused_port().unwrap();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("live777.toml");
    std::fs::write(
        &config_path,
        r#"
[http]
listen = "127.0.0.1:1"
[auth]
tokens = ["file-token"]
[log]
level = "off"
[webrtc]
ice_addrs = ["udp://auto"]
[rtsp]
listen = "127.0.0.1:0"
[stream.FileStream]
on_demand = false
"#,
    )
    .unwrap();

    let mut command = tokio::process::Command::new(crate::bin_path!("live777"));
    command
        .arg("--config")
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| key.starts_with("LIVE777__")) {
            command.env_remove(key);
        }
    }
    command
        .env("LIVE777__HTTP__LISTEN", addr.to_string())
        .env("LIVE777__AUTH__TOKENS", r#"["env-token"]"#)
        .env("LIVE777__WEBRTC__ICE_ADDRS", r#"["udp://127.0.0.1:0"]"#)
        .env("LIVE777__STREAM", r#"{"CameraA":{"on_demand":true}}"#);
    let mut child = command.spawn().unwrap();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(200))
        .build()
        .unwrap();
    let url = format!("http://{addr}{}", api::path::streams(""));
    let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("live777 exited before serving HTTP: {status}");
            }
            if let Ok(response) = client.get(&url).send().await {
                break response;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);

    let response = client
        .get(&url)
        .bearer_auth("file-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);

    let response = client
        .get(&url)
        .bearer_auth("env-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let streams = response.json::<Vec<api::response::Stream>>().await.unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].id, "CameraA");
    assert!(streams[0].on_demand);
    assert!(streams[0].provisioned);

    child.kill().await.unwrap();
    child.wait().await.unwrap();
}

#[tokio::test]
async fn test_live777_env_config_binary_no_file_and_error_exit() {
    let port = portpicker::pick_unused_port().unwrap();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let temp = tempfile::tempdir().unwrap();
    let missing_config = temp.path().join("does-not-exist.toml");

    let mut command = tokio::process::Command::new(crate::bin_path!("live777"));
    command
        .arg("--config")
        .arg(&missing_config)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| key.starts_with("LIVE777__")) {
            command.env_remove(key);
        }
    }
    command
        .env("LIVE777__HTTP__LISTEN", addr.to_string())
        .env("LIVE777__LOG__LEVEL", "off")
        .env("LIVE777__AUTH__TOKENS__0", "env-token-0")
        .env("LIVE777__AUTH__TOKENS__1", "env-token-1")
        .env("LIVE777__WEBRTC__ICE_ADDRS__0", "udp://127.0.0.1:0");
    #[cfg(feature = "rtsp")]
    command.env("LIVE777__RTSP__LISTEN", "127.0.0.1:0");
    let mut child = command.spawn().unwrap();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(200))
        .build()
        .unwrap();
    let url = format!("http://{addr}{}", api::path::streams(""));
    let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("live777 exited before serving HTTP: {status}");
            }
            if let Ok(response) = client.get(&url).send().await {
                break response;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);

    for token in ["env-token-0", "env-token-1"] {
        let response = client.get(&url).bearer_auth(token).send().await.unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
        let streams = response.json::<Vec<api::response::Stream>>().await.unwrap();
        assert!(streams.is_empty());
    }

    child.kill().await.unwrap();
    child.wait().await.unwrap();

    let mut bad_command = tokio::process::Command::new(crate::bin_path!("live777"));
    bad_command
        .arg("--config")
        .arg(&missing_config)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| key.starts_with("LIVE777__")) {
            bad_command.env_remove(key);
        }
    }
    bad_command
        .env("LIVE777__AUTH__SECRET", "super-secret-value")
        .env(
            "LIVE777__ICE_SERVERS",
            r#"[{"urls":["turn:x"],"credential":987654}]"#,
        );
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), bad_command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("LIVE777__ICE_SERVERS"), "{stderr}");
    assert!(!stderr.contains("LIVE777__AUTH__SECRET"), "{stderr}");
    assert!(!stderr.contains("987654"), "{stderr}");
    assert!(!stderr.contains("super-secret-value"), "{stderr}");
}

#[tokio::test]
async fn test_live777_env_config_nat_1to1() {
    let temp = tempfile::tempdir().unwrap();
    let missing_config = temp.path().join("does-not-exist.toml");

    for (extra_env, expected_errors) in [
        (
            vec![
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IPS", r#"["203.0.113.10"]"#),
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IP_TYPE", "srflx"),
            ],
            vec!["webrtc.ice_external_ip_type", "ice_lite = false"],
        ),
        (
            vec![
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IPS", r#"["0.0.0.0"]"#),
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IP_TYPE", "host"),
            ],
            vec!["webrtc.ice_external_ips"],
        ),
        (
            vec![
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IPS", r#"["203.0.113.10"]"#),
                ("LIVE777__WEBRTC__ICE_EXTERNAL_IP_TYPE", "relay"),
            ],
            vec!["LIVE777__WEBRTC__ICE_EXTERNAL_IP_TYPE"],
        ),
    ] {
        let mut command = tokio::process::Command::new(crate::bin_path!("live777"));
        command
            .arg("--config")
            .arg(&missing_config)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        for (key, _) in std::env::vars_os() {
            if key.to_str().is_some_and(|key| key.starts_with("LIVE777__")) {
                command.env_remove(key);
            }
        }
        command
            .env("LIVE777__LOG__LEVEL", "off")
            .envs(extra_env.iter().copied());
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            !output.status.success(),
            "expected startup failure: {extra_env:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        for expected in expected_errors {
            assert!(
                stderr.contains(expected),
                "expected stderr to contain '{expected}' for {extra_env:?}:\n{stderr}"
            );
        }
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_liveman_env_config_binary() {
    let port = portpicker::pick_unused_port().unwrap();
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let temp = tempfile::tempdir().unwrap();
    let config_path = temp.path().join("liveman.toml");
    std::fs::write(
        &config_path,
        r#"
[http]
listen = "127.0.0.1:1"
[auth]
tokens = ["file-token"]
[log]
level = "off"
[[nodes]]
alias = "file-node"
url = "http://127.0.0.1:1"
"#,
    )
    .unwrap();

    let mut command = tokio::process::Command::new(crate::bin_path!("liveman"));
    command
        .current_dir(temp.path())
        .arg("--config")
        .arg(&config_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| key.starts_with("LIVEMAN__")) {
            command.env_remove(key);
        }
    }
    command
        .env("LIVEMAN__HTTP__LISTEN", addr.to_string())
        .env(
            "LIVEMAN__DATABASE__URL",
            "sqlite://./test-liveman.db?mode=rwc",
        )
        .env("LIVEMAN__AUTH__TOKENS__0", "env-token")
        .env("LIVEMAN__NODES__0__ALIAS", "env-node")
        .env("LIVEMAN__NODES__0__URL", "http://127.0.0.1:17777")
        .env("LIVEMAN__NODES__0__MODE", "sse");
    let mut child = command.spawn().unwrap();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(200))
        .build()
        .unwrap();
    let url = format!("http://{addr}/api/nodes/");
    let response = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("liveman exited before serving HTTP: {status}");
            }
            if let Ok(response) = client.get(&url).send().await {
                break response;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);

    let response = client
        .get(&url)
        .bearer_auth("file-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);

    let response = client
        .get(&url)
        .bearer_auth("env-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    let nodes = response.json::<Vec<serde_json::Value>>().await.unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["alias"], "env-node");
    assert_eq!(nodes[0]["url"], "http://127.0.0.1:17777");

    child.kill().await.unwrap();
    child.wait().await.unwrap();

    let missing_config = temp.path().join("does-not-exist.toml");
    let mut bad_command = tokio::process::Command::new(crate::bin_path!("liveman"));
    bad_command
        .current_dir(temp.path())
        .arg("--config")
        .arg(&missing_config)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| key.starts_with("LIVEMAN__")) {
            bad_command.env_remove(key);
        }
    }
    bad_command
        .env("LIVEMAN__AUTH__SECRET", "super-secret-value")
        .env("LIVEMAN__NODES__0__SUB_MAX", "not-an-int");
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), bad_command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("LIVEMAN__NODES__0__SUB_MAX"), "{stderr}");
    assert!(!stderr.contains("LIVEMAN__AUTH__SECRET"), "{stderr}");
    assert!(!stderr.contains("super-secret-value"), "{stderr}");
}

#[tokio::test]
async fn test_liveion_info() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::get(format!("http://{addr}{}", api::path::INFO))
        .await
        .unwrap();

    assert_eq!(http::StatusCode::OK, res.status());

    let body = res.json::<api::response::ServerInfo>().await.unwrap();

    assert!(!body.version.is_empty());
    // Non-tag builds are git-describe style and embed the hash
    // ("v0.10.1-3-gb789a64"); at a tag checkout the version is exactly the
    // tag and the hash only appears in the separate git_hash field.
    assert!(
        body.version.contains(&body.git_hash)
            || body.version == format!("v{}", env!("CARGO_PKG_VERSION"))
    );
    assert!(!body.git_hash.is_empty());
    assert!(!body.build_time.is_empty());
    assert!(body.features.iter().all(|f| !f.is_empty()));

    #[cfg(feature = "recorder")]
    assert!(body.features.contains(&"recorder".to_string()));
    #[cfg(not(feature = "recorder"))]
    assert!(!body.features.contains(&"recorder".to_string()));

    #[cfg(feature = "cascade")]
    assert!(body.features.contains(&"cascade".to_string()));
    #[cfg(not(feature = "cascade"))]
    assert!(!body.features.contains(&"cascade".to_string()));
}

/// Issue #523: `POST /api/record/{stream}` must accept a missing body —
/// `StartRecordRequest` defaults to `audio: true, video: true`, so a plain
/// empty POST is the natural "record with defaults" call. Setting both tracks
/// to `false` returns 400, a JSON Content-Type still demands valid JSON, and
/// any other Content-Type stays a 415. The stream does not exist here, so a
/// request that passed extraction and validation deterministically fails
/// inside the handler with 500.
#[cfg(feature = "recorder")]
#[tokio::test]
async fn test_record_start_body_handling() {
    let cfg = liveion::config::Config::default();
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let client = reqwest::Client::new();
    let url = format!("http://{addr}{}", api::path::record("no-such-stream"));

    // No body, no Content-Type: defaults to audio+video and passes validation.
    let res = client.post(&url).send().await.unwrap();
    assert_eq!(http::StatusCode::INTERNAL_SERVER_ERROR, res.status());

    // An explicit empty JSON object takes the same path.
    let res = client
        .post(&url)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::INTERNAL_SERVER_ERROR, res.status());

    // Disabling both tracks is rejected with 400.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "audio": false, "video": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());

    // Disabling only one track passes validation and reaches the missing-stream error.
    let res = client
        .post(&url)
        .json(&serde_json::json!({ "video": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::INTERNAL_SERVER_ERROR, res.status());

    // A JSON Content-Type still requires a valid JSON body.
    let res = client
        .post(&url)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());

    // A non-JSON Content-Type is still rejected.
    let res = client
        .post(&url)
        .header(http::header::CONTENT_TYPE, "text/plain")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::UNSUPPORTED_MEDIA_TYPE, res.status());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_liveman_nodes_carry_node_build_info() {
    // A liveion node behind a poll-mode liveman: the nodes API must carry
    // the node's own `GET /api/info` (version/git hash/build time) once
    // liveman's node-info pass has fetched it.
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let node_addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let mut cfg = liveman::config::Config::default();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    cfg.http.listen = liveman_addr;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![liveman::config::Node {
        alias: "node0".to_string(),
        url: format!("http://{node_addr}"),
        ..Default::default()
    }];
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));

    // The node-info pass runs at startup and is woken whenever a node comes
    // online without a fresh fetch; the nodes-API request itself drives the
    // first streams poll that marks the node online, so the info shows up
    // within a poll round.
    let nodes_url = format!("http://{liveman_addr}/api/nodes/");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let info = loop {
        let nodes = reqwest::get(&nodes_url)
            .await
            .unwrap()
            .json::<Vec<serde_json::Value>>()
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["alias"], "node0");
        if let Some(info) = nodes[0].get("info") {
            break info.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node build info did not show up in /api/nodes/"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };

    let info: api::response::ServerInfo = serde_json::from_value(info).unwrap();
    assert!(!info.version.is_empty());
    assert!(!info.git_hash.is_empty());
    assert!(!info.build_time.is_empty());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_liveman_nodes_sse_delay() {
    // SSE-mode nodes have no streams poll to measure an RTT from; the SSE
    // connect handshake (and the periodic build-info fetch) must feed the
    // Delay column instead of leaving it at "-" forever.
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let node_addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let mut cfg = liveman::config::Config::default();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    cfg.http.listen = liveman_addr;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![liveman::config::Node {
        alias: "node0".to_string(),
        url: format!("http://{node_addr}"),
        mode: liveman::config::UpdateMode::Sse,
        ..Default::default()
    }];
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));

    // The SSE connect runs at liveman startup, so the RTT sample lands
    // within the first contact.
    let nodes_url = format!("http://{liveman_addr}/api/nodes/");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let nodes = reqwest::get(&nodes_url)
            .await
            .unwrap()
            .json::<Vec<serde_json::Value>>()
            .await
            .unwrap();
        assert_eq!(nodes.len(), 1);
        let duration = nodes[0]["duration"].as_str().unwrap_or_default();
        if duration
            .strip_suffix("ms")
            .and_then(|ms| ms.parse::<u64>().ok())
            .is_some()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "SSE node delay stayed at \"{duration}\" instead of an RTT sample"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_liveman_streams_sse() {
    // liveman's dashboard SSE endpoint (`GET /api/sse/streams`, the
    // counterpart of liveion's): it must push the merged cluster view as
    // SSE data events — an initial snapshot immediately, then an updated
    // snapshot when the node's stream set changes. The node is poll-mode,
    // so the update arrives through the SSE loop's idle cadence, which
    // drives liveman's throttled lazy poll.
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let node_addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let mut cfg = liveman::config::Config::default();
    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    cfg.http.listen = liveman_addr;
    cfg.database.url = "sqlite::memory:".to_string();
    cfg.nodes = vec![liveman::config::Node {
        alias: "node0".to_string(),
        url: format!("http://{node_addr}"),
        ..Default::default()
    }];
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));

    let mut resp = reqwest::Client::new()
        .get(format!("http://{liveman_addr}{}", api::path::streams_sse()))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::OK, resp.status());

    // Accumulate body chunks and pop complete `data:` events ("\n\n"
    // terminated); keep-alive comment lines are ignored.
    async fn next_sse_data(resp: &mut reqwest::Response, buffer: &mut String) -> String {
        loop {
            if let Some((event, rest)) = buffer.split_once("\n\n") {
                let event = event.to_string();
                *buffer = rest.to_string();
                let data: String = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(|line| line.trim_start())
                    .collect();
                if !data.is_empty() {
                    return data;
                }
                continue;
            }
            let chunk = resp.chunk().await.unwrap().expect("SSE stream ended");
            buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
    }

    let mut buffer = String::new();

    // The initial snapshot is sent immediately: no streams yet.
    let initial: Vec<serde_json::Value> = serde_json::from_str(
        &tokio::time::timeout(
            std::time::Duration::from_secs(15),
            next_sse_data(&mut resp, &mut buffer),
        )
        .await
        .expect("liveman SSE did not send the initial snapshot"),
    )
    .expect("initial SSE snapshot");
    assert!(initial.is_empty());

    // A stream appears on the node: a later snapshot must carry it (the
    // idle-cadence poll makes this a couple of seconds at worst; allow
    // generous slack for CI).
    reqwest::Client::new()
        .post(format!("http://{node_addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    let found = tokio::time::timeout(std::time::Duration::from_secs(30), async move {
        loop {
            let streams: Vec<serde_json::Value> =
                serde_json::from_str(&next_sse_data(&mut resp, &mut buffer).await)
                    .expect("SSE snapshot");
            if streams.iter().any(|s| s["id"] == "-") {
                return streams;
            }
        }
    })
    .await
    .expect("liveman SSE did not push the new stream in time");

    let stream = found.iter().find(|s| s["id"] == "-").unwrap();
    assert_eq!(stream["statsScope"], "node");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_liveman_cluster_state_and_ha_leader_failover() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let record_hits = Arc::new(AtomicUsize::new(0));
    let record_hits_handler = record_hits.clone();
    let mock_router = axum::Router::new()
        .route(
            "/api/streams/",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!([{
                    "id": "cam-ha",
                    "createdAt": 1,
                    "publish": { "leaveAt": 0, "sessions": [] },
                    "subscribe": { "leaveAt": 0, "sessions": [] },
                    "codecs": []
                }]))
            }),
        )
        .route(
            "/api/record/{stream}",
            axum::routing::get(move || {
                let hits = record_hits_handler.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({ "recording": true }))
                }
            }),
        );
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mock_listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let dir = tempfile::tempdir().unwrap();
    let db_url = format!("sqlite://{}?mode=rwc", dir.path().join("ha.db").display());
    let make_cfg = |listen: SocketAddr, tick_ms: u64| {
        let mut cfg = liveman::config::Config::default();
        cfg.http.listen = listen;
        cfg.database.url = db_url.clone();
        cfg.cluster_state.leader_lease_ttl_secs = 4;
        cfg.auto_record.enabled = true;
        cfg.auto_record.auto_streams = vec!["*".to_string()];
        cfg.auto_record.tick_ms = tick_ms;
        cfg.auto_record.max_recording_seconds = 0;
        cfg.record_sync.enabled = false;
        cfg.nodes = vec![liveman::config::Node {
            alias: "node0".to_string(),
            url: format!("http://{mock_addr}"),
            ..Default::default()
        }];
        cfg.validate().unwrap();
        cfg
    };

    let listener_a = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let (stop_a_tx, stop_a_rx) = tokio::sync::oneshot::channel::<()>();
    let handle_a = tokio::spawn(liveman::serve(
        make_cfg(addr_a, 100),
        listener_a,
        async move {
            let _ = stop_a_rx.await;
        },
    ));

    let client = reqwest::Client::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if record_hits.load(Ordering::SeqCst) > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "replica A did not acquire recorder leader lease and poll node"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let snap_a: serde_json::Value = client
        .get(format!("http://{addr_a}/api/cluster-state"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snap_a["sessionRouteCount"], 0);
    assert_eq!(snap_a["cascadeIntentCount"], 0);

    let listener_b = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let (stop_b_tx, stop_b_rx) = tokio::sync::oneshot::channel::<()>();
    let handle_b = tokio::spawn(liveman::serve(
        make_cfg(addr_b, 100),
        listener_b,
        async move {
            let _ = stop_b_rx.await;
        },
    ));

    let snap_b_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Ok(resp) = client
            .get(format!("http://{addr_b}/api/cluster-state"))
            .send()
            .await
            && resp.status().is_success()
        {
            let snap_b: serde_json::Value = resp.json().await.unwrap();
            assert_eq!(snap_b["sessionRouteCount"], 0);
            assert_eq!(snap_b["cascadeIntentCount"], 0);
            break;
        }
        assert!(
            tokio::time::Instant::now() < snap_b_deadline,
            "replica B did not serve /api/cluster-state"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Graceful shutdown of replica A must release the recorder lease promptly
    // so replica B takes over well before the 4s lease TTL expires.
    let _ = stop_a_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(5), handle_a)
        .await
        .expect("replica A did not shut down promptly")
        .unwrap();
    let hits_after_a = record_hits.load(Ordering::SeqCst);
    let failover_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if record_hits.load(Ordering::SeqCst) > hits_after_a {
            break;
        }
        assert!(
            tokio::time::Instant::now() < failover_deadline,
            "replica B did not take over recorder lease promptly after replica A stopped"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let _ = stop_b_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(5), handle_b)
        .await
        .expect("replica B did not shut down promptly")
        .unwrap();
}

#[tokio::test]
async fn test_liveion_ipv6() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V6(Ipv6Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
        .await
        .unwrap();

    assert_eq!(http::StatusCode::OK, res.status());

    let body = res.json::<Vec<api::response::Stream>>().await.unwrap();

    assert!(body.is_empty());
}

#[tokio::test]
async fn test_liveion_stream_create() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
        .await
        .unwrap();

    let body = res.json::<Vec<api::response::Stream>>().await.unwrap();

    assert_eq!(1, body.len());
}

#[cfg(feature = "source")]
#[tokio::test]
async fn test_liveion_source_bitrate_api() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let port = 0;

    let listener = TcpListener::bind(SocketAddr::new(ip, port)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let client = reqwest::Client::new();
    let bitrate_url = format!("http://{addr}/api/sources/webcam/bitrate");
    let tier_url = format!("http://{addr}/api/sources/webcam/tier");

    // The bitrate endpoint is read-only telemetry: writes are rejected
    // with 405 regardless of the stream.
    let res = client
        .post(&bitrate_url)
        .json(&serde_json::json!({ "bitrate": 1_000_000 }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::METHOD_NOT_ALLOWED, res.status());
    let res = client.delete(&bitrate_url).send().await.unwrap();
    assert_eq!(http::StatusCode::METHOD_NOT_ALLOWED, res.status());

    // No source registered for the stream: bitrate state query, tier
    // state query, and tier apply all report 404.
    let res = client.get(&bitrate_url).send().await.unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());

    let res = client.get(&tier_url).send().await.unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());

    let res = client
        .post(&tier_url)
        .json(&serde_json::json!({ "tier": "low" }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());
}

#[cfg(feature = "rsmpeg")]
#[tokio::test]
async fn test_livetwo_whipinto_synth_input() {
    common::init_test_environment();

    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    // Publish an in-process synthetic stream through the unified `whip::into`
    // entry point, the same path `whipinto --input synth://...` uses.
    // The empty ICE server list disables ICE servers so the test stays on
    // loopback.
    let ct = CancellationToken::new();
    let handle_whip = tokio::spawn(livetwo::whip::into(
        ct.clone(),
        "synth://vp8?width=320&height=240&fps=15&duration=30".to_string(),
        format!("http://{addr}{}", api::path::whip("-")),
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
        common::loopback_ice_addrs(),
    ));

    let mut result = None;
    let mut last_publish_state = None;
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
            .await
            .unwrap();

        assert_eq!(http::StatusCode::OK, res.status());

        let body = res.json::<Vec<api::response::Stream>>().await.unwrap();

        if let Some(r) = body.into_iter().find(|i| i.id == "-")
            && !r.publish.sessions.is_empty()
        {
            let s = r.publish.sessions[0].clone();
            last_publish_state = Some(s.state);
            if s.state == api::response::RTCPeerConnectionState::Connected {
                result = Some(s);
                break;
            }
        };

        if handle_whip.is_finished() {
            let result_whip = handle_whip.await.unwrap();
            panic!(
                "synth WHIP task exited before publish connected: result={result_whip:?}, last_state={last_publish_state:?}"
            );
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    assert!(
        result.is_some(),
        "Synth publish session did not reach Connected within {}ms: last_state={last_publish_state:?}",
        CONNECTION_WAIT_ATTEMPTS * 100,
    );

    ct.cancel();

    let result_whip = handle_whip.await.unwrap();
    assert!(result_whip.is_ok());
}

/// Parse one counter out of a Prometheus text exposition. `name` is the
/// full series key, including any label set (e.g.
/// `live777_rtp_bytes_total{direction="in"}`).
#[cfg(feature = "metrics")]
fn metric_value(body: &str, name: &str) -> Option<u64> {
    body.lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| match line.split_once(' ') {
            Some((key, value)) if key == name => value.parse().ok(),
            _ => None,
        })
}

/// Issue #252: stream statistics. A synthetic publisher plus a WHEP
/// subscriber must produce non-zero in/out counters, bitrates and
/// server-wide Prometheus totals after the stats tick samples the traffic.
#[cfg(all(feature = "rsmpeg", feature = "metrics"))]
#[tokio::test]
async fn test_liveion_stream_stats() {
    common::init_test_environment();
    METRICS_REGISTER.call_once(liveion::metrics_register);

    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    let ct = CancellationToken::new();
    let handle_whip = tokio::spawn(livetwo::whip::into(
        ct.clone(),
        "synth://vp8?width=320&height=240&fps=15&duration=30".to_string(),
        format!("http://{addr}{}", api::path::whip("-")),
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
        common::loopback_ice_addrs(),
    ));

    // WHEP subscriber; the RTP output goes nowhere in particular, only the
    // server-side session matters here. The empty ICE server list keeps the
    // test on loopback.
    let handle_whep = tokio::spawn(livetwo::whep::from(
        ct.clone(),
        format!("rtp://{ip}"),
        format!("http://{addr}{}", api::path::whep("-")),
        None,
        None,
        None,
        None,
        "control".to_string(),
        Vec::new(),
        common::loopback_ice_addrs(),
    ));

    // Wait until publisher and subscriber are both connected and the stats
    // tick (2 s interval) has sampled real traffic in both directions.
    let mut snapshot = None;
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        let body = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
            .await
            .unwrap()
            .json::<Vec<api::response::Stream>>()
            .await
            .unwrap_or_default();

        if let Some(stream) = body.into_iter().find(|i| i.id == "-") {
            let publish_connected = stream
                .publish
                .sessions
                .first()
                .is_some_and(|s| s.state == api::response::RTCPeerConnectionState::Connected);
            let subscribe_connected = stream
                .subscribe
                .sessions
                .first()
                .is_some_and(|s| s.state == api::response::RTCPeerConnectionState::Connected);
            let stats_ready = stream.stats.publish.bytes > 0
                && stream.stats.publish.bitrate > 0
                && stream.stats.subscribe.bytes > 0
                && stream.stats.subscribe.bitrate > 0;
            if publish_connected && subscribe_connected && stats_ready {
                snapshot = Some(stream);
                break;
            }
        }

        if handle_whip.is_finished() || handle_whep.is_finished() {
            panic!(
                "WHIP/WHEP task exited before stats became ready: whip_ok={:?}, whep_ok={:?}",
                handle_whip.is_finished(),
                handle_whep.is_finished()
            );
        }

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    ct.cancel();

    let stream = snapshot.unwrap_or_else(|| {
        panic!(
            "stream stats did not become ready within {}ms",
            CONNECTION_WAIT_ATTEMPTS * 100
        )
    });
    assert_eq!(stream.stats_scope, api::response::StatsScope::Node);

    // Per-session counters mirror the stream direction: inbound for the
    // publisher, outbound for the subscriber.
    let publish_session_stats = stream.publish.sessions[0].stats.clone();
    assert!(publish_session_stats.bytes > 0);
    assert!(publish_session_stats.packets > 0);
    assert!(publish_session_stats.bitrate > 0);

    let subscribe_session_stats = stream.subscribe.sessions[0].stats.clone();
    assert!(subscribe_session_stats.bytes > 0);
    assert!(subscribe_session_stats.packets > 0);
    assert!(subscribe_session_stats.bitrate > 0);

    // Server-wide totals via the Prometheus endpoint.
    let metrics = reqwest::get(format!("http://{addr}{}", api::path::METRICS))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        metric_value(&metrics, r#"live777_rtp_bytes_total{direction="in"}"#).unwrap_or(0) > 0,
        r#"live777_rtp_bytes_total{{direction="in"}} missing or zero in /metrics:
{metrics}"#
    );
    assert!(
        metric_value(&metrics, r#"live777_rtp_bytes_total{direction="out"}"#).unwrap_or(0) > 0,
        r#"live777_rtp_bytes_total{{direction="out"}} missing or zero in /metrics:
{metrics}"#
    );

    let result_whip = handle_whip.await.unwrap();
    assert!(result_whip.is_ok());
    let result_whep = handle_whep.await.unwrap();
    assert!(result_whep.is_ok());
}

/// Fetch the `"-"` stream snapshot from a test liveion server.
#[cfg(feature = "metrics")]
async fn fetch_stream(addr: &SocketAddr) -> Option<api::response::Stream> {
    reqwest::get(format!("http://{addr}{}", api::path::streams("")))
        .await
        .ok()?
        .json::<Vec<api::response::Stream>>()
        .await
        .ok()?
        .into_iter()
        .find(|i| i.id == "-")
}

/// Fetch the `/metrics` Prometheus exposition from a test liveion server.
#[cfg(feature = "metrics")]
async fn fetch_metrics(addr: &SocketAddr) -> String {
    reqwest::get(format!("http://{addr}{}", api::path::METRICS))
        .await
        .expect("GET /metrics")
        .text()
        .await
        .expect("metrics body")
}

/// Poll the stream snapshot until `pred` holds, returning that snapshot.
#[cfg(feature = "metrics")]
async fn poll_stream_until(
    addr: &SocketAddr,
    what: &str,
    mut pred: impl FnMut(&api::response::Stream) -> bool,
) -> api::response::Stream {
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        if let Some(stream) = fetch_stream(addr).await
            && pred(&stream)
        {
            return stream;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    panic!(
        "timed out waiting for {what} within {}ms",
        CONNECTION_WAIT_ATTEMPTS * 100
    );
}

/// Poll the stream snapshot until the `"-"` stream is gone.
#[cfg(feature = "metrics")]
async fn poll_stream_gone(addr: &SocketAddr, what: &str) {
    for _ in 0..CONNECTION_WAIT_ATTEMPTS {
        if fetch_stream(addr).await.is_none() {
            return;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }
    panic!(
        "timed out waiting for {what} within {}ms",
        CONNECTION_WAIT_ATTEMPTS * 100
    );
}

/// A minimal in-process WHIP publisher whose teardown the test controls
/// precisely: [`RawPublisher::pause_pump`] stops the RTP flow while keeping
/// the peer (and thus the server-side session) alive, and
/// [`RawPublisher::stop`] closes the peer *without* DELETE-ing the WHIP
/// session (deleting the *publish* session takes the whole stream down by
/// design — see `RemovePeerOutcome::PublisherRemoved`).
/// `livetwo::whip::into` cannot be used here: its graceful shutdown always
/// DELETEs first, and aborting it only leaves the server-side peer to the
/// disconnected watchdog, whose teardown does not complete (the local
/// `close()` never surfaces a `Closed` state with this webrtc stack).
#[cfg(any(feature = "metrics", feature = "usage", feature = "target-whip"))]
struct RawPublisher {
    peer: Arc<dyn PeerConnection>,
    pump: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(any(feature = "metrics", feature = "usage", feature = "target-whip"))]
impl RawPublisher {
    /// Publish a single VP8 video track of synthetic RTP packets (the
    /// payload is never decoded, only forwarded and counted) to the `"-"`
    /// stream, returning once the peer is connected and media is flowing.
    #[cfg(feature = "metrics")]
    async fn start(addr: &SocketAddr) -> Self {
        Self::start_authorized(addr, "").await
    }
    #[cfg(any(feature = "metrics", feature = "usage"))]
    async fn start_authorized(addr: &SocketAddr, token: &str) -> Self {
        Self::start_on_stream(addr, "-", token).await
    }
    async fn start_on_stream(addr: &SocketAddr, stream: &str, token: &str) -> Self {
        let gather_complete = Arc::new(Notify::new());
        let publish = livetwo::whip::core::create_publish_peer(
            gather_complete.clone(),
            livetwo::whip::core::PublishPeerOptions {
                ice_servers: Vec::new(),
                ice_addrs: common::loopback_ice_addrs(),
                extra_video_codecs: Vec::new(),
                cable: None,
            },
        )
        .await
        .expect("create publish peer");
        let peer = publish.peer.clone();

        let ssrc = 0x5a5a_5a5a_u32;
        let track_id = "stats-churn-video".to_owned();
        let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
            "stats-churn".to_owned(),
            track_id.clone(),
            track_id,
            RtpCodecKind::Video,
            vec![
                RTCRtpEncodingParameters::default()
                    .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(ssrc))
                    .with_codec(
                        RTCRtpCodec::default()
                            .with_mime_type("video/VP8".to_owned())
                            .with_clock_rate(90_000)
                            .with_channels(0)
                            .with_sdp_fmtp_line(String::new())
                            .with_rtcp_feedback(Vec::new()),
                    ),
            ],
        )));
        peer.add_track(track.clone()).await.expect("add track");

        let offer = peer.create_offer(None).await.expect("create offer");
        peer.set_local_description(offer)
            .await
            .expect("set local description");
        tokio::time::timeout(
            tokio::time::Duration::from_secs(5),
            gather_complete.notified(),
        )
        .await
        .expect("ICE gathering timed out");
        let local = peer
            .local_description()
            .await
            .expect("local description after gathering");

        let res = reqwest::Client::new()
            .post(format!("http://{addr}{}", api::path::whip(stream)))
            .bearer_auth(token)
            .header("content-type", "application/sdp")
            .body(local.sdp)
            .send()
            .await
            .expect("WHIP POST");
        assert_eq!(http::StatusCode::CREATED, res.status());
        let answer = res.text().await.expect("WHIP answer body");
        peer.set_remote_description(
            RTCSessionDescription::answer(answer).expect("parse WHIP answer"),
        )
        .await
        .expect("set remote description");

        livetwo::whip::core::wait_for_peer_connected(
            peer.clone(),
            publish.state_rx.clone(),
            publish.diagnostics.clone(),
        )
        .await
        .expect("publish peer did not connect");

        // The answer may have remapped the dynamic payload type; write
        // packets with the negotiated one.
        let mut payload_type = None;
        for sender in peer.get_senders().await {
            if let Ok(params) = sender.get_parameters().await
                && let Some(codec) = params.rtp_parameters.codecs.first()
            {
                payload_type = Some(codec.payload_type);
            }
        }
        let payload_type = payload_type.expect("negotiated payload type");

        let pump = tokio::spawn(async move {
            let mut seq: u16 = 0;
            let mut timestamp: u32 = 0;
            let mut interval = tokio::time::interval(tokio::time::Duration::from_millis(20));
            loop {
                interval.tick().await;
                let packet = rtc::rtp::packet::Packet::new(
                    rtc::rtp::header::Header::default()
                        .with_version(2)
                        .with_marker(true)
                        .with_payload_type(payload_type)
                        .with_sequence_number(seq)
                        .with_timestamp(timestamp)
                        .with_ssrc(ssrc),
                    vec![0u8; 1000].into(),
                );
                if track.write_rtp(packet).await.is_err() {
                    // The peer is closing; the test drives teardown.
                    break;
                }
                seq = seq.wrapping_add(1);
                timestamp = timestamp.wrapping_add(3000);
            }
        });

        RawPublisher {
            peer,
            pump: Some(pump),
        }
    }

    /// Stop the media pump; the peer (and the server-side session) stays
    /// connected, so the stream simply goes silent.
    async fn pause_pump(&mut self) {
        if let Some(pump) = self.pump.take() {
            pump.abort();
            let _ = pump.await;
        }
    }

    /// Stop the media pump and close the peer (no session DELETE).
    async fn stop(mut self) {
        self.pause_pump().await;
        self.peer.close().await.expect("close publish peer");
    }
}

#[cfg(feature = "target-whip")]
#[tokio::test]
async fn target_whip_authenticates_push_and_teardown() {
    const TARGET_TOKEN: &str = "target-s3cret";
    let mut down_cfg = liveion::config::Config::default();
    down_cfg.auth.tokens = vec![TARGET_TOKEN.to_string()];
    down_cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
    let down_listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let down_addr = down_listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(down_cfg, down_listener, shutdown_signal()));

    let mut up_cfg = liveion::config::Config::default();
    up_cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
    up_cfg.stream.streams.insert(
        "cam1".to_string(),
        liveion::config::StreamEntry {
            targets: vec![liveion::config::TargetConfig {
                url: format!("whip://{TARGET_TOKEN}@{down_addr}/whip/cam1"),
                cables: vec![],
                multicast_interface: None,
                ttl: None,
                payload_type: None,
                sdp_file: None,
            }],
            ..Default::default()
        },
    );
    up_cfg.validate().unwrap();
    let up_listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(up_cfg, up_listener, shutdown_signal()));

    let publisher = RawPublisher::start_on_stream(&up_addr, "cam1", "").await;
    let client = reqwest::Client::new();

    let established = tokio::time::timeout(tokio::time::Duration::from_secs(15), async {
        loop {
            let res = client
                .get(format!("http://{down_addr}{}", api::path::streams("cam1")))
                .bearer_auth(TARGET_TOKEN)
                .send()
                .await;
            if let Ok(resp) = res
                && resp.status() == http::StatusCode::OK
                && let Ok(stream) = resp.json::<api::response::Stream>().await
                && stream
                    .publish
                    .sessions
                    .iter()
                    .any(|s| s.state == api::response::RTCPeerConnectionState::Connected)
            {
                return true;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        established,
        "downstream did not accept authenticated WHIP target push"
    );

    let up_stream: api::response::Stream = client
        .get(format!("http://{up_addr}{}", api::path::streams("cam1")))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pub_id = up_stream
        .publish
        .sessions
        .iter()
        .find(|s| s.state != api::response::RTCPeerConnectionState::Closed)
        .map(|s| s.id.clone())
        .expect("upstream active publish session");
    let del_res = client
        .delete(format!(
            "http://{up_addr}{}",
            api::path::session("cam1", &pub_id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, del_res.status());

    let torn_down = tokio::time::timeout(tokio::time::Duration::from_secs(15), async {
        loop {
            let res = client
                .get(format!("http://{down_addr}{}", api::path::streams("cam1")))
                .bearer_auth(TARGET_TOKEN)
                .send()
                .await;
            match res {
                Ok(resp) if resp.status() == http::StatusCode::NOT_FOUND => return true,
                Ok(resp) if resp.status() == http::StatusCode::OK => {
                    if let Ok(stream) = resp.json::<api::response::Stream>().await
                        && stream
                            .publish
                            .sessions
                            .iter()
                            .all(|s| s.state == api::response::RTCPeerConnectionState::Closed)
                    {
                        return true;
                    }
                }
                _ => {}
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        torn_down,
        "downstream publish session was not torn down after authenticated DELETE"
    );

    publisher.stop().await;
}

/// Issue #252 follow-up: stream totals stay monotonic across subscriber
/// churn and republishes — each departing flow's un-sampled tail is folded
/// into the totals instead of resetting them — and a direction whose media
/// stopped decays to a zero bitrate on the next stats tick.
#[cfg(feature = "metrics")]
#[tokio::test]
async fn test_liveion_stream_stats_churn() {
    common::init_test_environment();
    METRICS_REGISTER.call_once(liveion::metrics_register);

    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();

    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    // The WHEP subscribers run as livetwo tasks, each with its own
    // cancellation token; cancelling one gracefully DELETEs its server-side
    // session (see `graceful_shutdown` in livetwo), which removes only the
    // subscriber — unlike a publish-session DELETE it leaves the stream
    // alive.
    let spawn_whep = |ct: CancellationToken| {
        tokio::spawn(livetwo::whep::from(
            ct,
            format!("rtp://{ip}"),
            format!("http://{addr}{}", api::path::whep("-")),
            None,
            None,
            None,
            None,
            "control".to_string(),
            Vec::new(),
            common::loopback_ice_addrs(),
        ))
    };

    // ── Phase 1: publisher plus first subscriber flowing ──
    let mut publisher1 = RawPublisher::start(&addr).await;
    let ct_whep1 = CancellationToken::new();
    let handle_whep1 = spawn_whep(ct_whep1.clone());

    let stream = poll_stream_until(&addr, "publish + subscribe stats flowing", |s| {
        s.publish
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.subscribe
                .sessions
                .iter()
                .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.stats.publish.bytes > 0
            && s.stats.subscribe.bytes > 0
    })
    .await;
    let publish_bytes_1 = stream.stats.publish.bytes;
    let subscribe_bytes_1 = stream.stats.subscribe.bytes;

    // ── Phase 2: the subscriber leaves ──
    // The closed session keeps its cumulative counters (with the rate
    // zeroed), the stream total keeps the folded tail (no reset), and the
    // subscribe rate decays to zero on the next tick.
    ct_whep1.cancel();
    assert!(handle_whep1.await.unwrap().is_ok());

    let stream = poll_stream_until(&addr, "first subscriber closed", |s| {
        // Require the closed session to be listed: between its removal from
        // the active group and the push to the closed list the snapshot has
        // neither, and an `all(Closed)` on an empty list would pass early.
        s.subscribe
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Closed)
            && s.stats.subscribe.bitrate == 0
    })
    .await;
    assert!(
        stream.stats.subscribe.bytes >= subscribe_bytes_1,
        "subscribe total reset across churn: was {subscribe_bytes_1}, now {}",
        stream.stats.subscribe.bytes
    );
    let closed = stream
        .subscribe
        .sessions
        .iter()
        .find(|x| x.state == api::response::RTCPeerConnectionState::Closed)
        .expect("departed subscriber must linger as a closed session");
    assert!(closed.stats.bytes > 0);
    assert_eq!(0, closed.stats.bitrate);
    let subscribe_bytes_folded = stream.stats.subscribe.bytes;

    // ── Phase 3: a second subscriber arrives — the total keeps growing ──
    let ct_whep2 = CancellationToken::new();
    let handle_whep2 = spawn_whep(ct_whep2.clone());

    let stream = poll_stream_until(&addr, "second subscriber flowing", |s| {
        s.subscribe
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.stats.subscribe.bitrate > 0
    })
    .await;
    assert!(
        stream.stats.subscribe.bytes > subscribe_bytes_folded,
        "subscribe total did not grow after resubscribe: was {subscribe_bytes_folded}, now {}",
        stream.stats.subscribe.bytes
    );

    // ── Phase 4: the publisher goes silent — the rate decays to zero while
    // the session and the totals stay ──
    publisher1.pause_pump().await;

    let stream = poll_stream_until(&addr, "publish rate decayed to zero", |s| {
        s.publish
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.stats.publish.bitrate == 0
    })
    .await;
    assert!(
        stream.stats.publish.bytes >= publish_bytes_1,
        "publish total decreased while silent: was {publish_bytes_1}, now {}",
        stream.stats.publish.bytes
    );

    // ── Phase 5: deleting the publish session folds its tail and retires
    // the stream (by design) — the server-wide counter must not lose a
    // byte. (The per-stream republish-monotonicity path — a publish peer
    // vanishing and `remove_publish` folding its tracks — is not covered:
    // with the current webrtc stack a local `close()` never surfaces a
    // `Closed` state to the event handler, so the disconnected watchdog's
    // teardown never runs and the session zombifies instead.)
    let session_id = stream
        .publish
        .sessions
        .iter()
        .find(|x| x.state == api::response::RTCPeerConnectionState::Connected)
        .expect("silent publisher must still be connected")
        .id
        .clone();
    let metric_in_before = metric_value(
        &fetch_metrics(&addr).await,
        r#"live777_rtp_bytes_total{direction="in"}"#,
    )
    .unwrap_or(0);

    let res = reqwest::Client::new()
        .delete(format!(
            "http://{addr}{}",
            api::path::session("-", &session_id)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    poll_stream_gone(&addr, "stream retired").await;
    publisher1.stop().await;

    let metric_in_folded = metric_value(
        &fetch_metrics(&addr).await,
        r#"live777_rtp_bytes_total{direction="in"}"#,
    )
    .unwrap_or(0);
    assert!(
        metric_in_folded >= metric_in_before,
        "server in-counter lost bytes across the publish-session delete: was {metric_in_before}, now {metric_in_folded}"
    );

    // ── Phase 6: republish on a fresh stream — the server-wide counter
    // keeps growing; the new stream's own totals start from zero ──
    let res = reqwest::Client::new()
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    let publisher2 = RawPublisher::start(&addr).await;

    let stream = poll_stream_until(&addr, "republish flowing", |s| {
        s.publish
            .sessions
            .iter()
            .any(|x| x.state == api::response::RTCPeerConnectionState::Connected)
            && s.stats.publish.bitrate > 0
    })
    .await;
    assert!(stream.stats.publish.bytes > 0);

    let metric_in_republished = metric_value(
        &fetch_metrics(&addr).await,
        r#"live777_rtp_bytes_total{direction="in"}"#,
    )
    .unwrap_or(0);
    assert!(
        metric_in_republished > metric_in_folded,
        "server in-counter did not grow after republish: was {metric_in_folded}, now {metric_in_republished}"
    );
    // The fresh stream restarts its own totals from zero, so its publish
    // total is strictly below the server-wide counter (which still carries
    // the retired stream's folded bytes).
    assert!(
        stream.stats.publish.bytes < metric_in_republished,
        "fresh stream publish total {} should be below the server in-counter {metric_in_republished}",
        stream.stats.publish.bytes
    );

    // The "out" counter absorbed the folded tails of both departed
    // subscribers (whep1 via its DELETE, whep2 via the stream teardown).
    assert!(
        metric_value(
            &fetch_metrics(&addr).await,
            r#"live777_rtp_bytes_total{direction="out"}"#
        )
        .unwrap_or(0)
            >= subscribe_bytes_folded,
        "server out-counter lost bytes across subscriber churn"
    );

    ct_whep2.cancel();
    publisher2.stop().await;
    // The stream died under whep2 (phase 5), so its task may exit with an
    // error instead of a clean shutdown — either is fine here.
    let _ = handle_whep2.await;
}

/// Runtime output targets (live777#473): `POST`/`GET`/`DELETE
/// `/api/targets/{stream}` manage a stream's targets at runtime. Runtime
/// targets do not persist across restarts; config-owned ones are listed but
/// not removable.
#[cfg(feature = "target-rtp")]
#[tokio::test]
async fn test_liveion_runtime_targets_api() {
    let cfg = liveion::config::Config::default();
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

    let listener = TcpListener::bind(SocketAddr::new(ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));

    let client = reqwest::Client::new();
    let res = client
        .post(format!("http://{addr}{}", api::path::streams("-")))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NO_CONTENT, res.status());

    let targets_url = format!("http://{addr}{}", api::path::targets("-"));

    // Unknown stream: 404.
    let res = client
        .post(format!("http://{addr}{}", api::path::targets("ghost")))
        .json(&serde_json::json!({"url": "rtp://127.0.0.1:5004"}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());

    // Invalid target (port 0): 400.
    let res = client
        .post(&targets_url)
        .json(&serde_json::json!({"url": "rtp://127.0.0.1:0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());

    // A cables-only (DC) target passes TargetConfig::validate but is owned
    // by the stream's cable hub, not the target registry: the runtime API
    // rejects it with a clear 400.
    let res = client
        .post(&targets_url)
        .json(&serde_json::json!({
            "url": "",
            "cables": [{"label": "control", "url": "udp://127.0.0.1:15004"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::BAD_REQUEST, res.status());
    let body = res.text().await.unwrap();
    assert!(
        body.contains("config-only"),
        "the cables-only rejection must name the reason: {body}"
    );

    // Create: 200, echoing the redacted URL and the runtime origin.
    let res = client
        .post(&targets_url)
        .json(&serde_json::json!({"url": "rtp://127.0.0.1:5004", "payload_type": 96}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::OK, res.status());
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["stream"], "-");
    assert_eq!(body["url"], "rtp://127.0.0.1:5004");
    assert_eq!(body["origin"], "runtime");
    assert_eq!(body["payload_type"], 96);

    // Duplicate: 409.
    let res = client
        .post(&targets_url)
        .json(&serde_json::json!({"url": "rtp://127.0.0.1:5004"}))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::CONFLICT, res.status());

    // Listed, per stream and globally.
    let res = reqwest::get(&targets_url).await.unwrap();
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["targets"].as_array().unwrap().len(), 1);
    let res = reqwest::get(format!("http://{addr}/api/targets"))
        .await
        .unwrap();
    let body: serde_json::Value = res.json().await.unwrap();
    assert_eq!(body["targets"].as_array().unwrap().len(), 1);

    // Delete: 200; deleting again: 404.
    let res = client
        .delete(format!("{targets_url}?url=rtp://127.0.0.1:5004"))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::OK, res.status());
    let res = client
        .delete(format!("{targets_url}?url=rtp://127.0.0.1:5004"))
        .send()
        .await
        .unwrap();
    assert_eq!(http::StatusCode::NOT_FOUND, res.status());

    let res = reqwest::get(&targets_url).await.unwrap();
    let body: serde_json::Value = res.json().await.unwrap();
    assert!(body["targets"].as_array().unwrap().is_empty());
}

#[cfg(feature = "usage")]
#[tokio::test]
async fn session_usage_survives_close_and_is_operator_only() {
    common::init_test_environment();
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = liveion::config::Config::default();
    cfg.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
    cfg.usage.database = Some(tmp.path().join("usage.db").display().to_string());
    cfg.usage.node_id = "usage-node".into();
    cfg.auth.tokens = vec!["usage-test-token".into()];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(cfg, listener, shutdown_signal()));
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/api/usage");
    assert_eq!(
        client.get(&url).send().await.unwrap().status(),
        http::StatusCode::UNAUTHORIZED
    );
    let mut publisher = RawPublisher::start_authorized(&addr, "usage-test-token").await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let first = loop {
        let page: serde_json::Value = client
            .get(&url)
            .bearer_auth("usage-test-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let records = page["records"].as_array().unwrap();
        if let Some(record) = records.first().filter(|r| {
            r["measurements"]["sfu.transport.ingress.bytes"]
                .as_u64()
                .unwrap_or(0)
                > 5000
        }) {
            break record.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no server transport accounting: {page}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    // No client-supplied attribution header exists anymore: applications
    // correlate records externally by session id instead.
    assert!(
        first["context"]["resourceId"]
            .as_str()
            .unwrap_or_default()
            .is_empty()
    );
    assert!(!first["paths"].as_array().unwrap().is_empty());
    publisher.pause_pump().await;
    let res = client
        .delete(format!("http://{addr}/api/streams/-"))
        .bearer_auth("usage-test-token")
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success());
    let page: serde_json::Value = client
        .get(&url)
        .bearer_auth("usage-test-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let final_record = &page["records"][0];
    assert!(final_record["endedAtMs"].is_number());
    assert_ne!(final_record["status"], "active");
    assert!(
        final_record["measurements"]["sfu.transport.ingress.bytes"]
            .as_u64()
            .unwrap()
            >= first["measurements"]["sfu.transport.ingress.bytes"]
                .as_u64()
                .unwrap()
    );
    assert!(
        !serde_json::to_string(final_record)
            .unwrap()
            .contains("127.0.0.1")
    );
    publisher.stop().await;
}

#[cfg(all(feature = "usage", feature = "sqlite"))]
#[tokio::test]
async fn liveman_collects_attributed_node_usage() {
    common::init_test_environment();
    let tmp = tempfile::tempdir().unwrap();
    let token = "usage-cluster-test-token";
    let mut node = liveion::config::Config::default();
    node.webrtc.ice_addrs = vec!["udp://127.0.0.1:0".to_string()];
    node.usage.database = Some(tmp.path().join("node.wal").display().to_string());
    node.usage.node_id = "usage-edge".into();
    node.auth.tokens = vec![token.into()];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node_addr = listener.local_addr().unwrap();
    tokio::spawn(liveion::serve(node, listener, shutdown_signal()));
    let mut cfg = liveman::config::Config::default();
    cfg.database.url = "sqlite::memory:".into();
    cfg.auth.tokens = vec![token.into()];
    cfg.nodes = vec![liveman::config::Node {
        alias: "edge".into(),
        url: format!("http://{node_addr}"),
        token: token.into(),
        ..Default::default()
    }];
    cfg.validate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));
    let publisher = RawPublisher::start_authorized(&addr, token).await;
    let client = reqwest::Client::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let report: serde_json::Value = client
            .get(format!("http://{addr}/api/usage"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if let Some(r) = report["records"].as_array().and_then(|rs| {
            rs.iter().find(|r| {
                r["measurements"]["sfu.transport.ingress.bytes"]
                    .as_u64()
                    .unwrap_or(0)
                    > 5000
            })
        }) {
            assert_eq!(r["nodeId"], "usage-edge");
            assert!(
                r["context"]["participantId"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty()
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "manager did not collect node usage: {report}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // Records and rollup commit in one transaction, so once the record is
    // visible the accumulated total must cover it without any extra wait.
    let totals: serde_json::Value = client
        .get(format!("http://{addr}/api/usage/totals"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let edge_ingress: u64 = totals["totals"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["nodeId"] == "usage-edge" && t["measureKey"] == "sfu.transport.ingress.bytes")
        .filter_map(|t| t["total"].as_u64())
        .sum();
    assert!(
        edge_ingress > 5000,
        "usage totals did not accumulate: {totals}"
    );
    publisher.stop().await;
}
#[cfg(all(feature = "usage", feature = "sqlite"))]
#[tokio::test]
async fn liveman_coturn_credentials_are_scoped_and_allocation_usage_is_imported() {
    let token = "turn-meter-test-token";
    let mut cfg = liveman::config::Config::default();
    cfg.database.url = "sqlite::memory:".into();
    cfg.auth.tokens = vec![token.into()];
    cfg.usage.turns = vec![liveman::usage::TurnProvider::Coturn {
        id: "relay".into(),
        urls: vec!["turn:relay.example.test:3478?transport=udp".into()],
        secret: "shared-turn-secret".into(),
    }];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    cfg.http.listen = addr;
    cfg.validate().unwrap();
    tokio::spawn(liveman::serve(cfg, listener, shutdown_signal()));
    let client = reqwest::Client::new();
    let credentials_url = format!("http://{addr}/api/usage/turn/credentials");
    let request = serde_json::json!({
        "context":{"resourceId":"meeting-turn","participantId":"speaker-1","purpose":"camera"},
        "providerId":"relay"
    });
    assert_eq!(
        client
            .post(&credentials_url)
            .json(&request)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::UNAUTHORIZED
    );
    let issued = client
        .post(&credentials_url)
        .bearer_auth(token)
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(issued.status(), http::StatusCode::OK);
    let credentials: serde_json::Value = issued.json().await.unwrap();
    let scope = credentials["scopeId"].as_str().unwrap();
    assert_eq!(
        credentials["iceServers"][0]["urls"][0],
        "turn:relay.example.test:3478?transport=udp"
    );
    assert!(
        credentials["iceServers"][0]["username"]
            .as_str()
            .unwrap()
            .contains(scope)
    );

    let usage_url = format!("http://{addr}/api/usage");
    let initial: serde_json::Value = client
        .get(&usage_url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial["records"][0]["status"], "awaiting_usage");
    let started_at_ms = initial["records"][0]["startedAtMs"].as_i64().unwrap();
    let snapshot = serde_json::json!({
        "providerId":"relay", "scopeId":scope, "instanceId":"coturn-pod-1",
        "allocationId":"allocation-1", "revision":1, "startedAtMs":started_at_ms,
        "observedAtMs":started_at_ms + 10, "finished":true, "complete":true,
        "clientIngressBytes":100, "clientEgressBytes":200,
        "peerIngressBytes":300, "peerEgressBytes":400
    });
    let ingest_url = format!("http://{addr}/api/usage/turn/coturn");
    assert_eq!(
        client
            .post(&ingest_url)
            .bearer_auth(token)
            .json(&snapshot)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::NO_CONTENT
    );
    let records: serde_json::Value = client
        .get(&usage_url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let allocations = records["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["category"] == "turn" && r["provider"] == "relay" && r["sessionId"] == "allocation-1"
        })
        .unwrap();
    assert_eq!(allocations["status"], "completed");
    assert_eq!(allocations["context"]["resourceId"], "meeting-turn");
    assert_eq!(allocations["measurements"]["turn.peer.egress.bytes"], 400);
    assert_eq!(allocations["completeness"], "complete");
    let marker = records["records"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| {
            r["id"]
                .as_str()
                .unwrap_or_default()
                .starts_with("turn-scope:")
        })
        .unwrap();
    assert_eq!(marker["status"], "observed");

    // Batch ingest: an array of cumulative snapshots is accepted too; the
    // replayed allocation-1 is ignored idempotently while allocation-2 lands.
    let mut second = snapshot.clone();
    second["allocationId"] = "allocation-2".into();
    second["peerEgressBytes"] = 500.into();
    assert_eq!(
        client
            .post(&ingest_url)
            .bearer_auth(token)
            .json(&serde_json::json!([snapshot.clone(), second]))
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::NO_CONTENT
    );
    let records: serde_json::Value = client
        .get(&usage_url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        records["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["sessionId"] == "allocation-2")
    );

    let mut invalid = snapshot.clone();
    invalid["allocationId"] = "bad/id".into();
    assert_eq!(
        client
            .post(&ingest_url)
            .bearer_auth(token)
            .json(&invalid)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::BAD_REQUEST
    );
    invalid = snapshot;
    invalid["scopeId"] = "unknown-scope".into();
    assert_eq!(
        client
            .post(&ingest_url)
            .bearer_auth(token)
            .json(&invalid)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn test_stream_scoped_jwt_session_and_layer_auth() {
    const W: u8 = 2;
    const R: u8 = 4;
    const X: u8 = 1;

    let secret = "stream-jwt-secret";
    let addr = common::start_liveion_with(Some("admin-token"), |cfg| {
        cfg.auth.secret = secret.to_string();
    })
    .await;
    let client = reqwest::Client::new();

    let jwt = |id: &str, mode: u8| {
        auth::Keys::new(secret.as_bytes())
            .token(auth::claims::Claims {
                id: id.to_string(),
                exp: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    + 3600,
                mode,
                sub: None,
            })
            .unwrap()
    };

    let w_token = jwt("cam1", W);
    let r_token = jwt("cam1", R);
    let x_token = jwt("cam1", X);
    let empty_token = jwt("cam1", 0);

    let assert_auth_passed = |status: http::StatusCode, label: &str| {
        assert_ne!(
            status,
            http::StatusCode::UNAUTHORIZED,
            "{label}: unexpectedly rejected as 401"
        );
        assert_ne!(
            status,
            http::StatusCode::FORBIDDEN,
            "{label}: unexpectedly rejected as 403"
        );
    };

    let cam1_session = format!("http://{addr}{}", api::path::session("cam1", "nonexistent"));
    let cam2_session = format!("http://{addr}{}", api::path::session("cam2", "nonexistent"));

    // PATCH and DELETE allow r/w session owners and x managers on cam1.
    for token in [&w_token, &r_token, &x_token] {
        let patch = client
            .patch(&cam1_session)
            .bearer_auth(token)
            .header(
                http::header::CONTENT_TYPE,
                "application/trickle-ice-sdpfrag",
            )
            .body("")
            .send()
            .await
            .unwrap();
        assert_auth_passed(patch.status(), "PATCH /session/cam1/nonexistent");

        let delete = client
            .delete(&cam1_session)
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_auth_passed(delete.status(), "DELETE /session/cam1/nonexistent");
    }

    // A token without scopes and cross-stream requests are forbidden for PATCH/DELETE.
    assert_eq!(
        client
            .patch(&cam1_session)
            .bearer_auth(&empty_token)
            .header(
                http::header::CONTENT_TYPE,
                "application/trickle-ice-sdpfrag"
            )
            .body("")
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .delete(&cam1_session)
            .bearer_auth(&empty_token)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .patch(&cam2_session)
            .bearer_auth(&w_token)
            .header(
                http::header::CONTENT_TYPE,
                "application/trickle-ice-sdpfrag"
            )
            .body("")
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .delete(&cam2_session)
            .bearer_auth(&r_token)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::FORBIDDEN
    );

    // POST /session/{stream}/{session} (WHEP subscriber mute): r owner or x manager.
    let mute_body = serde_json::json!({ "kind": "video", "enabled": false });
    for token in [&r_token, &x_token] {
        let post = client
            .post(&cam1_session)
            .bearer_auth(token)
            .json(&mute_body)
            .send()
            .await
            .unwrap();
        assert_auth_passed(post.status(), "POST /session/cam1/nonexistent");
    }
    for token in [&w_token, &empty_token] {
        assert_eq!(
            client
                .post(&cam1_session)
                .bearer_auth(token)
                .json(&mute_body)
                .send()
                .await
                .unwrap()
                .status(),
            http::StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        client
            .post(&cam2_session)
            .bearer_auth(&r_token)
            .json(&mute_body)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::FORBIDDEN
    );

    // GET/POST/DELETE /session/{stream}/{session}/layer: r owner or x manager.
    let cam1_layer = format!(
        "http://{addr}{}",
        api::path::session_layer("cam1", "nonexistent")
    );
    let cam2_layer = format!(
        "http://{addr}{}",
        api::path::session_layer("cam2", "nonexistent")
    );
    let layer_body = serde_json::json!({ "encodingId": "h" });

    assert_auth_passed(
        client
            .get(&cam1_layer)
            .bearer_auth(&r_token)
            .send()
            .await
            .unwrap()
            .status(),
        "GET /session/cam1/nonexistent/layer",
    );
    assert_auth_passed(
        client
            .post(&cam1_layer)
            .bearer_auth(&r_token)
            .json(&layer_body)
            .send()
            .await
            .unwrap()
            .status(),
        "POST /session/cam1/nonexistent/layer",
    );
    assert_auth_passed(
        client
            .delete(&cam1_layer)
            .bearer_auth(&r_token)
            .send()
            .await
            .unwrap()
            .status(),
        "DELETE /session/cam1/nonexistent/layer",
    );

    assert_auth_passed(
        client
            .get(&cam1_layer)
            .bearer_auth(&x_token)
            .send()
            .await
            .unwrap()
            .status(),
        "GET /session/cam1/nonexistent/layer with x",
    );

    for token in [&w_token, &empty_token] {
        assert_eq!(
            client
                .get(&cam1_layer)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status(),
            http::StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .post(&cam1_layer)
                .bearer_auth(token)
                .json(&layer_body)
                .send()
                .await
                .unwrap()
                .status(),
            http::StatusCode::FORBIDDEN
        );
        assert_eq!(
            client
                .delete(&cam1_layer)
                .bearer_auth(token)
                .send()
                .await
                .unwrap()
                .status(),
            http::StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        client
            .get(&cam2_layer)
            .bearer_auth(&r_token)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .post(&cam2_layer)
            .bearer_auth(&r_token)
            .json(&layer_body)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .delete(&cam2_layer)
            .bearer_auth(&r_token)
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::FORBIDDEN
    );
}

fn auth_test_jwt(secret: &str, id: &str, mode: u8, expires_in: u64) -> String {
    auth_test_jwt_with_sub(secret, id, mode, expires_in, None)
}

fn auth_test_jwt_with_sub(
    secret: &str,
    id: &str,
    mode: u8,
    expires_in: u64,
    sub: Option<&str>,
) -> String {
    auth::Keys::new(secret.as_bytes())
        .token(auth::claims::Claims {
            id: id.to_string(),
            exp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + expires_in,
            mode,
            sub: sub.map(str::to_string),
        })
        .unwrap()
}

#[derive(Clone)]
struct AuthTestGatherHandler {
    gather_complete: Arc<Notify>,
}

#[async_trait::async_trait]
impl webrtc::peer_connection::PeerConnectionEventHandler for AuthTestGatherHandler {
    async fn on_ice_gathering_state_change(
        &self,
        state: webrtc::peer_connection::RTCIceGatheringState,
    ) {
        if state == webrtc::peer_connection::RTCIceGatheringState::Complete {
            self.gather_complete.notify_one();
        }
    }
}

async fn publish_auth_test_peer(url: String, token: &str) -> (Arc<dyn PeerConnection>, String) {
    let gather_complete = Arc::new(Notify::new());
    let publish = livetwo::whip::core::create_publish_peer(
        gather_complete.clone(),
        livetwo::whip::core::PublishPeerOptions {
            ice_servers: Vec::new(),
            ice_addrs: common::loopback_ice_addrs(),
            extra_video_codecs: Vec::new(),
            cable: None,
        },
    )
    .await
    .unwrap();
    let peer = publish.peer.clone();
    let track = Arc::new(TrackLocalStaticRTP::new(MediaStreamTrack::new(
        "auth-test".to_string(),
        "auth-test".to_string(),
        "auth-test".to_string(),
        RtpCodecKind::Video,
        vec![
            RTCRtpEncodingParameters::default()
                .with_rtp_coding_parameters(RTCRtpCodingParameters::default().with_ssrc(42))
                .with_codec(
                    RTCRtpCodec::default()
                        .with_mime_type("video/VP8".to_string())
                        .with_clock_rate(90_000)
                        .with_channels(0)
                        .with_sdp_fmtp_line(String::new())
                        .with_rtcp_feedback(Vec::new()),
                ),
        ],
    )));
    peer.add_track(track).await.unwrap();
    let offer = peer.create_offer(None).await.unwrap();
    peer.set_local_description(offer).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gather_complete.notified(),
    )
    .await
    .unwrap();
    let local = peer.local_description().await.unwrap();

    let response = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .header(http::header::CONTENT_TYPE, "application/sdp")
        .body(local.sdp)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::CREATED);
    let location = response
        .headers()
        .get(http::header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let answer = response.text().await.unwrap();
    peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();
    (peer, location)
}

async fn subscribe_auth_test_peer(url: String, token: &str) -> (Arc<dyn PeerConnection>, String) {
    let gather_complete = Arc::new(Notify::new());
    let handler: Arc<dyn webrtc::peer_connection::PeerConnectionEventHandler> =
        Arc::new(AuthTestGatherHandler {
            gather_complete: gather_complete.clone(),
        });
    let mut media_engine = webrtc::peer_connection::MediaEngine::default();
    media_engine.register_default_codecs().unwrap();
    let peer: Arc<dyn PeerConnection> = Arc::new(
        webrtc::peer_connection::PeerConnectionBuilder::new()
            .with_media_engine(media_engine)
            .with_handler(handler)
            .with_udp_addrs(common::loopback_ice_udp_addrs())
            .with_configuration(webrtc::peer_connection::RTCConfigurationBuilder::new().build())
            .build()
            .await
            .unwrap(),
    );
    peer.add_transceiver_from_kind(
        RtpCodecKind::Video,
        Some(
            webrtc::rtp_transceiver::RTCRtpTransceiverInit::default()
                .with_direction(webrtc::rtp_transceiver::RTCRtpTransceiverDirection::Recvonly)
                .with_streams(vec![])
                .with_send_encodings(vec![]),
        ),
    )
    .await
    .unwrap();
    let offer = peer.create_offer(None).await.unwrap();
    peer.set_local_description(offer).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        gather_complete.notified(),
    )
    .await
    .unwrap();
    let local = peer.local_description().await.unwrap();

    let response = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .header(http::header::CONTENT_TYPE, "application/sdp")
        .body(local.sdp)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), http::StatusCode::CREATED);
    let location = response
        .headers()
        .get(http::header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let answer = response.text().await.unwrap();
    peer.set_remote_description(RTCSessionDescription::answer(answer).unwrap())
        .await
        .unwrap();
    (peer, location)
}

async fn auth_test_request(
    client: &reqwest::Client,
    method: http::Method,
    url: &str,
    token: &str,
) -> http::StatusCode {
    let request = client.request(method.clone(), url).bearer_auth(token);
    let request = match method {
        http::Method::PATCH => request
            .header(
                http::header::CONTENT_TYPE,
                "application/trickle-ice-sdpfrag",
            )
            .body(""),
        http::Method::POST if url.ends_with("/layer") => {
            request.json(&serde_json::json!({ "encodingId": "h" }))
        }
        http::Method::POST => {
            request.json(&serde_json::json!({ "kind": "video", "enabled": false }))
        }
        _ => request,
    };
    request.send().await.unwrap().status()
}

#[tokio::test]
async fn test_stream_scoped_jwt_enforces_session_ownership() {
    let secret = "session-owner-secret";
    let addr = common::start_liveion_with(Some("admin-token"), |cfg| {
        cfg.auth.secret = secret.to_string();
    })
    .await;
    let client = reqwest::Client::new();
    let w_token = auth_test_jwt(secret, "cam1", 2, 3600);
    let r_token = auth_test_jwt(secret, "cam1", 4, 3600);
    let other_r_token = auth_test_jwt(secret, "cam1", 4, 3601);
    let x_token = auth_test_jwt(secret, "cam1", 1, 3600);
    let encoded_id_token = auth_test_jwt(secret, "%63am1", 2, 3600);

    let (publisher, publisher_location) =
        publish_auth_test_peer(format!("http://{addr}/whip/%63am1"), &w_token).await;
    let (subscriber, subscriber_location) = subscribe_auth_test_peer(
        format!("http://{addr}{}", api::path::whep("cam1")),
        &r_token,
    )
    .await;
    let publisher_url = format!("http://{addr}{publisher_location}");
    let subscriber_url = format!("http://{addr}{subscriber_location}");
    let publisher_session = publisher_location.rsplit('/').next().unwrap();
    let encoded_publisher_url = format!("http://{addr}/session/%63am1/{publisher_session}");

    for (method, url) in [
        (http::Method::DELETE, publisher_url.as_str()),
        (http::Method::PATCH, publisher_url.as_str()),
        (http::Method::DELETE, subscriber_url.as_str()),
        (http::Method::POST, subscriber_url.as_str()),
    ] {
        assert_eq!(
            auth_test_request(&client, method, url, &other_r_token).await,
            http::StatusCode::FORBIDDEN
        );
    }
    for method in [http::Method::GET, http::Method::POST, http::Method::DELETE] {
        assert_eq!(
            auth_test_request(
                &client,
                method,
                &format!("{subscriber_url}/layer"),
                &other_r_token,
            )
            .await,
            http::StatusCode::FORBIDDEN
        );
    }
    // Nonexistent session IDs must not bypass ownership to leak stream layers.
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::GET,
            &format!(
                "http://{addr}{}",
                api::path::session_layer("cam1", "nonexistent")
            ),
            &other_r_token,
        )
        .await,
        http::StatusCode::NOT_FOUND
    );
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::POST,
            &format!("http://{addr}{}", api::path::session("cam1", "nonexistent")),
            &other_r_token,
        )
        .await,
        http::StatusCode::NOT_FOUND
    );
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::DELETE,
            &encoded_publisher_url,
            &encoded_id_token,
        )
        .await,
        http::StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("http://{addr}{}", api::path::streams("cam1")))
            .bearer_auth("admin-token")
            .send()
            .await
            .unwrap()
            .status(),
        http::StatusCode::OK
    );

    assert_eq!(
        auth_test_request(
            &client,
            http::Method::PATCH,
            &encoded_publisher_url,
            &w_token,
        )
        .await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(&client, http::Method::PATCH, &subscriber_url, &r_token,).await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(&client, http::Method::DELETE, &subscriber_url, &r_token,).await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(&client, http::Method::DELETE, &publisher_url, &w_token,).await,
        http::StatusCode::NO_CONTENT
    );

    // Distinct `sub` claims isolate viewers sharing the same `exp`, and a
    // refreshed token with the same `sub` keeps ownership of the session.
    let sub_a_v1 = auth_test_jwt_with_sub(secret, "cam1", 4, 3600, Some("viewer-a"));
    let sub_a_v2 = auth_test_jwt_with_sub(secret, "cam1", 4, 7200, Some("viewer-a"));
    let sub_b_v1 = auth_test_jwt_with_sub(secret, "cam1", 4, 3600, Some("viewer-b"));
    let (sub_pub, sub_pub_loc) = publish_auth_test_peer(
        format!("http://{addr}{}", api::path::whip("cam1")),
        &w_token,
    )
    .await;
    let (sub_viewer, sub_viewer_loc) = subscribe_auth_test_peer(
        format!("http://{addr}{}", api::path::whep("cam1")),
        &sub_a_v1,
    )
    .await;
    let sub_viewer_url = format!("http://{addr}{sub_viewer_loc}");
    assert_eq!(
        auth_test_request(&client, http::Method::DELETE, &sub_viewer_url, &sub_b_v1).await,
        http::StatusCode::FORBIDDEN
    );
    assert_eq!(
        auth_test_request(&client, http::Method::PATCH, &sub_viewer_url, &sub_a_v2).await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(&client, http::Method::DELETE, &sub_viewer_url, &sub_a_v2).await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::DELETE,
            &format!("http://{addr}{sub_pub_loc}"),
            &w_token,
        )
        .await,
        http::StatusCode::NO_CONTENT
    );
    sub_pub.close().await.unwrap();
    sub_viewer.close().await.unwrap();

    // UTF-8 and literal-percent stream IDs round-trip cleanly with encoded headers.
    for stream_id in ["摄像头", "%63am1"] {
        let pub_tok = auth_test_jwt(secret, stream_id, 2, 3600);
        let sub_tok = auth_test_jwt(secret, stream_id, 4, 3600);
        let other_tok = auth_test_jwt(secret, stream_id, 4, 3601);
        let (spub, spub_loc) = publish_auth_test_peer(
            format!("http://{addr}{}", api::path::whip(stream_id)),
            &pub_tok,
        )
        .await;
        let expected_prefix = format!("/session/{}/", api::path::encode_segment(stream_id));
        assert!(
            spub_loc.starts_with(&expected_prefix),
            "unexpected Location {spub_loc} for stream {stream_id}"
        );
        let (ssub, ssub_loc) = subscribe_auth_test_peer(
            format!("http://{addr}{}", api::path::whep(stream_id)),
            &sub_tok,
        )
        .await;
        assert!(ssub_loc.starts_with(&expected_prefix));
        let ssub_url = format!("http://{addr}{ssub_loc}");
        let spub_url = format!("http://{addr}{spub_loc}");
        assert_eq!(
            auth_test_request(&client, http::Method::PATCH, &ssub_url, &sub_tok).await,
            http::StatusCode::NO_CONTENT
        );
        assert_eq!(
            auth_test_request(&client, http::Method::DELETE, &ssub_url, &other_tok).await,
            http::StatusCode::FORBIDDEN
        );
        if stream_id == "%63am1" {
            assert_eq!(
                auth_test_request(&client, http::Method::DELETE, &spub_url, &x_token).await,
                http::StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            auth_test_request(&client, http::Method::DELETE, &ssub_url, &sub_tok).await,
            http::StatusCode::NO_CONTENT
        );
        assert_eq!(
            auth_test_request(&client, http::Method::DELETE, &spub_url, &pub_tok).await,
            http::StatusCode::NO_CONTENT
        );
        spub.close().await.unwrap();
        ssub.close().await.unwrap();
    }

    let (managed_publisher, managed_location) = publish_auth_test_peer(
        format!("http://{addr}{}", api::path::whip("cam1")),
        &w_token,
    )
    .await;
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::DELETE,
            &format!("http://{addr}{managed_location}"),
            &x_token,
        )
        .await,
        http::StatusCode::NO_CONTENT
    );

    publisher.close().await.unwrap();
    subscriber.close().await.unwrap();
    managed_publisher.close().await.unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn test_liveman_stream_scoped_jwt_enforces_session_ownership() {
    let secret = "liveman-session-owner-secret";
    let node_addr = common::start_liveion(Some("node-token")).await;
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let liveman_addr = listener.local_addr().unwrap();
    let mut config = liveman::config::Config::default();
    config.http.listen = liveman_addr;
    config.database.url = "sqlite::memory:".to_string();
    config.auth.secret = secret.to_string();
    config.auth.tokens = vec!["admin-token".to_string()];
    config.nodes = vec![liveman::config::Node {
        alias: "edge0".to_string(),
        url: format!("http://{node_addr}"),
        token: "node-token".to_string(),
        mode: liveman::config::UpdateMode::Sse,
        ..Default::default()
    }];
    config.validate().unwrap();
    tokio::spawn(liveman::serve(config, listener, shutdown_signal()));

    let client = reqwest::Client::new();
    let w_token = auth_test_jwt(secret, "cam1", 2, 3600);
    let r_token = auth_test_jwt(secret, "cam1", 4, 3600);
    let other_r_token = auth_test_jwt(secret, "cam1", 4, 3601);
    let encoded_id_token = auth_test_jwt(secret, "%63am1", 2, 3600);

    let (publisher, publisher_location) = publish_auth_test_peer(
        format!("http://{liveman_addr}/api/whip/edge0/%63am1"),
        &w_token,
    )
    .await;
    let (subscriber, subscriber_location) = subscribe_auth_test_peer(
        format!("http://{liveman_addr}/api/whep/edge0/cam1"),
        &r_token,
    )
    .await;
    let publisher_url = format!("http://{liveman_addr}{publisher_location}");
    let subscriber_url = format!("http://{liveman_addr}{subscriber_location}");
    let publisher_session = publisher_location.rsplit('/').next().unwrap();
    let encoded_publisher_url = format!("http://{liveman_addr}/session/%63am1/{publisher_session}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let response = client
            .get(format!(
                "http://{liveman_addr}{}",
                api::path::streams("cam1")
            ))
            .bearer_auth("admin-token")
            .send()
            .await
            .unwrap();
        if response.status() == http::StatusCode::OK {
            let streams = response
                .json::<std::collections::HashMap<String, api::response::Stream>>()
                .await
                .unwrap();
            if streams.values().any(|stream| {
                !stream.publish.sessions.is_empty() && !stream.subscribe.sessions.is_empty()
            }) {
                break;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "node snapshot timed out"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    for (method, url) in [
        (http::Method::DELETE, publisher_url.as_str()),
        (http::Method::PATCH, publisher_url.as_str()),
        (http::Method::DELETE, subscriber_url.as_str()),
        (http::Method::POST, subscriber_url.as_str()),
    ] {
        assert_eq!(
            auth_test_request(&client, method, url, &other_r_token).await,
            http::StatusCode::FORBIDDEN
        );
    }
    for method in [http::Method::GET, http::Method::POST, http::Method::DELETE] {
        assert_eq!(
            auth_test_request(
                &client,
                method,
                &format!("{subscriber_url}/layer"),
                &other_r_token,
            )
            .await,
            http::StatusCode::FORBIDDEN
        );
    }
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::GET,
            &format!(
                "http://{liveman_addr}{}",
                api::path::session_layer("cam1", "nonexistent")
            ),
            &other_r_token,
        )
        .await,
        http::StatusCode::NOT_FOUND
    );
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::DELETE,
            &encoded_publisher_url,
            &encoded_id_token,
        )
        .await,
        http::StatusCode::FORBIDDEN
    );

    // Owner DELETE on `/layer` must not evict the active session route.
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::DELETE,
            &format!("{subscriber_url}/layer"),
            &r_token,
        )
        .await,
        http::StatusCode::OK
    );
    assert_eq!(
        auth_test_request(&client, http::Method::PATCH, &subscriber_url, &r_token,).await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(&client, http::Method::DELETE, &subscriber_url, &r_token,).await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(&client, http::Method::DELETE, &publisher_url, &w_token,).await,
        http::StatusCode::NO_CONTENT
    );

    // Subject-based ownership refresh and isolation through liveman.
    let sub_a_v1 = auth_test_jwt_with_sub(secret, "cam1", 4, 3600, Some("viewer-a"));
    let sub_a_v2 = auth_test_jwt_with_sub(secret, "cam1", 4, 7200, Some("viewer-a"));
    let sub_b_v1 = auth_test_jwt_with_sub(secret, "cam1", 4, 3600, Some("viewer-b"));
    let (sub_pub, sub_pub_loc) = publish_auth_test_peer(
        format!(
            "http://{liveman_addr}{}",
            api::path::whip_with_node("cam1", "edge0")
        ),
        &w_token,
    )
    .await;
    let (sub_viewer, sub_viewer_loc) = subscribe_auth_test_peer(
        format!(
            "http://{liveman_addr}{}",
            api::path::whep_with_node("cam1", "edge0")
        ),
        &sub_a_v1,
    )
    .await;
    let sub_viewer_url = format!("http://{liveman_addr}{sub_viewer_loc}");
    assert_eq!(
        auth_test_request(&client, http::Method::DELETE, &sub_viewer_url, &sub_b_v1).await,
        http::StatusCode::FORBIDDEN
    );
    assert_eq!(
        auth_test_request(&client, http::Method::PATCH, &sub_viewer_url, &sub_a_v2).await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(&client, http::Method::DELETE, &sub_viewer_url, &sub_a_v2).await,
        http::StatusCode::NO_CONTENT
    );
    assert_eq!(
        auth_test_request(
            &client,
            http::Method::DELETE,
            &format!("http://{liveman_addr}{sub_pub_loc}"),
            &w_token,
        )
        .await,
        http::StatusCode::NO_CONTENT
    );
    sub_pub.close().await.unwrap();
    sub_viewer.close().await.unwrap();

    // UTF-8 and literal-percent stream IDs through node-pinned liveman routes.
    for stream_id in ["摄像头", "%63am1"] {
        let pub_tok = auth_test_jwt(secret, stream_id, 2, 3600);
        let sub_tok = auth_test_jwt(secret, stream_id, 4, 3600);
        let other_tok = auth_test_jwt(secret, stream_id, 4, 3601);
        let (spub, spub_loc) = publish_auth_test_peer(
            format!(
                "http://{liveman_addr}{}",
                api::path::whip_with_node(stream_id, "edge0")
            ),
            &pub_tok,
        )
        .await;
        let expected_prefix = format!("/session/{}/", api::path::encode_segment(stream_id));
        assert!(
            spub_loc.starts_with(&expected_prefix),
            "unexpected Location {spub_loc} for stream {stream_id}"
        );
        let (ssub, ssub_loc) = subscribe_auth_test_peer(
            format!(
                "http://{liveman_addr}{}",
                api::path::whep_with_node(stream_id, "edge0")
            ),
            &sub_tok,
        )
        .await;
        assert!(ssub_loc.starts_with(&expected_prefix));
        let ssub_url = format!("http://{liveman_addr}{ssub_loc}");
        let spub_url = format!("http://{liveman_addr}{spub_loc}");
        assert_eq!(
            auth_test_request(&client, http::Method::PATCH, &ssub_url, &sub_tok).await,
            http::StatusCode::NO_CONTENT
        );
        assert_eq!(
            auth_test_request(&client, http::Method::DELETE, &ssub_url, &other_tok).await,
            http::StatusCode::FORBIDDEN
        );
        assert_eq!(
            auth_test_request(&client, http::Method::DELETE, &ssub_url, &sub_tok).await,
            http::StatusCode::NO_CONTENT
        );
        assert_eq!(
            auth_test_request(&client, http::Method::DELETE, &spub_url, &pub_tok).await,
            http::StatusCode::NO_CONTENT
        );
        spub.close().await.unwrap();
        ssub.close().await.unwrap();
    }

    publisher.close().await.unwrap();
    subscriber.close().await.unwrap();
}
