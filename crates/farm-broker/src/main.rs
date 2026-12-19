//! `farm-broker`: the device farm broker service.
//!
//! Configured through environment variables (see the README). Listens at
//! once, registers its templates in Nomad as soon as Nomad answers, then
//! serves until SIGTERM or Ctrl-C.

use anyhow::Context as _;
use farm_broker::Config;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let filter = EnvFilter::try_from_env("FARM_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    if std::env::var("FARM_LOG_FORMAT").is_ok_and(|format| format == "json") {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let config = Config::from_env().context("invalid configuration")?;
    tracing::debug!(?config, "configuration");

    let mut broker = farm_broker::start(config).await.context("cannot start")?;

    let token = broker.shutdown_token();
    tokio::select! {
        result = broker.wait() => result.context("broker stopped")?,
        () = shutdown_signal() => {
            tracing::info!("shutting down");
            token.cancel();
            broker.wait().await.context("server failed during shutdown")?;
        }
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!(%error, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
