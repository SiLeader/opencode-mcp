use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};
use uuid::Uuid;

use crate::{
    config::VerificationStep,
    domain::task::Mode,
    error::{Error, Result},
};

pub enum Sandbox {
    Adapter(PathBuf),
    /// Runs verification directly as the current user.
    Direct,
}

const EXCERPT: usize = 4096;

/// Kills a verification step's whole process group, including when its future is dropped.
struct ProcessGroup(Option<rustix::process::Pid>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

async fn read_tail(mut stream: impl tokio::io::AsyncRead + Unpin) -> String {
    let mut tail = Vec::new();
    let mut buffer = [0; 8192];
    while let Ok(count @ 1..) = stream.read(&mut buffer).await {
        tail.extend_from_slice(&buffer[..count]);
        let excess = tail.len().saturating_sub(EXCERPT);
        tail.drain(..excess);
    }
    String::from_utf8_lossy(&tail).into_owned()
}

pub fn tail(text: &str, limit: usize) -> &str {
    &text[text.ceil_char_boundary(text.len().saturating_sub(limit))..]
}

#[derive(Deserialize)]
pub struct Capabilities {
    protocol: u32,
    #[serde(default = "default_capacity")]
    pub max_concurrent_tasks: u32,
    #[serde(default)]
    pub resume: bool,
}

const fn default_capacity() -> u32 {
    1
}

#[derive(Serialize)]
struct Assignment<'a> {
    task_id: Uuid,
    worktree: &'a Path,
    git_common: &'a Path,
    mode: Mode,
}

#[derive(Deserialize)]
struct Attestation {
    task_id: Uuid,
    worktree: PathBuf,
    git_common: PathBuf,
    worktree_read_only: bool,
    git_common_read_only: bool,
    workspace_only: bool,
    network_local_only: bool,
    worker_credentials_isolated: bool,
    project_config_disabled: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StepResult {
    pub status: StepStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    #[serde(default)]
    pub stdout_excerpt: String,
    #[serde(default)]
    pub stderr_excerpt: String,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Passed,
    Failed,
    TimedOut,
    Skipped,
    Error,
}

impl Sandbox {
    pub fn new(executable: &Path) -> anyhow::Result<Self> {
        let canonical = executable
            .canonicalize()
            .context("cannot resolve isolation adapter")?;
        let metadata = canonical
            .metadata()
            .context("cannot inspect isolation adapter")?;
        ensure!(
            metadata.is_file()
                && metadata.mode() & 0o022 == 0
                && metadata.mode() & 0o111 != 0
                && [0, rustix::process::geteuid().as_raw()].contains(&metadata.uid()),
            "untrusted isolation adapter executable",
        );
        Ok(Self::Adapter(canonical))
    }

    pub const fn direct() -> Self {
        Self::Direct
    }

