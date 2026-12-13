use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use local_agent_mcp::{
    application::TaskService,
    config::Config,
    mcp::DelegationServer,
    opencode::{Client, ManagedServer},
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
async fn main() {
    let result = run().await;
    if let Err(error) = &result {
        eprintln!("Error: {error:?}");
    }
    // A pending read of an open stdin would keep the runtime from shutting down.
    std::process::exit(i32::from(result.is_err()));
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .with_target(false)
        .init();

    let args = Args::parse();
    let mut config = Config::load(&args.config)?;
    let _instance_lock = config.lock_instance()?;
    let (mut opencode, client) =
        ManagedServer::start(&config.opencode.binary, &config.server.data_dir).await?;
    let result = serve(config, client, &mut opencode).await;
    opencode.stop().await;
    result
}

async fn serve(config: Config, client: Client, opencode: &mut ManagedServer) -> Result<()> {
    let shutdown_timeout = Duration::from_secs(config.server.shutdown_timeout_secs);
    let shutdown = CancellationToken::new();
    let service = Arc::new(TaskService::new(config, client, shutdown.clone()).await?);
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
        () = opencode.exited() => Err(anyhow::anyhow!("OpenCode exited; see opencode.log in the data directory")),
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
