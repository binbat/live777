//! Durable Coturn usage companion: forwards native Coturn final allocation
//! events from Redis to liveman with a durable local outbox. See
//! docs/guide/usage.md.
use clap::Parser;

#[derive(Parser, Debug)]
#[command(about = "Coturn Redis final-allocation events → durable outbox → liveman usage API.")]
struct Args {
    /// Redis endpoint of Coturn's redis-statsdb
    #[arg(long)]
    redis_url: String,
    /// Stable identity of the Coturn process lifetime: keep across companion
    /// restarts, change when Coturn restarts
    #[arg(long)]
    instance_id: String,
    /// Configured Coturn provider id on liveman ([[usage.turns]])
    #[arg(long)]
    provider_id: String,
    /// Local durable outbox (append-only WAL directory)
    #[arg(long)]
    database: String,
    /// liveman base URL
    #[arg(long)]
    liveman_url: String,
    /// Operator token sent as Bearer
    #[arg(long)]
    liveman_token: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let args = Args::parse();
    liveman::usage::coturn_collector::run(liveman::usage::coturn_collector::Config {
        redis_url: args.redis_url,
        instance_id: args.instance_id,
        provider_id: args.provider_id,
        database: args.database,
        liveman_url: args.liveman_url,
        liveman_token: args.liveman_token,
    })
    .await
}
