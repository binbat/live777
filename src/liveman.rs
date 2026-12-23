use std::path::Path;

use anyhow::Result;
use clap::{ArgAction, Parser};
use tracing::{Level, debug, info, warn};

mod config;
mod log;
mod utils;

#[derive(Parser)]
#[command(name = "liveman", version = version::version_with_features!(
    "webui",
    "net4mqtt",
    "recorder",
))]
struct Args {
    /// Verbose mode [default: "warn", -v "info", -vv "debug", -vvv "trace"]
    #[arg(short = 'v', action = ArgAction::Count)]
    verbose: u8,
    /// Set config file path
    #[arg(short, long, default_value_t = format!("{}.toml", "liveman"))]
    config: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let path = Path::new(&args.config);

    let cfg: liveman::config::Config = if path.try_exists()? {
        toml::from_str(std::fs::read_to_string(path)?.as_str())?
    } else {
        eprintln!("=== No any config file, use default config ===");
        Default::default()
    };
    let mut cfg = config::apply_env(cfg, "LIVEMAN__")?;

    cfg.validate()?;

    let log_level = if args.verbose != 0 {
        match args.verbose {
            1 => Level::INFO,
            2 => Level::DEBUG,
            _ => Level::TRACE,
        }
        .to_string()
    } else {
        cfg.log.level.to_ascii_uppercase()
    };

    #[cfg(debug_assertions)]
    log::set(
        format!(
            "liveman={},net4mqtt={},http_log={},webrtc=error",
            log_level, log_level, log_level
        ),
        std::io::stdout,
    );

    #[cfg(not(debug_assertions))]
    log::set(
        format!("liveman={},http_log={},webrtc=error", log_level, log_level),
        std::io::stdout,
    );

    warn!("set log level: [{}]", log_level);
    debug!("config loaded");

    let listener = tokio::net::TcpListener::bind(cfg.http.listen)
        .await
        .unwrap();

    let addr = listener.local_addr().unwrap();
    info!("Server listening on {}", addr);

    liveman::serve(cfg, listener, utils::shutdown_signal()).await;
    info!("Server graceful shutdown completed");

    Ok(())
}
