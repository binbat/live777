//! livewrk — load testing tool for live777: WHIP publish and WHEP subscribe.
//! Named after `wrk`, the HTTP benchmarking tool.
//!
//! Usage:
//!   livewrk whip  --whip http://localhost:7777/whip/load --sessions 100 --duration 60
//!   livewrk whep  --whep http://localhost:7777/whep/load-0 --sessions 100 --duration 60
//!   livewrk whep  --whep ... --verify-window 5   # also decode-verify one session at a time
//!
//! The whip subcommand appends `-N` to the last path segment, so the whip
//! example above publishes the streams `load-0` .. `load-99`.
//! The `whip` subcommand and `whep --verify-window` require the `rsmpeg` feature.
//! Decode verification also requires a sibling `whepprobe` executable (or
//! `LIVE777_WHEPPROBE_BIN`) to run as an isolated worker.

use std::time::Duration;

use anyhow::Result;
use clap::{ArgAction, Parser, Subcommand, ValueEnum};
use tokio_util::sync::CancellationToken;
use tracing::{Level, info};

#[path = "../log.rs"]
mod log;
#[path = "../utils.rs"]
mod utils;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Human,
    Json,
}

#[derive(Debug, Clone, Copy, clap::Args)]
struct AcceptanceArgs {
    /// Output format: human, json
    #[arg(long, value_enum, default_value = "human", global = true)]
    output: OutputFormat,

    /// Minimum connected sessions required for success
    #[arg(long, default_value_t = 0, global = true)]
    min_connected: u64,

    /// Minimum aggregate packets required for success
    #[arg(long, default_value_t = 0, global = true)]
    min_packets: u64,

    /// Minimum aggregate bytes required for success
    #[arg(long, default_value_t = 0, global = true)]
    min_bytes: u64,

    /// Fail if any session fails or is aborted
    #[arg(long, global = true)]
    fail_on_any_session: bool,
}

impl AcceptanceArgs {
    fn criteria(
        self,
        verification_requested: bool,
        verification_tolerant: bool,
    ) -> livetwo::loadtest::acceptance::AcceptanceCriteria {
        livetwo::loadtest::acceptance::AcceptanceCriteria {
            min_connected: self.min_connected,
            min_packets: self.min_packets,
            min_bytes: self.min_bytes,
            fail_on_any_session: self.fail_on_any_session,
            verification_requested,
            verification_tolerant,
        }
    }
}

#[derive(Parser)]
#[command(name = "livewrk", version = version::version_with_features!())]
struct Args {
    /// Verbose mode [default: "warn", -v "info", -vv "debug", -vvv "trace"]
    #[arg(short = 'v', action = ArgAction::Count, default_value_t = 0, global = true)]
    verbose: u8,

    #[command(flatten)]
    acceptance: AcceptanceArgs,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Publish N concurrent synthetic WHIP streams (requires the rsmpeg feature)
    Whip(WhipArgs),
    /// Subscribe N concurrent WHEP sessions to one already-published stream
    Whep(WhepArgs),
}

#[derive(clap::Args)]
struct WhipArgs {
    /// The WHIP server endpoint base URL; each session appends `-N` to the
    /// last path segment. e.g.: http://localhost:7777/whip/load
    #[arg(short, long)]
    whip: String,

    /// Authentication token to use, will be sent in the HTTP Header as 'Bearer '
    #[arg(short, long)]
    token: Option<String>,

    /// Number of concurrent WHIP publish sessions
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u64).range(1..))]
    sessions: u64,

    /// Milliseconds to wait between spawning each session (ramp-up)
    #[arg(long, default_value_t = 10)]
    ramp_ms: u64,

    /// Observation duration in seconds after ramp-up; sessions stop afterwards
    // The 1-year cap keeps the downstream `Instant::now() + duration`
    // deadline computation from overflowing.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=31536000))]
    duration: u64,

    /// Video codec: vp8, vp9, h264, h265, av1
    #[arg(long = "vcodec", default_value = "vp8")]
    video_codec: String,

    /// Audio codec: opus, g722 (omit for no audio)
    #[arg(long = "acodec")]
    audio_codec: Option<String>,

    /// Video width in pixels
    #[arg(long, default_value_t = 640)]
    width: u32,

    /// Video height in pixels
    #[arg(long, default_value_t = 480)]
    height: u32,

    /// Video frame rate
    #[arg(long, default_value_t = 30)]
    fps: u32,

    #[command(flatten)]
    ice: iceserver::IceServerArgs,
}

