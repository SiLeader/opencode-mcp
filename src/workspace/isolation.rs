use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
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

pub struct Sandbox(PathBuf);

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
        Ok(Self(canonical))
    }

    pub async fn probe(&self) -> Result<Capabilities> {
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

    pub async fn verify(&self, id: Uuid, step: &VerificationStep) -> Result<StepResult> {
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
            excerpt.truncate(excerpt.floor_char_boundary(excerpt.len().min(4096)));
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
        let payload = serde_json::to_vec(input).map_err(|_| Error::internal())?;
        let error = || Error::new("PERMISSION_DENIED", "Isolation adapter request failed");
        let mut child = Command::new(&self.0)
            .arg(verb)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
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
