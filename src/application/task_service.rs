use std::{path::PathBuf, time::Duration};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Mutex, Notify, watch},
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    artifact::{Artifacts, DiffPage, PageQuery},
    config::Config,
    domain::task::{MAX_TIMEOUT_SECS, Mode, State, Task, TaskSpec},
    error::{Error, Result},
    opencode::{Client, ManagedServer},
    persistence::{Revision, Store},
    workspace::{git, scope::Scope, verification::tail},
};

/// Whether OpenCode runs, and how many times it has exited.
#[derive(Clone, Copy)]
pub(crate) struct Health {
    pub up: bool,
    pub exits: u64,
}

pub struct TaskService {
    pub(crate) config: Config,
    pub(crate) store: Store,
    pub(crate) agent: Client,
    pub(crate) health: watch::Sender<Health>,
    pub(crate) artifacts: Artifacts,
    pub(crate) worktrees: PathBuf,
    pub(crate) excludes: Option<PathBuf>,
    pub(crate) changed: Notify,
    pub(crate) cleaning: Mutex<()>,
    pub(crate) stopping: CancellationToken,
}

pub fn fingerprint<T: Serialize>(value: &T) -> Result<String> {
    let bytes = serde_json::to_vec(value).map_err(|_| Error::invalid("Invalid task input"))?;
    if bytes.len() > 65_536 {
        return Err(Error::invalid("Task input exceeds 64 KiB"));
    }
    Ok(hex::encode(Sha256::digest(bytes)))
}

impl TaskService {
    pub async fn new(
        config: Config,
        agent: Client,
        stopping: CancellationToken,
    ) -> anyhow::Result<Self> {
        let store = Store::open(&config.server.data_dir.join("tasks.sqlite")).await?;
        let worktrees = config.server.data_dir.join("worktrees");
        tokio::fs::create_dir_all(&worktrees).await?;
        let artifacts = Artifacts::new(&config.server.data_dir);
        for (id, attempt) in artifacts.saved_snapshots().await? {
            if !store.has_saved_snapshot(id, attempt).await? {
                tracing::warn!(task_id = %id, attempt, "Snapshot has no committed artifact record");
            }
        }
        Ok(Self {
            excludes: git::user_excludes().await,
            config,
            store,
            agent,
            health: watch::Sender::new(Health { up: true, exits: 0 }),
            artifacts,
            worktrees,
            changed: Notify::new(),
            cleaning: Mutex::new(()),
            stopping,
        })
    }

    pub async fn enqueue(&self, id: Uuid, mut spec: TaskSpec) -> Result<Value> {
        self.check_accepting()?;
        let project = self
            .config
            .projects
            .get(&spec.project_id)
            .ok_or_else(|| Error::new("PROJECT_NOT_FOUND", "Project is not registered"))?;
        if spec.model.is_empty() {
            spec.model.clone_from(&project.default_model);
        }
        if !self.config.models.contains_key(&spec.model) {
            return Err(Error::new("MODEL_NOT_ALLOWED", "Model is not registered"));
        }
        if spec.verification_profile.is_empty() {
            spec.verification_profile
                .clone_from(&project.verification_profile);
        }
        if !self
            .config
            .verification_profiles
            .contains_key(&spec.verification_profile)
        {
            return Err(Error::invalid("Verification profile is not registered"));
        }
        if spec.mode == Mode::Edit && spec.allowed_files.is_empty() {
            spec.allowed_files.push("**".into());
        }
        if !(1..=200).contains(&spec.title.chars().count())
            || !(1..=32768).contains(&spec.instruction.len())
            || !(30..=MAX_TIMEOUT_SECS).contains(&spec.timeout_secs)
            || !(1..=5).contains(&spec.max_attempts)
        {
            return Err(Error::invalid("Task input is out of range"));
        }
        validate_items(&spec.constraints, false)?;
        validate_items(&spec.acceptance_criteria, true)?;
        Scope::new(&spec.allowed_files)?;
        if spec.base_commit != "HEAD" {
            spec.base_commit.make_ascii_lowercase();
        }
        let replay_key = fingerprint(&("delegate", &spec))?;
        if let Some(task) = self.store.replay(id, &replay_key).await? {
            return Ok(accepted(&task));
        }
        let (base_commit, dirty) =
            git::baseline(&project.root, &spec.base_commit, self.excludes.as_deref()).await?;
        spec.base_commit = base_commit;
        self.check_accepting()?;
        let task = self
            .store
            .enqueue(id, &replay_key, spec, self.config.server.max_queued_tasks)
            .await?;
        self.changed.notify_one();
        let mut accepted = accepted(&task);
        if dirty {
            accepted["warning"] = json!(
                "The project has uncommitted changes. The worker starts from base_commit and does not see them."
            );
        }
        Ok(accepted)
    }

