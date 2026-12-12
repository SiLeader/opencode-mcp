use std::{path::PathBuf, time::Duration};

use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Mutex, Notify},
    time::{Instant, sleep},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    artifact::{Artifacts, DiffPage, PageQuery},
    config::Config,
    domain::task::{Mode, State, Task, TaskSpec},
    error::{Error, Result},
    opencode::Client,
    persistence::{Revision, Store},
    workspace::{git, isolation::Sandbox, scope::Scope},
};

pub struct TaskService {
    pub(crate) config: Config,
    pub(crate) store: Store,
    pub(crate) agent: Client,
    pub(crate) sandbox: Sandbox,
    pub(crate) resume_supported: bool,
    pub(crate) artifacts: Artifacts,
    pub(crate) worktrees: PathBuf,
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
        sandbox: Sandbox,
        stopping: CancellationToken,
    ) -> anyhow::Result<Self> {
        let capabilities = sandbox.probe().await?;
        anyhow::ensure!(
            config.server.max_concurrent_tasks <= capabilities.max_concurrent_tasks,
            "configured task concurrency exceeds isolation adapter capacity"
        );
        agent.check_contract().await?;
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
            config,
            store,
            agent,
            sandbox,
            resume_supported: capabilities.resume,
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
        if !(1..=200).contains(&spec.title.chars().count())
            || !(1..=32768).contains(&spec.instruction.len())
            || !(30..=3600).contains(&spec.timeout_secs)
            || !(1..=5).contains(&spec.max_attempts)
            || (spec.mode == Mode::Edit && spec.allowed_files.is_empty())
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
        spec.base_commit = git::baseline(&project.root, &spec.base_commit).await?;
        self.check_accepting()?;
        let task = self
            .store
            .enqueue(id, &replay_key, spec, self.config.server.max_queued_tasks)
            .await?;
        self.changed.notify_one();
        Ok(accepted(&task))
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
        let result_available = match self.store.result(id, None).await {
            Ok(_) => true,
            Err(error) if error.code == "NOT_READY" => false,
            Err(error) => return Err(error),
        };
        let phase = match task.state {
            State::Running => "implementing",
            _ => task.state.as_str(),
        };
        Ok(json!({
            "task_id": id, "state": task.state, "revision": task.revision, "attempt": task.attempt,
            "phase": phase, "elapsed_secs": elapsed, "poll_after_ms": 3000,
            "result_available": result_available,
        }))
    }

    pub async fn result(&self, id: Uuid, attempt: Option<u32>) -> Result<Value> {
        if attempt == Some(0) {
            return Err(Error::invalid("Invalid attempt"));
        }
        self.store.result(id, attempt).await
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

fn accepted(task: &Task) -> Value {
    json!({
        "task_id": task.task_id, "state": task.state, "attempt": task.attempt,
        "base_commit": task.spec.base_commit, "model": task.spec.model, "poll_after_ms": 3000,
    })
}
