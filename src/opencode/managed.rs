use std::{
    fs::OpenOptions,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use reqwest::Url;
use tokio::{
    process::{Child, ChildStdin, Command},
    time::{Instant, sleep, timeout},
};
use uuid::Uuid;

use super::Client;

/// Runs OpenCode in its own process group. The group ends when this process closes the
/// pipe (including when it is killed), and the supervisor ends when OpenCode exits.
const SUPERVISE: &str = r#"
exec 3<&0
{ "$@" </dev/null 3<&-; echo "opencode exited with status $?" >&2; kill -KILL 0; } &
trap '' TERM
read -r _ <&3
kill -TERM 0
sleep 2
kill -KILL 0
"#;

pub struct ManagedServer {
    binary: String,
    data_dir: PathBuf,
    password: String,
    process: Process,
}

struct Process {
    child: Child,
    lifeline: Option<ChildStdin>,
}

impl Process {
    async fn stop(&mut self) {
        drop(self.lifeline.take());
        let _ = timeout(Duration::from_secs(5), self.child.wait()).await;
    }
}

async fn launch(binary: &str, data_dir: &Path, password: &str) -> Result<(Process, Client, Url)> {
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .context("cannot select a local port for OpenCode")?
        .port();
    let log_path = data_dir.join("opencode.log");
    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&log_path)
        .context("cannot open the OpenCode log")?;
    let mut child = Command::new("/bin/sh")
        .args(["-c", SUPERVISE, "opencode-supervisor", binary])
        .args(["serve", "--hostname", "127.0.0.1", "--port"])
        .arg(port.to_string())
        .current_dir(data_dir)
        .env("OPENCODE_SERVER_PASSWORD", password)
        // Prevents this MCP server from starting inside the worker.
        .env("LOCAL_DELEGATION_WORKER", "1")
        .stdin(Stdio::piped())
        .stdout(log.try_clone().context("cannot open the OpenCode log")?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("cannot start OpenCode")?;
    let lifeline = child.stdin.take();
    let mut process = Process { child, lifeline };
    let base: Url = format!("http://127.0.0.1:{port}").parse()?;
    let client = Client::new(base.clone(), password.to_owned().into())?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if process.child.try_wait()?.is_some() {
            bail!(
                "OpenCode ({binary}) exited during startup; see {}",
                log_path.display()
            );
        }
        match client.check_operations().await {
            Ok(()) => return Ok((process, client, base)),
            Err(error) if error.code != "OPENCODE_UNAVAILABLE" => {
                process.stop().await;
                bail!(
                    "OpenCode ({binary}) does not provide the V2 API: {error}; see {}",
                    log_path.display()
                );
            }
            Err(_) if Instant::now() >= deadline => {
                process.stop().await;
                bail!("OpenCode did not become ready; see {}", log_path.display());
            }
            Err(_) => sleep(Duration::from_millis(100)).await,
        }
    }
}

impl ManagedServer {
    pub async fn start(binary: &str, data_dir: &Path) -> Result<(Self, Client)> {
        let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        // Keep only this run's log, including any restarts.
        match std::fs::remove_file(data_dir.join("opencode.log")) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).context("cannot reset the OpenCode log");
            }
            _ => {}
        }
        let (process, client, _) = launch(binary, data_dir, &password).await?;
        let server = Self {
            binary: binary.to_owned(),
            data_dir: data_dir.to_owned(),
            password,
            process,
        };
        Ok((server, client))
    }

    /// Replace an exited OpenCode, keeping its log.
    pub async fn restart(&mut self, client: &Client) -> Result<()> {
        let (process, _, base) = launch(&self.binary, &self.data_dir, &self.password).await?;
        self.process = process;
        client.set_base(base);
        Ok(())
    }

    pub async fn exited(&mut self) {
        let _ = self.process.child.wait().await;
    }

    pub async fn stop(&mut self) {
        self.process.stop().await;
    }
}
