//! `harness serve`: the agent behind the HTTP, SSE, and WebSocket API.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use harness_server::{GatewayApprovals, InMemoryApprovalGateway, Server, ServerConfig};

use crate::{
    app::{App, Frontend},
    cli::ServeArgs,
};

/// Serve until interrupted, then shut down gracefully.
pub async fn run(workspace: &Path, data_dir: PathBuf, args: ServeArgs) -> Result<()> {
    let mut config = ServerConfig::from_env().map_err(|error| anyhow!(error))?;
    if let Some(bind) = args.bind {
        config.bind_addr = bind;
    }
    let authenticated = config.auth_token.is_some();

    // Tool approvals are answered by API clients, not on this terminal.
    let gateway = Arc::new(InMemoryApprovalGateway::new());
    let approvals = Arc::new(GatewayApprovals::new(gateway.clone()));
    let app = App::build(workspace, data_dir, &args.agent, Frontend::Custom(approvals)).await?;

    let server = Server::builder(app.agent.clone())
        .config(config)
        .approval_gateway(gateway)
        .build()
        .map_err(|error| anyhow!(error))?;
    let handle = server.bind().await.map_err(|error| anyhow!(error))?;

    let style = app.style;
    eprintln!("{} listening on {}", style.bold("harness"), style.cyan(&handle.url()));
    eprintln!(
        "{}",
        style.dim(&format!(
            "{} · mode {} · workspace {}",
            app.selection.label(),
            app.agent.permissions().mode(),
            app.workspace.display()
        ))
    );
    eprintln!(
        "{}",
        style.dim(if authenticated {
            "requests must carry the bearer token from HARNESS_SERVER_TOKEN"
        } else {
            "no token set: only this machine can connect (set HARNESS_SERVER_TOKEN to require one)"
        })
    );
    eprintln!("{}", style.dim(&format!("API description: {}/v1/openapi.json", handle.url())));

    let shutdown = handle.shutdown_token();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shutdown.cancel();
        }
    });
    let report = handle.wait().await.context("serve the API")?;
    app.shutdown().await;
    eprintln!(
        "{}",
        style.dim(&format!(
            "stopped ({} run(s) cancelled{})",
            report.cancelled_runs,
            if report.runs_drained { "" } else { ", some did not finish in time" }
        ))
    );
    Ok(())
}
