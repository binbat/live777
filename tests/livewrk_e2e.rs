//! End-to-end test for the livewrk load-testing tool: real `livewrk` binary
//! subprocesses publish and subscribe synthetic streams against an
//! in-process liveion server, exercising the CLI, exit codes and the
//! rotating decode verification.
//!
//! Requires the `rsmpeg` feature: the `whip` subcommand and WHEP decode
//! verification depend on it.

#![cfg(feature = "rsmpeg")]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::task::JoinHandle;

mod common;

/// Locate the livewrk binary built alongside this test run.
fn livewrk_path() -> PathBuf {
    crate::bin_path!("livewrk")
}

fn livewrk(args: &[&str]) -> Command {
    let mut cmd = Command::new(livewrk_path());
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

/// Shared capture buffer: the drain tasks append everything they read, so a
/// panicking test can still inspect the child's output up to that point.
type OutputSink = Arc<Mutex<Vec<u8>>>;

/// A livewrk child whose piped stdout and stderr are drained to EOF by
/// background tasks, started right after spawn. Without this the child would
/// block on write(2) once a pipe buffer fills (~64KiB), because nothing reads
/// the pipes until the test collects the output. Everything read lands in the
/// shared sinks, keeping it available to the test even before the drain tasks
/// are joined.
struct SpawnedLivewrk {
    child: tokio::process::Child,
    stdout: JoinHandle<std::io::Result<()>>,
    stderr: JoinHandle<std::io::Result<()>>,
    stdout_sink: OutputSink,
    stderr_sink: OutputSink,
}

/// Drain a child pipe chunk by chunk into `sink`.
fn spawn_drain<R>(mut pipe: R, sink: OutputSink) -> JoinHandle<std::io::Result<()>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            let n = pipe.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            sink.lock().unwrap().extend_from_slice(&chunk[..n]);
        }
    })
}

/// Spawn livewrk and immediately start draining both pipes.
fn spawn_livewrk(args: &[&str]) -> SpawnedLivewrk {
    let mut child = livewrk(args).spawn().unwrap();
    let stdout_pipe = child.stdout.take().unwrap();
    let stderr_pipe = child.stderr.take().unwrap();
    let stdout_sink = OutputSink::default();
    let stderr_sink = OutputSink::default();
    let stdout = spawn_drain(stdout_pipe, Arc::clone(&stdout_sink));
    let stderr = spawn_drain(stderr_pipe, Arc::clone(&stderr_sink));
    SpawnedLivewrk {
        child,
        stdout,
        stderr,
        stdout_sink,
        stderr_sink,
    }
}

impl SpawnedLivewrk {
    /// Everything drained from the child's stdout and stderr so far.
    fn captured_output(&self) -> (String, String) {
        (
            String::from_utf8_lossy(&self.stdout_sink.lock().unwrap()).into_owned(),
            String::from_utf8_lossy(&self.stderr_sink.lock().unwrap()).into_owned(),
        )
    }

