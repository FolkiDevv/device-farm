//! `farm-broker`: the device farm broker service.
//!
//! Configured through environment variables (see the README). Waits for
//! Nomad at startup, then serves until SIGTERM or Ctrl-C.

use std::time::Duration;

use anyhow::Context as _;
use farm_broker::{Config, StartError};
use tracing_subscriber::EnvFilter;

const RETRY: Duration = Duration::from_secs(5);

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

    let mut broker = loop {
        match farm_broker::start(config.clone()).await {
            Ok(broker) => break broker,
            Err(StartError::Nomad(error)) => {
                tracing::warn!(%error, "Nomad is not usable yet; retrying in {}s", RETRY.as_secs());
                tokio::select! {
                    () = tokio::time::sleep(RETRY) => {}
                    () = shutdown_signal() => return Ok(()),
                }
            }
            Err(error) => return Err(error).context("cannot start"),
        }
    };

    let token = broker.shutdown_token();
    tokio::select! {
        result = broker.wait() => result.context("server failed")?,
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
