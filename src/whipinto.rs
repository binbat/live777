use anyhow::Result;
use clap::{ArgAction, Parser};
use tokio_util::sync::CancellationToken;
use tracing::{Level, info};

mod log;
mod utils;

#[derive(Parser)]
#[command(name = "whipinto", version = version::version_with_features!())]
struct Args {
    /// Verbose mode [default: "warn", -v "info", -vv "debug", -vvv "trace"]
    #[arg(short = 'v', action = ArgAction::Count, default_value_t = 0)]
    verbose: u8,
    /// SDP file, rtsp://[username]:[password]@[ip]:[port]/[stream], or synth://<vcodec>?...
    #[arg(short, long, default_value = "input.sdp")]
    input: String,
    /// The WHIP server endpoint to POST SDP offer to. e.g.: https://example.com/whip/777
    #[arg(short, long)]
    whip: String,
    /// Authentication token to use, will be sent in the HTTP Header as 'Bearer '
    #[arg(short, long)]
    token: Option<String>,
    /// Run a command as childprocess
    #[arg(long)]
    command: Option<String>,
    /// Cable UDP bridge URL for DataChannel <-> UDP forwarding
    /// Format: udp://<listen_host>:<listen_port>?host=<target_host>&port=<target_port>
    /// Example: udp://0.0.0.0:9001?host=127.0.0.1&port=9000
    #[arg(long)]
    cable_url: Option<String>,
    /// DataChannel label, joins the matching cable on the server
    #[arg(long, default_value = "-")]
    cable_label: String,
    #[command(flatten)]
    ice: iceserver::IceServerArgs,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let log_level = match args.verbose {
        0 => Level::WARN,
        1 => Level::INFO,
        2 => Level::DEBUG,
        _ => Level::TRACE,
    };

    log::set(
        format!(
            "whipinto={},livetwo={},rtsp={},webrtc=error",
            log_level, log_level, log_level,
        ),
        std::io::stdout,
    );

    let ct = CancellationToken::new();
    let handle = tokio::spawn(livetwo::whip::into(
        ct.clone(),
        args.input.clone(),
        args.whip.clone(),
        args.token.clone(),
        args.command.clone(),
        args.cable_url.clone(),
        args.cable_label.clone(),
        args.ice.to_rtc_ice_servers(),
        args.ice.resolve_ice_addrs(),
    ));

    utils::shutdown_signal().await;
    ct.cancel();
    handle.await??;
    info!("=== Graceful shutdown completed ===");

    Ok(())
}
