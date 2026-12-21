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
mod metrics;
mod nodes;
mod nomad;
mod placement;
mod schedule;
mod template;

use std::net::SocketAddr;
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use broker::StartError;
pub use config::{Config, ConfigError};

use api::Phase;
use broker::{Broker, Setup};

/// How long to wait between attempts to register the templates while Nomad
/// cannot be reached.
const START_RETRY: Duration = Duration::from_secs(5);

/// A broker serving HTTP in the background.
#[derive(Debug)]
pub struct RunningBroker {
    addr: SocketAddr,
    shutdown: CancellationToken,
    server: JoinHandle<std::io::Result<()>>,
    /// Registers the templates, then runs the reconcile loop.
    work: JoinHandle<()>,
    phase: watch::Receiver<Phase>,
}

impl RunningBroker {
    /// The address the HTTP server listens on.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Waits until the templates are registered and the broker serves
    /// agents and the owner.
    ///
    /// # Errors
    ///
    /// The final startup error, if starting failed for good.
    pub async fn ready(&self) -> Result<(), StartError> {
        let mut phase = self.phase.clone();
        let phase = phase
            .wait_for(|phase| !matches!(phase, Phase::Starting { .. }))
            .await
            .map_err(|closed| {
                StartError::Serve(format!("the broker stopped while starting: {closed}"))
            })?;
        match &*phase {
            Phase::Failed(error) => Err(error.clone()),
            Phase::Starting { .. } | Phase::Ready(_) => Ok(()),
        }
    }

    /// Waits until the server stops: on [`RunningBroker::shutdown`], when
    /// starting fails for good, or on a server error.
    ///
    /// # Errors
    ///
    /// The final startup error, or the server's I/O error.
    pub async fn wait(&mut self) -> Result<(), StartError> {
        match (&mut self.server).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(StartError::Serve(error.to_string())),
            Err(join) => return Err(StartError::Serve(join.to_string())),
        }
        match &*self.phase.borrow() {
            Phase::Failed(error) => Err(error.clone()),
            Phase::Starting { .. } | Phase::Ready(_) => Ok(()),
        }
    }

    /// Stops serving and stops the reconcile loop. Leases are untouched:
    /// they live in Nomad and the next broker picks them up.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        self.work.abort();
        if let Err(error) = self.wait().await {
            tracing::warn!(%error, "broker stopped with an error");
        }
    }

    /// A token that stops the broker when cancelled.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

/// Reads the templates, listens on `config.listen` and returns at once.
///
/// In the background the broker registers the templates in Nomad, retrying
/// while Nomad cannot be reached, then serves agents and the owner and
/// starts the reconcile loop. Until then `/healthz` reports `starting` and
/// other requests get 503 (see [`RunningBroker::ready`]).
///
/// # Errors
///
/// [`StartError::Template`] when a template or its values cannot be read;
/// [`StartError::Listen`] when the listen address cannot be bound. Errors
/// found later (a template Nomad rejects) stop the server; see
/// [`RunningBroker::wait`].
pub async fn start(config: Config) -> Result<RunningBroker, StartError> {
    let setup = Setup::from_config(&config)?;
    let listen_error = |error: std::io::Error| {
        StartError::Listen(format!("cannot listen on {}: {error}", config.listen))
    };
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .map_err(listen_error)?;
    let addr = listener.local_addr().map_err(listen_error)?;

    let shutdown = CancellationToken::new();
    let (phase_tx, phase) = watch::channel(Phase::Starting { nomad_down: false });
    let app = api::gate(phase.clone());
    let stop = shutdown.clone();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await
    });
    tracing::info!(%addr, "broker listening");
    let work = tokio::spawn(run(setup, config, phase_tx, shutdown.clone()));
    Ok(RunningBroker {
        addr,
        shutdown,
        server,
        work,
        phase,
    })
}

/// Registers the templates until that works or fails for good, then serves
/// and runs the reconcile loop.
async fn run(
    setup: Setup,
    config: Config,
    phase: watch::Sender<Phase>,
    shutdown: CancellationToken,
) {
    let broker = loop {
        match Broker::start(&setup).await {
            Ok(broker) => break broker,
            Err(StartError::Nomad(error)) => {
                tracing::warn!(
                    %error,
                    "Nomad is not usable yet; retrying in {}s",
                    START_RETRY.as_secs()
                );
                phase.send_replace(Phase::Starting { nomad_down: true });
                tokio::select! {
                    () = tokio::time::sleep(START_RETRY) => {}
                    () = shutdown.cancelled() => return,
                }
            }
            Err(error) => {
                tracing::error!(%error, "cannot start");
                phase.send_replace(Phase::Failed(error));
                shutdown.cancel();
                return;
            }
        }
    };
    let router = api::router(
        broker.clone(),
        config.agent_token,
        config.owner_token,
        config.lease_default,
        &config.allowed_hosts,
        shutdown.child_token(),
    );
    phase.send_replace(Phase::Ready(router));
    tracing::info!("broker ready");
    broker.run().await;
}
