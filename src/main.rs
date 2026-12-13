use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use clap::Parser;
use local_agent_mcp::{
    application::TaskService,
    config::Config,
    mcp::DelegationServer,
    opencode::{Client, ManagedServer},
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
    if config.lightweight() {
        let _instance_lock = config.lock_instance()?;
        let (mut opencode, client) =
            ManagedServer::start(&config.opencode.binary, &config.server.data_dir).await?;
        let result = serve(config, client, Sandbox::direct(), Some(&mut opencode)).await;
        opencode.stop().await;
        return result;
    }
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
    serve(config, client, sandbox, None).await
}

async fn serve(
    config: Config,
    client: Client,
    sandbox: Sandbox,
    opencode: Option<&mut ManagedServer>,
) -> Result<()> {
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
        () = async {
            match opencode {
                Some(server) => server.exited().await,
                None => std::future::pending().await,
            }
        } => Err(anyhow::anyhow!("OpenCode exited; see opencode.log in the data directory")),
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