#[derive(clap::Args)]
struct WhepArgs {
    /// The WHEP endpoint of an already-published stream, e.g.
    /// http://localhost:7777/whep/load-0. Publish one first (e.g. `livewrk
    /// whip`, which appends `-N` to the last path segment, or `whipsynth`).
    #[arg(short, long)]
    whep: String,

    /// Authentication token to use, will be sent in the HTTP Header as 'Bearer '
    #[arg(short, long)]
    token: Option<String>,

    /// Number of concurrent WHEP subscribe sessions
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u64).range(1..))]
    sessions: u64,

    /// Milliseconds to wait between spawning each session (ramp-up)
    #[arg(long, default_value_t = 10)]
    ramp_ms: u64,

    /// Observation duration in seconds after ramp-up; sessions stop afterwards
    // The 1-year cap keeps the downstream `Instant::now() + duration`
    // deadline computation from overflowing.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=31536000))]
    duration: u64,

    /// Enable decode verification: a single rotating verifier decodes one
    /// session at a time for this many seconds, then switches to the next
    /// session, so decode cost stays constant regardless of the session
    /// count. Requires the rsmpeg feature.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    verify_window: Option<u64>,

    /// Only report verification failures instead of failing the whole run
    #[arg(long)]
    verify_tolerant: bool,

    /// Negotiate a DataChannel/SCTP control channel for each WHEP session
    #[arg(long)]
    control_channel: bool,

    #[command(flatten)]
    ice: iceserver::IceServerArgs,
}

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let output = args.acceptance.output;
    let code = match run(args).await {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            if matches!(output, OutputFormat::Json) {
                let report =
                    livetwo::loadtest::acceptance::RunReport::operational_failure(format!("{e:?}"));
                print_report("", &report, output);
            } else {
                eprintln!("Error: {e:?}");
            }
            1
        }
    };
    std::process::exit(code);
}

async fn run(args: Args) -> Result<bool> {
    let (log_level, webrtc_level) = match args.verbose {
        0 => (Level::WARN, Level::ERROR),
        1 => (Level::INFO, Level::WARN),
        2 => (Level::DEBUG, Level::INFO),
        _ => (Level::TRACE, Level::DEBUG),
    };

    let filter = format!(
        "livewrk={},livetwo={},webrtc={}",
        log_level, log_level, webrtc_level,
    );
    if matches!(args.acceptance.output, OutputFormat::Json) {
        log::set_with(filter, std::io::stderr);
    } else {
        log::set(filter);
    }

    let acceptance = args.acceptance;
    let success = match args.command {
        Command::Whip(whip_args) => run_whip(whip_args, acceptance).await?,
        Command::Whep(whep_args) => run_whep(whep_args, acceptance).await?,
    };

    info!("=== Graceful shutdown completed ===");
    Ok(success)
}

/// Cancel `ct` on the first SIGINT/SIGTERM so a running loadtest drains and
/// reports; exit immediately on a second signal.
fn spawn_signal_handler(ct: CancellationToken) {
    tokio::spawn(async move {
        utils::shutdown_signal().await;
        info!(
            "Shutdown signal received, starting graceful shutdown; press Ctrl-C again to force quit"
        );
        ct.cancel();
        utils::shutdown_signal().await;
        info!("Second shutdown signal received, force quitting");
        std::process::exit(130);
    });
}

/// Convert the CLI `--sessions` count to `usize`, failing with a clear
/// message instead of silently truncating on 32-bit platforms.
fn session_count(sessions: u64) -> Result<usize> {
    usize::try_from(sessions).map_err(|_| {
        anyhow::anyhow!(
            "--sessions {sessions} exceeds this platform's maximum of {}",
            usize::MAX
        )
    })
}

