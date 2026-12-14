//! Listening, and stopping without losing durable state.

use std::{future::Future, io, net::SocketAddr};

use thiserror::Error;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::Server;

#[derive(Debug, Error)]
pub enum ServeError {
    /// Exposing an unauthenticated agent beyond this machine is never implicit.
    #[error(
        "refusing to serve on non-loopback address {0} without an auth token; \
         set ServerConfig::auth_token (or HARNESS_SERVER_TOKEN) or bind a loopback address"
    )]
    InsecureBind(SocketAddr),
    #[error("failed to bind {address}: {source}")]
    Bind {
        address: SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("server I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("server task failed: {0}")]
    Task(String),
}

/// What happened while the server was stopping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShutdownReport {
    /// Runs that were active and were asked to cancel.
    pub cancelled_runs: usize,
    /// Whether every run reached its durable terminal state within the grace period.
    pub runs_drained: bool,
    /// Whether every connection closed within the grace period that followed.
    pub connections_drained: bool,
}

impl Server {
    /// Bind [`ServerConfig::bind_addr`](crate::ServerConfig::bind_addr) and serve
    /// in a background task until [`ServerHandle::shutdown`] is called.
    pub async fn bind(&self) -> Result<ServerHandle, ServeError> {
        let address = self.config().bind_addr;
        self.check_exposure(address)?;
        let listener = TcpListener::bind(address)
            .await
            .map_err(|source| ServeError::Bind { address, source })?;
        self.spawn(listener)
    }

    /// Serve on an existing listener in a background task.
    pub fn spawn(&self, listener: TcpListener) -> Result<ServerHandle, ServeError> {
        let local_addr = listener.local_addr()?;
        self.check_exposure(local_addr)?;
        let shutdown = CancellationToken::new();
        let server = self.clone();
        let signal = shutdown.clone().cancelled_owned();
        let task = tokio::spawn(async move { server.serve(listener, signal).await });
        Ok(ServerHandle { local_addr, shutdown, task })
    }

    /// Serve on `listener` until `shutdown` resolves, then stop gracefully:
    ///
    /// 1. stop accepting connections and refuse new runs (`503`);
    /// 2. cancel every active run and wait, at most
    ///    [`shutdown_grace`](crate::ServerConfig::shutdown_grace), for each to
    ///    persist its terminal event, which open streams still deliver;
    /// 3. end SSE streams and WebSocket connections and wait, for at most the
    ///    same period again, for the remaining connections to close.
    ///
    /// The wait is therefore bounded by twice the grace period. A server that
    /// has shut down cannot be served again.
    pub async fn serve<F>(
        &self,
        listener: TcpListener,
        shutdown: F,
    ) -> Result<ShutdownReport, ServeError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.check_exposure(listener.local_addr()?)?;
        let grace = self.config().shutdown_grace;
        let stop_accepting = CancellationToken::new();
        let serving = axum::serve(listener, self.router())
            .with_graceful_shutdown(stop_accepting.clone().cancelled_owned());
        let mut serving = Box::pin(std::future::IntoFuture::into_future(serving));

        tokio::select! {
            result = &mut serving => {
                // The accept loop ended on its own; there is nothing left to drain.
                result?;
                let cancelled_runs = self.runs().drain();
                let runs_drained = self.runs().wait_idle(grace).await;
                self.streams_closed().cancel();
                return Ok(ShutdownReport { cancelled_runs, runs_drained, connections_drained: true });
            }
            () = shutdown => {}
        }

        tracing::info!("shutdown requested; draining runs and connections");
        stop_accepting.cancel();
        let drain_runs = async {
            let cancelled_runs = self.runs().drain();
            let runs_drained = self.runs().wait_idle(grace).await;
            // Only now end the streams, so subscribers saw the terminal events.
            self.streams_closed().cancel();
            (cancelled_runs, runs_drained)
        };
        // `serving` must keep being polled: that is what closes the listener and
        // tells idle keep-alive connections to go away.
        let connections = tokio::time::timeout(grace.saturating_mul(2), &mut serving);
        let (connections, (cancelled_runs, runs_drained)) = tokio::join!(connections, drain_runs);
        let connections_drained = match connections {
            Ok(result) => {
                result?;
                true
            }
            Err(_) => false,
        };
        if !runs_drained || !connections_drained {
            tracing::warn!(runs_drained, connections_drained, "shutdown grace period elapsed");
        }
        Ok(ShutdownReport { cancelled_runs, runs_drained, connections_drained })
    }

    fn check_exposure(&self, address: SocketAddr) -> Result<(), ServeError> {
        if address.ip().is_loopback() || self.config().auth_token.is_some() {
            Ok(())
        } else {
            Err(ServeError::InsecureBind(address))
        }
    }
}

/// A server running in a background task.
///
/// Dropping the handle leaves the server running; call
/// [`shutdown`](Self::shutdown) to stop it.
#[derive(Debug)]
pub struct ServerHandle {
    local_addr: SocketAddr,
    shutdown: CancellationToken,
    task: JoinHandle<Result<ShutdownReport, ServeError>>,
}

impl ServerHandle {
    /// The address actually bound, with the real port when `:0` was requested.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// `http://<address>`, the base URL for clients on this machine.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// A token that triggers graceful shutdown when cancelled, for wiring to
    /// signal handlers without giving up the handle.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Stop gracefully and report how the drain went.
    pub async fn shutdown(self) -> Result<ShutdownReport, ServeError> {
        self.shutdown.cancel();
        self.wait().await
    }

    /// Wait for the server to stop, however that was triggered.
    pub async fn wait(self) -> Result<ShutdownReport, ServeError> {
        self.task.await.map_err(|error| ServeError::Task(error.to_string()))?
    }
}
