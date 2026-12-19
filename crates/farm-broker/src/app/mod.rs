//! The broker's modules. Everything lives one level below the crate root so
//! module-private items can be `pub(super)`: the workspace lints reject both
//! `pub` items that are unreachable and `pub(crate)` items in private
//! modules.

mod api;
mod broker;
mod config;
mod duration;
mod lease;
mod mcp;
mod nodes;
mod nomad;
mod placement;
mod schedule;
mod template;

use std::net::SocketAddr;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use broker::StartError;
pub use config::{Config, ConfigError};

use broker::{Broker, Setup};

/// A broker serving HTTP in the background.
#[derive(Debug)]
pub struct RunningBroker {
    addr: SocketAddr,
    shutdown: CancellationToken,
    server: JoinHandle<std::io::Result<()>>,
    reconcile: JoinHandle<()>,
}

impl RunningBroker {
    /// The address the HTTP server listens on.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Waits until the server stops (on [`RunningBroker::shutdown`] or an
    /// error).
    ///
    /// # Errors
    ///
    /// Returns the server's I/O error, if it failed.
    pub async fn wait(&mut self) -> std::io::Result<()> {
        match (&mut self.server).await {
            Ok(result) => result,
            Err(join) => Err(std::io::Error::other(join)),
        }
    }

    /// Stops serving and stops the reconcile loop. Leases are untouched:
    /// they live in Nomad and the next broker picks them up.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        self.reconcile.abort();
        if let Err(error) = self.wait().await {
            tracing::warn!(%error, "server stopped with an error");
        }
    }

    /// A token that stops the broker when cancelled.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

/// Registers the templates in Nomad, starts the reconcile loop and serves
/// HTTP on `config.listen`.
///
/// # Errors
///
/// [`StartError::Template`] when a template is invalid (fix the file);
/// [`StartError::Listen`] when the listen address cannot be bound;
/// [`StartError::Nomad`] when Nomad cannot be reached (worth retrying).
pub async fn start(config: Config) -> Result<RunningBroker, StartError> {
    let listen_error = |error: std::io::Error| {
        StartError::Listen(format!("cannot listen on {}: {error}", config.listen))
    };
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(listen_error)?;
    let addr = listener.local_addr().map_err(listen_error)?;
    let broker = Broker::start(Setup::from_config(&config)).await?;

    let shutdown = CancellationToken::new();
    let reconcile = tokio::spawn(broker.clone().run());
    let app = api::router(
        broker,
        config.agent_token,
        config.owner_token,
        config.lease_default,
        &config.allowed_hosts,
        shutdown.child_token(),
    );
    let stop = shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await
    });
    tracing::info!(%addr, "broker listening");
    Ok(RunningBroker {
        addr,
        shutdown,
        server,
        reconcile,
    })
}
