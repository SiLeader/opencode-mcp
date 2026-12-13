use std::{
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use serde::Serialize;
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::{
    config::VerificationStep,
    error::{Error, Result},
};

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

#[derive(Serialize)]
pub struct StepResult {
    pub status: StepStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub stdout_excerpt: String,
    pub stderr_excerpt: String,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Passed,
    Failed,
    TimedOut,
    Error,
}

/// Runs a check directly as the current user.
pub async fn verify(step: &VerificationStep, worktree: &Path) -> Result<StepResult> {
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
