use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use local_agent_mcp::{
    application::TaskService, config::Config, mcp::DelegationServer, opencode::Client,
    workspace::isolation::Sandbox,
};
use rmcp::{ServiceExt, transport::stdio};
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    #[arg(long)]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .with_target(false)
        .init();

    let args = Args::parse();
    let config = Config::load(&args.config)?;
    let _server_lock = config.lock_data_directory()?;
    let credential = std::env::var(&config.opencode.credential_env)
        .context("OpenCode credential unavailable")?;
    let client = Client::new(
        config
            .opencode
            .base_url
            .parse()
            .context("invalid OpenCode origin")?,
        credential.into(),
    )?;
    let sandbox = Sandbox::new(&config.isolation.adapter)?;
    let shutdown_timeout = Duration::from_secs(config.server.shutdown_timeout_secs);
    let shutdown = CancellationToken::new();
    let service = Arc::new(TaskService::new(config, client, sandbox, shutdown.clone()).await?);
    let server = DelegationServer::new(Arc::clone(&service))
        .serve(stdio())
        .await?;
    let token = server.cancellation_token();
    let mut termination = signal(SignalKind::terminate())?;
    let mut scheduler = tokio::spawn(service.run());
    let mut scheduler_failure = None;

    let server_result: Result<()> = tokio::select! {
        result = server.waiting() => result.map(|_| ()).map_err(Into::into),
        interrupted = tokio::signal::ctrl_c() => interrupted.map_err(Into::into),
        _ = termination.recv() => Ok(()),
        result = &mut scheduler => { scheduler_failure = Some(result); Ok(()) },
    };
    shutdown.cancel();
    token.cancel();
    if let Some(result) = scheduler_failure {
        result??;
    } else {
        tokio::time::timeout(shutdown_timeout, scheduler)
            .await
            .context("scheduler did not stop within its shutdown window")???;
    }
    server_result
}