    /// Keep OpenCode running. Tasks that were using it are interrupted.
    pub async fn supervise(&self, opencode: &mut ManagedServer) {
        loop {
            opencode.exited().await;
            tracing::warn!("OpenCode exited and will be restarted; see opencode.log");
            self.health.send_modify(|health| {
                health.up = false;
                health.exits += 1;
            });
            let mut delay = Duration::from_secs(1);
            while let Err(error) = opencode.restart(&self.agent).await {
                tracing::warn!("OpenCode could not be restarted: {error:#}");
                sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
            self.health.send_modify(|health| health.up = true);
            self.changed.notify_one();
        }
    }

    /// Confirm that nothing still runs for this task.
    pub(super) async fn quiesce(&self, task: &Task) -> Result<()> {
        let interrupt = async {
            loop {
                // An exited OpenCode takes its process group with it.
                if !self.health.borrow().up {
                    return Ok(());
                }
                match self.agent.interrupt(&task.session_id).await {
                    Ok(_) => return Ok(()),
                    Err(error) if error.code == "OPENCODE_NOT_FOUND" => return Ok(()),
                    Err(error) if error.code == "OPENCODE_UNAVAILABLE" => {
                        sleep(Duration::from_millis(200)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        timeout(Duration::from_secs(10), interrupt)
            .await
            .unwrap_or_else(|_| {
                Err(Error::new(
                    "OPENCODE_UNAVAILABLE",
                    "Execution stop could not be confirmed",
                ))
            })
    }

    pub async fn status(&self, id: Uuid, wait_secs: u64, revision: Option<i64>) -> Result<Value> {
        if wait_secs > 30 || revision.is_some_and(|value| value < 1) {
            return Err(Error::invalid("Invalid wait or revision"));
        }
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        let initial = self.store.get(id).await?;
        let known = revision.unwrap_or(initial.revision);
        let mut task = initial;
        while task.revision == known && Instant::now() < deadline {
            tokio::select! {
                () = self.stopping.cancelled() => break,
                () = sleep(Duration::from_millis(200).min(deadline.saturating_duration_since(Instant::now()))) => {}
            }
            task = self.store.get(id).await?;
        }
        let elapsed = task
            .enqueued_at
            .parse::<jiff::Timestamp>()
            .map_err(|_| Error::internal())?;
        let elapsed = jiff::Timestamp::now()
            .duration_since(elapsed)
            .as_secs()
            .max(0);
        let result_available = match self.store.result(id, Some(task.attempt)).await {
            Ok(_) => true,
            Err(error) if error.code == "NOT_READY" => false,
            Err(error) => return Err(error),
        };
        let phase = match task.state {
            State::Running => "implementing",
            _ => task.state.as_str(),
        };
        let mut status = json!({
            "task_id": id, "state": task.state, "revision": task.revision, "attempt": task.attempt,
            "phase": phase, "elapsed_secs": elapsed, "poll_after_ms": 3000,
            "result_available": result_available,
        });
        if task.state == State::Queued && !self.health.borrow().up {
            status["warning"] = json!(
                "OpenCode is not running and is being restarted. If this persists, see opencode.log in the server's data directory."
            );
        }
        Ok(status)
    }

    pub async fn result(&self, id: Uuid, attempt: Option<u32>) -> Result<Value> {
        if attempt == Some(0) {
            return Err(Error::invalid("Invalid attempt"));
        }
        let mut result = self.store.result(id, attempt).await?;
        let number = result["attempt"]
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .ok_or_else(Error::internal)?;
        if result["diff"]["available"] == json!(true) {
            result["patch_path"] = json!(self.artifacts.patch_path(id, number));
        }
        let worktree = self.worktrees.join(id.to_string());
        if tokio::fs::try_exists(&worktree).await.unwrap_or(false) {
            result["worktree_path"] = json!(worktree);
        }
        let failed = self.store.failed_verification(id, number).await?;
        add_output(&mut result, &failed, self.config.server.result_max_bytes);
        Ok(result)
    }

    pub async fn diff(&self, query: PageQuery) -> Result<DiffPage> {
        if !(1024..=32768).contains(&query.max_bytes) || query.attempt == 0 {
            return Err(Error::invalid("Invalid diff page arguments"));
        }
        if let Some(path) = &query.path {
            crate::workspace::scope::validate_path(path)?;
        }
        let sha = self
            .store
            .artifact_hash(query.task, query.attempt, query.comparison.filename())
            .await?;
        self.artifacts.page(query, &sha).await
    }

    pub async fn revise(
        &self,
        request: Uuid,
        task: Uuid,
        expected: u32,
        feedback: String,
        criteria: Vec<String>,
    ) -> Result<Value> {
        self.check_accepting()?;
        if feedback.is_empty() || feedback.len() > 32_768 || expected == 0 {
            return Err(Error::invalid("Invalid revision arguments"));
        }
        validate_items(&criteria, false)?;
        let key = fingerprint(&("revise", task, expected, &feedback, &criteria))?;
        let task = self
            .store
            .revise(
                Revision {
                    request_id: request,
                    fingerprint: &key,
                    task_id: task,
                    expected,
                    feedback: &feedback,
                    criteria: &criteria,
                },
                self.config.server.max_queued_tasks,
            )
            .await?;
        self.changed.notify_one();
        Ok(accepted(&task))
    }

    pub async fn cancel(&self, id: Uuid, reason: Option<&str>) -> Result<Value> {
        if reason.is_some_and(|value| value.len() > 1024) {
            return Err(Error::invalid("Cancellation reason exceeds 1024 bytes"));
        }
        let task = self.store.cancel_with_reason(id, reason).await?;
        Ok(
            json!({"task_id": id, "state": task.state, "revision": task.revision, "attempt": task.attempt}),
        )
    }

    fn check_accepting(&self) -> Result<()> {
        if self.stopping.is_cancelled() {
            return Err(Error::new("CONFLICT", "Service is stopping"));
        }
        Ok(())
    }
}

fn validate_items(values: &[String], required: bool) -> Result<()> {
    if values.len() > 32
        || (required && values.is_empty())
        || values
            .iter()
            .any(|value| value.is_empty() || value.len() > 2048)
    {
        return Err(Error::invalid(
            "Invalid number or length of task requirements",
        ));
    }
    Ok(())
}

/// Attach the end of each failed check's output, sized to fit the response limit.
fn add_output(result: &mut Value, failed: &[Value], limit: usize) {
    let mut excerpt = 4096;
    while !failed.is_empty() && excerpt >= 128 {
        let outputs: Vec<_> = failed
            .iter()
            .map(|step| {
                let text = |field: &str| tail(step[field].as_str().unwrap_or_default(), excerpt);
                json!({"name": step["name"], "stdout_tail": text("stdout_excerpt"),
                    "stderr_tail": text("stderr_excerpt")})
            })
            .collect();
        result["failed_check_output"] = json!(outputs);
        if result.to_string().len() <= limit {
            return;
        }
        excerpt /= 2;
    }
    if let Some(fields) = result.as_object_mut() {
        fields.remove("failed_check_output");
    }
}

fn accepted(task: &Task) -> Value {
    json!({
        "task_id": task.task_id, "state": task.state, "attempt": task.attempt,
        "base_commit": task.spec.base_commit, "model": task.spec.model, "poll_after_ms": 3000,
    })
}