fn format_stats(kind: &str, stats: &livetwo::loadtest::LoadtestStats) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    writeln!(out, "\n══════════════════════════════════════════════").unwrap();
    writeln!(out, "  {kind} loadtest results").unwrap();
    writeln!(
        out,
        "  Sessions: {} total, {} connected, {} failed, {} cancelled, {} aborted",
        stats.sessions_total,
        stats.sessions_connected,
        stats.sessions_failed,
        stats.sessions_cancelled,
        stats.sessions_aborted
    )
    .unwrap();
    if let (Some(peer), Some(sdp), Some(ice), Some(pkt)) = (
        stats.sessions_peer_created,
        stats.sessions_sdp_exchanged,
        stats.sessions_ice_connected,
        stats.sessions_first_packet,
    ) {
        writeln!(
            out,
            "  Stages: {peer} peer, {sdp} SDP, {ice} ICE, {pkt} first packet"
        )
        .unwrap();
    }
    writeln!(
        out,
        "  Packets: {}, bytes: {} ({:.2} MB)",
        stats.total_packets,
        stats.total_bytes,
        stats.total_bytes as f64 / 1_000_000.0
    )
    .unwrap();
    if stats.total_errors > 0 {
        writeln!(out, "  Media write errors: {}", stats.total_errors).unwrap();
    }
    if stats.total_nack_count > 0 || stats.total_pli_count > 0 {
        writeln!(
            out,
            "  RTCP feedback: {} NACK, {} PLI",
            stats.total_nack_count, stats.total_pli_count
        )
        .unwrap();
    }
    if stats.sessions_connected > 0 {
        let avg = stats.total_connected_duration / stats.sessions_connected as u32;
        writeln!(out, "  Avg connected duration: {avg:.1?}").unwrap();
    }
    writeln!(out, "══════════════════════════════════════════════\n").unwrap();
    out
}

fn print_stats(kind: &str, stats: &livetwo::loadtest::LoadtestStats) {
    print!("{}", format_stats(kind, stats));
}

fn print_report(
    kind: &str,
    report: &livetwo::loadtest::acceptance::RunReport,
    output: OutputFormat,
) {
    match output {
        OutputFormat::Human => {
            print_stats(kind, &report.stats);
            if let Some(verify) = &report.verification {
                print_verify_stats(verify);
            }
            for warning in &report.warnings {
                eprintln!("WARNING: {warning}");
            }
            for failure in &report.failures {
                eprintln!("ERROR: {failure}");
            }
        }
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(report)
                .expect("loadtest report should always be serializable");
            println!("{json}");
        }
    }
}

#[cfg(feature = "rsmpeg")]
async fn run_whip(args: WhipArgs, acceptance: AcceptanceArgs) -> Result<bool> {
    use anyhow::{Context, anyhow};

    let video_codec_cli = cli::codec_from_str(&args.video_codec)
        .with_context(|| format!("Invalid video codec: {}", args.video_codec))?;
    let video_codec = livetwo::source::VideoCodec::from_cli(video_codec_cli)
        .ok_or_else(|| anyhow!("Unsupported video codec: {}", args.video_codec))?;

    let audio_codec = match &args.audio_codec {
        Some(name) => {
            let audio_codec_cli = cli::codec_from_str(name)
                .with_context(|| format!("Invalid audio codec: {}", name))?;
            Some(
                livetwo::source::AudioCodec::from_cli(audio_codec_cli)
                    .ok_or_else(|| anyhow!("Unsupported audio codec: {}", name))?,
            )
        }
        None => None,
    };

    let publisher_config = livetwo::whipsynth::PublisherConfig {
        whip_url: args.whip,
        token: args.token,
        video_codec,
        audio_codec,
        width: args.width,
        height: args.height,
        fps: args.fps,
        duration: None,
        ice_servers: args.ice.to_rtc_ice_servers(),
        ice_addrs: args.ice.resolve_ice_addrs(),
    };

    let config = livetwo::loadtest::LoadtestConfig {
        session_count: session_count(args.sessions)?,
        spawn_interval: Duration::from_millis(args.ramp_ms),
        duration: Some(Duration::from_secs(args.duration)),
    };

    let ct = CancellationToken::new();
    spawn_signal_handler(ct.clone());

    let stats = livetwo::loadtest::whip::collect(&config, publisher_config, ct).await?;
    let report = livetwo::loadtest::acceptance::RunReport::new(
        stats,
        None,
        acceptance.criteria(false, false),
    );
    let success = report.success;
    print_report("WHIP publish", &report, acceptance.output);
    Ok(success)
}

