use std::time::Duration;

use anyhow::{Context, Result};
use clap::{ArgAction, Parser, ValueEnum};
use tracing::{Level, info};

mod log;

use livetwo::probe::{ProbeBackend, ProbeConfig, ProbeResult, rsmpeg::RsmpegProbe};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OutputFormat {
    Human,
    Json,
}

#[derive(Parser)]
#[command(name = "whepprobe", version = version::version_with_features!())]
struct Args {
    /// Verbose mode [default: "warn", -v "info", -vv "debug", -vvv "trace"]
    #[arg(short = 'v', action = ArgAction::Count, default_value_t = 0)]
    verbose: u8,

    /// WHEP endpoint URL, e.g. http://localhost:7777/whep/live
    #[arg(short, long, required_unless_present = "decode_worker")]
    whep: Option<String>,

    /// Internal RTP decode worker; its stdin/stdout are a private binary protocol.
    #[arg(long, hide = true)]
    decode_worker: bool,

    /// Output format: human, json
    #[arg(short, long, value_enum, default_value = "human")]
    output: OutputFormat,

    /// Overall timeout in seconds
    #[arg(long, default_value_t = 30)]
    timeout: u64,

    /// Expected video codec: vp8, vp9, h264, h265, av1.
    /// The rsmpeg backend auto-detects the codec from the WHEP session, so
    /// this option only affects the reported result.
    #[arg(long)]
    codec: Option<String>,

    /// H265 sprop parameters (`sprop-vps=...;sprop-sps=...;sprop-pps=...`)
    #[arg(long)]
    sprop_params: Option<String>,

    /// How many seconds to decode after the WHEP session connects
    #[arg(long, default_value_t = 5)]
    decode_duration: u64,

    /// Authentication token to use, sent in the HTTP Authorization header as 'Bearer '
    #[arg(short, long)]
    token: Option<String>,

    #[command(flatten)]
    ice: iceserver::IceServerArgs,
}

#[tokio::main]
async fn main() {
    let code = match run().await {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            eprintln!("Error: {e:?}");
            1
        }
    };
    std::process::exit(code);
}

async fn run() -> Result<bool> {
    let args = Args::parse();

    let (log_level, webrtc_level) = match args.verbose {
        0 => (Level::WARN, Level::ERROR),
        1 => (Level::INFO, Level::WARN),
        2 => (Level::DEBUG, Level::INFO),
        _ => (Level::TRACE, Level::DEBUG),
    };

    let filter = format!(
        "whepprobe={},livetwo={},webrtc={}",
        log_level, log_level, webrtc_level,
    );
    if args.decode_worker {
        // The worker reserves stdout for binary framing; all diagnostics,
        // including verbose decoder logs, belong exclusively on stderr.
        log::set(filter, std::io::stderr);
        livetwo::probe::worker::run_stdio().await?;
        return Ok(true);
    }
    if matches!(args.output, OutputFormat::Json) {
        log::set(filter, std::io::stderr);
    } else {
        log::set(filter, std::io::stdout);
    }

    let config = match build_config(&args) {
        Ok(config) => config,
        Err(error) => {
            let failed = ProbeResult::failed("rsmpeg", format!("{error:?}"));
            print_result(&failed, args.output);
            return Ok(false);
        }
    };

    info!(
        whep_url = %config.whep_url,
        codec = ?config.video_codec,
        timeout = ?config.timeout,
        "Starting WHEP probe (rsmpeg)"
    );

    let backend = RsmpegProbe {
        decode_duration: Duration::from_secs(args.decode_duration),
    };

    // `probe()` bounds its own phases by `config.timeout`; this outer guard is
    // only a last resort against a wedged future. It must outlast the trailing
    // graceful shutdown and the decode workers' bounded kill+reap, otherwise a
    // probe that legitimately ran to its deadline is reported as a bare
    // timeout and its shutdown is dropped mid-flight.
    const WEDGE_GUARD_MARGIN: Duration = Duration::from_secs(5);
    let hard_timeout = config.timeout
        + livetwo::utils::shutdown::DEFAULT_SHUTDOWN_TIMEOUT
        + livetwo::probe::worker::REAP_TIMEOUT
        + WEDGE_GUARD_MARGIN;
    match tokio::time::timeout(hard_timeout, backend.probe(&config)).await {
        Ok(Ok(result)) => {
            let success = result.success;
            print_result(&result, args.output);
            if success {
                info!("=== Probe succeeded ===");
            }
            Ok(success)
        }
        Ok(Err(error)) => {
            let failed = ProbeResult::failed("rsmpeg", format!("{error:?}"));
            print_result(&failed, args.output);
            Ok(false)
        }
        Err(_) => {
            // Report the budget the user configured, not the outer guard: the
            // guard exists to catch a wedged future, and printing its total
            // would look like `--timeout` was ignored.
            let failed = ProbeResult::failed(
                "rsmpeg",
                format!(
                    "timed out after {:?} (hard limit {hard_timeout:?})",
                    config.timeout
                ),
            );
            print_result(&failed, args.output);
            Ok(false)
        }
    }
}

fn build_config(args: &Args) -> Result<ProbeConfig> {
    let codec = match &args.codec {
        Some(c) => Some(cli::codec_from_str(c).with_context(|| format!("Invalid codec: {c}"))?),
        None => None,
    };

    Ok(ProbeConfig {
        whep_url: args
            .whep
            .clone()
            .context("WHEP URL is required outside decode-worker mode")?,
        timeout: Duration::from_secs(args.timeout),
        video_codec: codec,
        sprop_params: args.sprop_params.clone(),
        token: args.token.clone(),
        ice_servers: args.ice.to_rtc_ice_servers(),
        ice_addrs: args.ice.resolve_ice_addrs(),
    })
}

fn print_result(result: &ProbeResult, format: OutputFormat) {
    match format {
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(result)
                .expect("ProbeResult should always be serializable");
            println!("{json}");
        }
        OutputFormat::Human => {
            println!("=== WHEP Probe Result ===");
            println!("Backend:        {}", result.backend);
            println!("Connected:      {}", result.connected);
            println!("Success:        {}", result.success);
            if let Some(video_codec) = &result.video_codec {
                println!("Video codec:    {}", video_codec);
            }
            if let Some(audio_codec) = &result.audio_codec {
                println!("Audio codec:    {}", audio_codec);
            }
            if result.width > 0 && result.height > 0 {
                println!("Resolution:     {}x{}", result.width, result.height);
            }
            if result.frame_count > 0 {
                println!("Video frames:   {}", result.frame_count);
            }
            if result.audio_frame_count > 0 {
                println!("Audio frames:   {}", result.audio_frame_count);
                println!(
                    "Audio format:   {} Hz, {} channels",
                    result.audio_sample_rate, result.audio_channels
                );
            }
            if result.video_tracks > 0 {
                println!("Video tracks:   {}", result.video_tracks);
            }
            if result.audio_tracks > 0 {
                println!("Audio tracks:   {}", result.audio_tracks);
            }
            if result.video_bytes_received > 0 {
                println!("Video bytes:    {}", result.video_bytes_received);
            }
            if result.audio_bytes_received > 0 {
                println!("Audio bytes:    {}", result.audio_bytes_received);
            }
            println!("Duration:       {} ms", result.duration_ms);
            if let Some(error) = &result.error {
                println!("Error:          {}", error);
            }
        }
    }
}
