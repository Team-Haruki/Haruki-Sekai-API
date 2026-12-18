//! Egress relay role. Reuses the SekaiAPI config file (or a minimal one with
//! `backend: {}`): the `egress_relay` section holds the listen address, the
//! token and the allowed game hosts. See `haruki_sekai_api::relay`.
//! `GET /metrics` on the same listener takes `backend.internal_tokens.metrics`
//! or `backend.internal_token` (404 with neither; never the relay token).

use std::net::SocketAddr;
use std::sync::Arc;

use tracing::info;

use haruki_sekai_api::config::{Config, Program};
use haruki_sekai_api::relay::{self, Relay};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let file = Config::load_file(Program::Relay)?;
    sekai_http::logging::init(&file.config.backend.log_level);
    info!(
        "Haruki Egress Relay v{} starting",
        env!("CARGO_PKG_VERSION")
    );
    file.startup_check(Program::Relay)?;
    haruki_sekai_api::telemetry::install("egress_relay");
    let config = file.config;
    let Some(relay_config) = config.egress_relay.clone() else {
        anyhow::bail!("the config has no `egress_relay` section");
    };
    let metrics_tokens = haruki_sekai_api::telemetry::metrics_tokens(&config.backend, "");
    let relay = Arc::new(
        Relay::new(&relay_config)
            .map_err(anyhow::Error::msg)?
            .with_metrics_tokens(metrics_tokens),
    );
    let addr: SocketAddr = relay_config.listen.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(
        "Egress relay listening on {} for {} host(s)",
        addr,
        relay_config.allow_hosts.len()
    );
    relay::serve(listener, relay, sekai_http::server::shutdown_signal()).await;
    Ok(())
}
