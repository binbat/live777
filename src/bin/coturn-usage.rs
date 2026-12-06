//! Durable Coturn usage companion. Configuration is via environment; see docs/usage.md.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    liveman::usage::coturn_collector::run().await
}