    /// Whether the child has already exited.
    fn has_exited(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    /// Wait for the child to exit, then join the drain tasks and return the
    /// captured output in the same shape as `Command::output()`.
    async fn wait(self) -> std::process::Output {
        let SpawnedLivewrk {
            mut child,
            stdout,
            stderr,
            stdout_sink,
            stderr_sink,
        } = self;
        let status = child.wait().await.unwrap();
        stdout.await.unwrap().unwrap();
        stderr.await.unwrap().unwrap();
        let stdout = std::mem::take(&mut *stdout_sink.lock().unwrap());
        let stderr = std::mem::take(&mut *stderr_sink.lock().unwrap());
        std::process::Output {
            status,
            stdout,
            stderr,
        }
    }
}

/// Start liveion on an ephemeral loopback port with publisher override off, so
/// a second WHIP publish on the same stream is rejected with 409.
async fn start_liveion() -> SocketAddr {
    common::start_liveion_with(None, |cfg| cfg.strategy.override_publisher = false).await
}

/// Wait until `stream_id` has a Connected publish session.
///
/// The 30s budget outlasts the publisher's own 15s connect timeout, so a
/// struggling publisher surfaces its real error instead of a poll timeout. A
/// publisher that already exited will never connect, so fail at once; either
/// way the panic carries the output captured from the publishers so far.
async fn wait_stream_connected(
    addr: &SocketAddr,
    stream_id: &str,
    whip_single: &mut SpawnedLivewrk,
    whip_multi: &mut SpawnedLivewrk,
) {
    for attempt in 0..300 {
        for (name, publisher) in [("single", &mut *whip_single), ("multi", &mut *whip_multi)] {
            if publisher.has_exited() {
                let (stdout, stderr) = publisher.captured_output();
                panic!(
                    "publisher '{name}' exited before stream '{stream_id}' reached Connected:\nstdout:\n{stdout}\nstderr:\n{stderr}"
                );
            }
        }

        let res = reqwest::get(format!("http://{addr}{}", api::path::streams("")))
            .await
            .unwrap();
        assert_eq!(http::StatusCode::OK, res.status());

        let body = res.json::<Vec<api::response::Stream>>().await.unwrap();
        if let Some(r) = body.into_iter().find(|i| i.id == stream_id)
            && r.publish
                .sessions
                .iter()
                .any(|s| s.state == api::response::RTCPeerConnectionState::Connected)
        {
            return;
        }

        if attempt == 299 {
            let (single_stdout, single_stderr) = whip_single.captured_output();
            let (multi_stdout, multi_stderr) = whip_multi.captured_output();
            panic!(
                "stream '{stream_id}' did not reach Connected\npublisher 'single':\nstdout:\n{single_stdout}\nstderr:\n{single_stderr}\npublisher 'multi':\nstdout:\n{multi_stdout}\nstderr:\n{multi_stderr}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Extract the verification window count from livewrk's WHEP report.
fn verify_windows_total(stdout: &str, stderr: &str) -> u64 {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("Windows: "))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "livewrk output missing verification windows line:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            )
        })
}

/// Extract the total packet count from livewrk's stats report.
fn packets_total(stdout: &str, stderr: &str) -> u64 {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("Packets: "))
        .and_then(|rest| {
            rest.split_whitespace()
                .next()?
                .trim_end_matches(',')
                .parse()
                .ok()
        })
        .unwrap_or_else(|| {
            panic!("livewrk output missing packets line:\nstdout:\n{stdout}\nstderr:\n{stderr}")
        })
}

fn parse_json_report(stdout: &str, stderr: &str) -> serde_json::Value {
    let report = serde_json::from_str::<serde_json::Value>(stdout.trim()).unwrap_or_else(|e| {
        panic!("livewrk stdout is not pure JSON: {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    });
    for key in ["stats", "verification", "failures", "warnings", "success"] {
        assert!(report.get(key).is_some(), "missing {key}:\n{stdout}");
    }
    assert_eq!(report.as_object().unwrap().len(), 5, "report:\n{stdout}");
    report
}

/// Two publishers (one stream and three streams) and two subscribers with
/// decode verification, all as livewrk subprocesses against one liveion.
///
/// Multi-threaded runtime: the in-process server handles ICE/DTLS/SRTP for
/// all nine sessions, and a single-threaded runtime can stall ICE consent
/// checks long enough to drop publisher connections under load.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whip_whep_publish_and_subscribe_with_verification() {
    let addr = start_liveion().await;
    let base = format!("http://{addr}");

    // Publisher A: one stream (`single-0`); publisher B: three streams
    // (`multi-0/1/2`). The whip session index is appended to the URL's last
    // path segment. `--ice-server ""` disables ICE servers on both sides, so
    // the test sends no STUN traffic anywhere and passes on CI runners without
    // UDP egress: every peer connects over loopback host candidates.
    //
    // The 45s duration outlasts the 30s connect budget of
    // wait_stream_connected plus the 12s subscriber run, so the publishers
    // keep publishing until both subscribers are done.
    let mut whip_single = spawn_livewrk(&[
        "whip",
        "--whip",
        &format!("{base}/whip/single"),
        "--sessions",
        "1",
        "--duration",
        "45",
        "--ice-server",
        "",
        "--ice-addr",
        common::LOOPBACK_ICE_ADDR,
    ]);
    let mut whip_multi = spawn_livewrk(&[
        "whip",
        "--whip",
        &format!("{base}/whip/multi"),
        "--sessions",
        "3",
        "--duration",
        "45",
        "--ice-server",
        "",
        "--ice-addr",
        common::LOOPBACK_ICE_ADDR,
    ]);

    // Subscribe only after every stream is publishing.
    for stream in ["single-0", "multi-0", "multi-1", "multi-2"] {
        wait_stream_connected(&addr, stream, &mut whip_single, &mut whip_multi).await;
    }

    // Two concurrent subscribers: 2 sessions on the single stream and 3
    // sessions on one of the multi streams, both with decode verification.
    // The 12s duration covers session setup and codec announcement plus one
    // full 2s window: windows cut short by shutdown are not counted, and a
    // run with zero completed windows now exits non-zero.
    let mut whep_single = livewrk(&[
        "whep",
        "--whep",
        &format!("{base}/whep/single-0"),
        "--sessions",
        "2",
        "--duration",
        "12",
        "--verify-window",
        "2",
        "--output",
        "json",
        "--min-connected",
        "2",
        "--min-packets",
        "1",
        "--min-bytes",
        "1",
        "--ice-server",
        "",
        "--ice-addr",
        common::LOOPBACK_ICE_ADDR,
    ]);
    let mut whep_multi = livewrk(&[
        "whep",
        "--whep",
        &format!("{base}/whep/multi-1"),
        "--sessions",
        "3",
        "--duration",
        "12",
        "--verify-window",
        "2",
        "--control-channel",
        "--ice-server",
        "",
        "--ice-addr",
        common::LOOPBACK_ICE_ADDR,
    ]);
    let (whep_single, whep_multi) = tokio::join!(whep_single.output(), whep_multi.output());
    let whep_single = whep_single.unwrap();
    let whep_multi = whep_multi.unwrap();

    let stdout_single = String::from_utf8_lossy(&whep_single.stdout);
    let stderr_single = String::from_utf8_lossy(&whep_single.stderr);
    assert!(
        whep_single.status.success(),
        "single-stream whep failed:\nstdout:\n{stdout_single}\nstderr:\n{stderr_single}"
    );
    let report = parse_json_report(&stdout_single, &stderr_single);
    assert_eq!(report["success"], true, "report:\n{stdout_single}");
    assert_eq!(report["stats"]["sessions_connected"], 2);
    assert_eq!(report["stats"]["sessions_peer_created"], 2);
    assert_eq!(report["stats"]["sessions_sdp_exchanged"], 2);
    assert_eq!(report["stats"]["sessions_ice_connected"], 2);
    assert_eq!(report["stats"]["sessions_first_packet"], 2);
    assert_eq!(report["stats"]["sessions_failed"], 0);
    assert!(report["stats"]["total_packets"].as_u64().unwrap() > 0);
    assert!(report["stats"]["total_bytes"].as_u64().unwrap() > 0);
    assert!(report["failures"].as_array().unwrap().is_empty());
    assert!(
        report["verification"]["windows_total"].as_u64().unwrap() > 0,
        "verification did not run:\n{stdout_single}"
    );

    let stdout_multi = String::from_utf8_lossy(&whep_multi.stdout);
    let stderr_multi = String::from_utf8_lossy(&whep_multi.stderr);
    assert!(
        whep_multi.status.success(),
        "multi-stream whep failed:\nstdout:\n{stdout_multi}\nstderr:\n{stderr_multi}"
    );
    assert!(
        stdout_multi.contains("3 connected, 0 failed"),
        "stdout:\n{stdout_multi}\nstderr:\n{stderr_multi}"
    );
    assert!(
        stdout_multi.contains("Stages: 3 peer, 3 SDP, 3 ICE, 3 first packet"),
        "stdout:\n{stdout_multi}\nstderr:\n{stderr_multi}"
    );
    assert!(
        verify_windows_total(&stdout_multi, &stderr_multi) > 0,
        "verification did not run:\nstdout:\n{stdout_multi}\nstderr:\n{stderr_multi}"
    );

    let mut threshold_failure = livewrk(&[
        "whep",
        "--whep",
        &format!("{base}/whep/single-0"),
        "--sessions",
        "1",
        "--duration",
        "4",
        "--min-bytes",
        &u64::MAX.to_string(),
        "--output",
        "json",
        "--ice-server",
        "",
        "--ice-addr",
        common::LOOPBACK_ICE_ADDR,
    ]);
    // Deliberately end the run before a 5s verify window can complete, so the
    // verifier reports an unfinished run (windows_total == 0). This exercises
    // the tolerant downgrade of that verification failure to a warning; a
    // completed-but-failed window is covered by the acceptance unit tests.
    let mut tolerant = livewrk(&[
        "whep",
        "--whep",
        &format!("{base}/whep/single-0"),
        "--sessions",
        "1",
        "--duration",
        "2",
        "--verify-window",
        "5",
        "--verify-tolerant",
        "--output",
        "json",
        "--ice-server",
        "",
        "--ice-addr",
        common::LOOPBACK_ICE_ADDR,
    ]);
    // `single-0` already has an incumbent and publisher override is disabled;
    // `single-1` is new. The default partial-failure policy must still pass.
    let mut partial = livewrk(&[
        "whip",
        "--whip",
        &format!("{base}/whip/single"),
        "--sessions",
        "2",
        "--duration",
        "3",
        "--output",
        "json",
        "--ice-server",
        "",
        "--ice-addr",
        common::LOOPBACK_ICE_ADDR,
    ]);
    let (threshold_failure, tolerant, partial) = tokio::join!(
        threshold_failure.output(),
        tolerant.output(),
        partial.output()
    );
    let threshold_failure = threshold_failure.unwrap();
    let tolerant = tolerant.unwrap();
    let partial = partial.unwrap();

    let stdout = String::from_utf8_lossy(&threshold_failure.stdout);
    let stderr = String::from_utf8_lossy(&threshold_failure.stderr);
    assert!(!threshold_failure.status.success(), "stdout:\n{stdout}");
    let report = parse_json_report(&stdout, &stderr);
    assert_eq!(report["success"], false);
    assert_eq!(report["stats"]["sessions_connected"], 1);
    assert!(
        report["failures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|failure| failure.as_str().unwrap().contains("bytes"))
    );

    let stdout = String::from_utf8_lossy(&tolerant.stdout);
    let stderr = String::from_utf8_lossy(&tolerant.stderr);
    assert!(
        tolerant.status.success(),
        "tolerant verification failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let report = parse_json_report(&stdout, &stderr);
    assert_eq!(report["success"], true, "report:\n{stdout}");
    assert!(report["failures"].as_array().unwrap().is_empty());
    assert_eq!(
        report["verification"]["windows_total"].as_u64(),
        Some(0),
        "expected an unfinished verification run:\n{stdout}"
    );
    let unfinished_warning = livetwo::loadtest::acceptance::UNFINISHED_VERIFICATION_WARNING;
    assert!(
        report["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str() == Some(unfinished_warning)),
        "tolerant verification should downgrade the unfinished run to a warning:\n{stdout}"
    );

    let stdout = String::from_utf8_lossy(&partial.stdout);
    let stderr = String::from_utf8_lossy(&partial.stderr);
    assert!(
        partial.status.success(),
        "default partial failure semantics changed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let report = parse_json_report(&stdout, &stderr);
    assert_eq!(report["success"], true);
    assert_eq!(report["stats"]["sessions_total"], 2);
    assert_eq!(report["stats"]["sessions_connected"], 1);
    assert_eq!(report["stats"]["sessions_failed"], 1);
    assert!(report["failures"].as_array().unwrap().is_empty());
    assert!(!report["warnings"].as_array().unwrap().is_empty());

    // The publishers exit cleanly once their duration elapses. Their pipes
    // have been drained since spawn, so collect exit status and output. The
    // 60s budget covers whatever remains of the 45s duration once the
    // subscribers return.
    let whip_single = tokio::time::timeout(Duration::from_secs(60), whip_single.wait())
        .await
        .expect("single-stream publisher did not stop");
    let whip_multi = tokio::time::timeout(Duration::from_secs(60), whip_multi.wait())
        .await
        .expect("multi-stream publisher did not stop");

    let stdout_single = String::from_utf8_lossy(&whip_single.stdout);
    let stderr_single = String::from_utf8_lossy(&whip_single.stderr);
    assert!(
        whip_single.status.success(),
        "single-stream whip failed:\nstdout:\n{stdout_single}\nstderr:\n{stderr_single}"
    );
    assert!(
        stdout_single.contains("1 connected, 0 failed"),
        "stdout:\n{stdout_single}\nstderr:\n{stderr_single}"
    );
    assert!(
        packets_total(&stdout_single, &stderr_single) > 0,
        "single-stream publisher sent no media:\nstdout:\n{stdout_single}\nstderr:\n{stderr_single}"
    );

    let stdout_multi = String::from_utf8_lossy(&whip_multi.stdout);
    let stderr_multi = String::from_utf8_lossy(&whip_multi.stderr);
    assert!(
        whip_multi.status.success(),
        "multi-stream whip failed:\nstdout:\n{stdout_multi}\nstderr:\n{stderr_multi}"
    );
    assert!(
        stdout_multi.contains("3 connected, 0 failed"),
        "stdout:\n{stdout_multi}\nstderr:\n{stderr_multi}"
    );
    assert!(
        !stdout_multi.contains("Stages:"),
        "stdout:\n{stdout_multi}\nstderr:\n{stderr_multi}"
    );
    assert!(
        packets_total(&stdout_multi, &stderr_multi) > 0,
        "multi-stream publisher sent no media:\nstdout:\n{stdout_multi}\nstderr:\n{stderr_multi}"
    );
}

/// Both subcommands exit non-zero when the server is unreachable.
#[tokio::test]
async fn whip_whep_fail_when_server_unreachable() {
    common::init_test_environment();
    // Bind-then-drop hands us a loopback port that refuses connections, the
    // same trick `start_liveion` uses to find a free port.
    let port = {
        let listener =
            std::net::TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .unwrap();
        listener.local_addr().unwrap().port()
    };
    let mut whep = livewrk(&[
        "whep",
        "--whep",
        &format!("http://127.0.0.1:{port}/whep/nope"),
        "--sessions",
        "2",
        "--duration",
        "5",
        "--output",
        "json",
    ]);
    let mut whip = livewrk(&[
        "whip",
        "--whip",
        &format!("http://127.0.0.1:{port}/whip/nope"),
        "--sessions",
        "2",
        "--duration",
        "5",
        "--output",
        "json",
        "--ice-server",
        "",
    ]);
    let (whep, whip) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(30), whep.output()),
        tokio::time::timeout(Duration::from_secs(30), whip.output())
    );

    let whep = whep
        .expect("livewrk whep did not exit within 30s against an unreachable server")
        .unwrap();
    assert!(
        !whep.status.success(),
        "whep unexpectedly succeeded:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&whep.stdout),
        String::from_utf8_lossy(&whep.stderr)
    );
    let stdout = String::from_utf8_lossy(&whep.stdout);
    let stderr = String::from_utf8_lossy(&whep.stderr);
    let report = parse_json_report(&stdout, &stderr);
    assert_eq!(report["success"], false);
    assert_eq!(report["stats"]["sessions_connected"], 0);
    assert_eq!(report["stats"]["sessions_peer_created"], 2);
    assert_eq!(report["stats"]["sessions_sdp_exchanged"], 0);
    assert_eq!(report["stats"]["sessions_ice_connected"], 0);
    assert_eq!(report["stats"]["sessions_first_packet"], 0);
    assert!(!report["failures"].as_array().unwrap().is_empty());

    let whip = whip
        .expect("livewrk whip did not exit within 30s against an unreachable server")
        .unwrap();
    assert!(
        !whip.status.success(),
        "whip unexpectedly succeeded:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&whip.stdout),
        String::from_utf8_lossy(&whip.stderr)
    );
    let stdout = String::from_utf8_lossy(&whip.stdout);
    let stderr = String::from_utf8_lossy(&whip.stderr);
    let report = parse_json_report(&stdout, &stderr);
    assert_eq!(report["success"], false);
    assert_eq!(report["stats"]["sessions_connected"], 0);
    assert!(report["stats"].get("sessions_peer_created").is_none());
    assert!(!report["failures"].as_array().unwrap().is_empty());
}

/// Errors before session collection still produce the same JSON envelope.
#[tokio::test]
async fn whip_early_error_reports_json() {
    common::init_test_environment();
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        livewrk(&[
            "whip",
            "--whip",
            "://invalid",
            "--sessions",
            "1",
            "--duration",
            "1",
            "--output",
            "json",
            "--ice-server",
            "",
        ])
        .output(),
    )
    .await
    .expect("livewrk did not exit after an invalid WHIP URL")
    .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stdout:\n{stdout}");
    let report = parse_json_report(&stdout, &stderr);
    assert_eq!(report["success"], false);
    assert_eq!(report["stats"]["sessions_total"], 0);
    assert_eq!(report["stats"]["sessions_connected"], 0);
    assert!(report["verification"].is_null());
    assert!(report["warnings"].as_array().unwrap().is_empty());
    let failures = report["failures"].as_array().unwrap();
    assert_eq!(failures.len(), 1);
    assert!(failures[0].as_str().unwrap().contains("Invalid WHIP URL"));
}