#[cfg(not(feature = "rsmpeg"))]
async fn run_whip(_args: WhipArgs, _acceptance: AcceptanceArgs) -> Result<bool> {
    anyhow::bail!(
        "the `whip` subcommand requires the `rsmpeg` feature; rebuild with --features rsmpeg"
    )
}

async fn run_whep(args: WhepArgs, acceptance: AcceptanceArgs) -> Result<bool> {
    let verification_requested = args.verify_window.is_some();
    let params = livetwo::loadtest::whep::WhepLoadParams {
        whep_url: args.whep,
        token: args.token,
        ice_servers: args.ice.to_rtc_ice_servers(),
        ice_addrs: args.ice.resolve_ice_addrs(),
        verify_window: args.verify_window.map(Duration::from_secs),
        control_channel: args.control_channel,
    };

    let config = livetwo::loadtest::LoadtestConfig {
        session_count: session_count(args.sessions)?,
        spawn_interval: Duration::from_millis(args.ramp_ms),
        duration: Some(Duration::from_secs(args.duration)),
    };

    let ct = CancellationToken::new();
    spawn_signal_handler(ct.clone());

    let (stats, verification) = livetwo::loadtest::whep::collect(&config, params, ct).await?;
    let report = livetwo::loadtest::acceptance::RunReport::new(
        stats,
        verification,
        acceptance.criteria(verification_requested, args.verify_tolerant),
    );
    let success = report.success;
    print_report("WHEP subscribe", &report, acceptance.output);
    Ok(success)
}

fn print_verify_stats(verify: &livetwo::loadtest::whep::VerifyStats) {
    println!("  Decode verification:");
    if let Some(note) = &verify.note {
        println!("    {note}");
    }
    println!(
        "    Windows: {} total, {} ok, {} failed",
        verify.windows_total, verify.windows_ok, verify.windows_failed
    );
    println!(
        "    Sessions verified: {}, failed: {}",
        verify.sessions_covered.len(),
        verify.sessions_failed.len()
    );
    println!("    Frames decoded: {}", verify.frames_decoded);
    if let Some(error) = &verify.last_error {
        println!("    Last error: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_stats_prints_stages_only_when_present() {
        let whep_stats = livetwo::loadtest::LoadtestStats {
            sessions_total: 10,
            sessions_peer_created: Some(10),
            sessions_sdp_exchanged: Some(9),
            sessions_ice_connected: Some(8),
            sessions_first_packet: Some(7),
            ..Default::default()
        };

        let whep_report = format_stats("WHEP subscribe", &whep_stats);
        assert!(whep_report.contains("Stages: 10 peer, 9 SDP, 8 ICE, 7 first packet"));
        let whep_json = serde_json::to_value(&whep_stats).unwrap();
        assert_eq!(whep_json["sessions_peer_created"], 10);
        assert_eq!(whep_json["sessions_sdp_exchanged"], 9);
        assert_eq!(whep_json["sessions_ice_connected"], 8);
        assert_eq!(whep_json["sessions_first_packet"], 7);

        let whip_stats = livetwo::loadtest::LoadtestStats {
            sessions_total: 10,
            ..Default::default()
        };
        let whip_report = format_stats("WHIP publish", &whip_stats);
        assert!(!whip_report.contains("Stages:"));
        let whip_json = serde_json::to_value(&whip_stats).unwrap();
        assert!(whip_json.get("sessions_peer_created").is_none());
        assert!(whip_json.get("sessions_sdp_exchanged").is_none());
        assert!(whip_json.get("sessions_ice_connected").is_none());
        assert!(whip_json.get("sessions_first_packet").is_none());
    }
}