    async fn verify_directly(step: &VerificationStep, worktree: &Path) -> Result<StepResult> {
        let started = Instant::now();
        let spawned = Command::new(&step.program)
            .args(&step.args)
            .current_dir(worktree)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                return Ok(StepResult {
                    status: StepStatus::Error,
                    exit_code: None,
                    duration_ms: 0,
                    stdout_excerpt: String::new(),
                    stderr_excerpt: format!("cannot start {}: {error}", step.program),
                });
            }
        };
        let group = ProcessGroup(
            child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(rustix::process::Pid::from_raw),
        );
        let stdout = tokio::spawn(read_tail(child.stdout.take().ok_or_else(Error::internal)?));
        let stderr = tokio::spawn(read_tail(child.stderr.take().ok_or_else(Error::internal)?));
        let exit = timeout(step.timeout(), child.wait()).await;
        // Background children would otherwise keep running and hold the pipes open.
        drop(group);
        let (status, exit_code) = match exit {
            Ok(Ok(exit)) if exit.success() => (StepStatus::Passed, exit.code()),
            Ok(Ok(exit)) => (StepStatus::Failed, exit.code()),
            Ok(Err(_)) => (StepStatus::Error, None),
            Err(_) => (StepStatus::TimedOut, None),
        };
        let collect = async |reader| {
            timeout(Duration::from_secs(2), reader)
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .unwrap_or_default()
        };
        Ok(StepResult {
            status,
            exit_code,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            stdout_excerpt: collect(stdout).await,
            stderr_excerpt: collect(stderr).await,
        })
    }

    pub async fn probe(&self) -> Result<Capabilities> {
        if matches!(self, Self::Direct) {
            return Ok(Capabilities {
                protocol: 1,
                max_concurrent_tasks: u32::MAX,
                // OpenCode ends with this server, so a running prompt never survives it.
                resume: false,
            });
        }
        let result: Capabilities = self.call("probe", &(), Duration::from_secs(10)).await?;
        if result.protocol != 1 || result.max_concurrent_tasks == 0 {
            return Err(Error::new(
                "PERMISSION_DENIED",
                "Isolation adapter handshake failed",
            ));
        }
        Ok(result)
    }

    pub async fn assign(&self, id: Uuid, worktree: &Path, common: &Path, mode: Mode) -> Result<()> {
        self.attest("assign", id, worktree, common, mode).await
    }

    pub async fn resume(&self, id: Uuid, worktree: &Path, common: &Path, mode: Mode) -> Result<()> {
        self.attest("resume", id, worktree, common, mode).await
    }

    async fn attest(
        &self,
        operation: &str,
        id: Uuid,
        worktree: &Path,
        common: &Path,
        mode: Mode,
    ) -> Result<()> {
        if matches!(self, Self::Direct) {
            return Ok(());
        }
        let request = Assignment {
            task_id: id,
            worktree,
            git_common: common,
            mode,
        };
        let response: Attestation = self
            .call(operation, &request, Duration::from_secs(30))
            .await?;
        if response.task_id != id
            || response.worktree != worktree
            || response.git_common != common
            || !response.git_common_read_only
            || !response.workspace_only
            || !response.network_local_only
            || !response.worker_credentials_isolated
            || !response.project_config_disabled
            || response.worktree_read_only != (mode == Mode::ReadOnly)
        {
            return Err(Error::new(
                "PERMISSION_DENIED",
                "Isolation assignment does not meet policy",
            ));
        }
        Ok(())
    }

    pub async fn verify(
        &self,
        id: Uuid,
        step: &VerificationStep,
        worktree: &Path,
    ) -> Result<StepResult> {
        if matches!(self, Self::Direct) {
            return Self::verify_directly(step, worktree).await;
        }
        let request = serde_json::json!({
            "task_id": id, "program": step.program, "args": step.args,
            "timeout_secs": step.timeout_secs,
        });
        let mut result: StepResult = self
            .call(
                "verify",
                &request,
                step.timeout().saturating_add(Duration::from_secs(5)),
            )
            .await?;
        if result.status == StepStatus::Passed && result.exit_code != Some(0) {
            return Err(Error::new(
                "VERIFICATION_FAILED",
                "Verification adapter returned an invalid exit status",
            ));
        }
        for excerpt in [&mut result.stdout_excerpt, &mut result.stderr_excerpt] {
            *excerpt = tail(excerpt, EXCERPT).to_owned();
        }
        Ok(result)
    }

    pub async fn quiesce(&self, id: Uuid) -> Result<()> {
        self.stop_execution(id, false).await
    }

    pub async fn prepare_verification(&self, id: Uuid) -> Result<()> {
        self.stop_execution(id, true).await
    }

    async fn stop_execution(&self, id: Uuid, allow_verification: bool) -> Result<()> {
        if matches!(self, Self::Direct) {
            return Ok(());
        }
        let result: serde_json::Value = self
            .call(
                "quiesce",
                &serde_json::json!({ "task_id": id, "allow_verification": allow_verification }),
                Duration::from_secs(25),
            )
            .await?;
        if result.get("quiescent").and_then(serde_json::Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err(Error::new(
                "PERMISSION_DENIED",
                "Execution stop could not be confirmed",
            ))
        }
    }

    async fn call<I: Serialize, O: serde::de::DeserializeOwned>(
        &self,
        verb: &str,
        input: &I,
        limit: Duration,
    ) -> Result<O> {
        let Self::Adapter(executable) = self else {
            return Err(Error::internal());
        };
        let payload = serde_json::to_vec(input).map_err(|_| Error::internal())?;
        let error = || Error::new("PERMISSION_DENIED", "Isolation adapter request failed");
        let mut child = Command::new(executable)
            .arg(verb)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| error())?;
        let mut stdin = child.stdin.take().ok_or_else(error)?;
        let stdout = child.stdout.take().ok_or_else(error)?;
        let output = timeout(limit, async {
            stdin.write_all(&payload).await?;
            drop(stdin);
            let mut buffer = Vec::new();
            stdout.take(65537).read_to_end(&mut buffer).await?;
            let status = child.wait().await?;
            Ok::<_, std::io::Error>((status, buffer))
        })
        .await
        .map_err(|_| error())?
        .map_err(|_| error())?;
        if !output.0.success() || output.1.len() > 65536 {
            return Err(error());
        }
        serde_json::from_slice(&output.1).map_err(|_| error())
    }
}
