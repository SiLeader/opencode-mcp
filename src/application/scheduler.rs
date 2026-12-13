use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use tokio::{task::JoinSet, time::sleep};
use uuid::Uuid;

use crate::{
    artifact::{Change, Comparison, Patch},
    domain::task::{Mode, State, Task},
    error::{Error, Result},
    opencode::{Completion, ModelRef, PermissionRule, SessionSpec},
    persistence::{Attempt, CompletedArtifact},
    workspace::{git, isolation::StepStatus, scope::Scope},
};

use super::TaskService;

enum Stop {
    Cancelled,
    TimedOut,
    Shutdown,
    Recovery,
    Failed(Error),
}

impl TaskService {
    pub async fn run(self: Arc<Self>) -> Result<()> {
        for task in self.store.interrupted().await? {
            self.quiesce(&task).await?;
            self.store.confirm_interrupted_stop(&task).await?;
        }
        let mut jobs = JoinSet::new();
        for task in self.store.active().await? {
            let service = Arc::clone(&self);
            jobs.spawn(async move { service.run_task(task, true).await });
        }
        let mut failure = None;
        let mut maintenance = tokio::time::interval(Duration::from_secs(60));
        loop {
            while let Some(result) = jobs.try_join_next() {
                if let Err(error) = result.unwrap_or_else(|_| Err(Error::internal())) {
                    failure.get_or_insert(error);
                }
            }
            if self.stopping.is_cancelled() || failure.is_some() {
                break;
            }
            let capacity = jobs.len() < self.config.server.max_concurrent_tasks as usize;
            // Once a claim starts, always observe its result and start its owner.
            match self
                .store
                .dequeue_matching(self.config.server.max_queue_wait_secs, |task, active| {
                    capacity && self.eligible(task, active)
                })
                .await
            {
                Ok(Some(task)) => {
                    let service = Arc::clone(&self);
                    jobs.spawn(async move { service.run_task(task, false).await });
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
            tokio::select! {
                biased;
                () = self.stopping.cancelled() => break,
                Some(result) = jobs.join_next(), if !jobs.is_empty() => {
                    if let Err(error) = result.unwrap_or_else(|_| Err(Error::internal())) {
                        failure = Some(error);
                        break;
                    }
                },
                _ = maintenance.tick() => {
                    if let Err(error) = self.expire_artifacts().await {
                        tracing::warn!(%error, "Artifact expiration will retry");
                    }
                },
                () = self.changed.notified() => {},
                () = sleep(Duration::from_millis(500)) => {},
            }
        }
        self.stopping.cancel();
        while let Some(result) = jobs.join_next().await {
            if let Err(error) = result.unwrap_or_else(|_| Err(Error::internal())) {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn eligible(&self, task: &Task, active: &[Task]) -> bool {
        self.config
            .models
            .get(&task.spec.model)
            .is_none_or(|model| {
                active
                    .iter()
                    .filter(|other| other.spec.model == task.spec.model)
                    .count()
                    < model.max_concurrent_tasks as usize
            })
            && self
                .config
                .projects
                .get(&task.spec.project_id)
                .is_none_or(|project| {
                    active
                        .iter()
                        .filter(|other| other.spec.project_id == task.spec.project_id)
                        .count()
                        < project.max_concurrent_tasks as usize
                })
    }

    async fn run_task(&self, task: Task, recovering: bool) -> Result<()> {
        if recovering && (!self.resume_supported || task.state != State::Running) {
            return self.stop(&task, Stop::Recovery).await;
        }
        let elapsed = jiff::Timestamp::now()
            .duration_since(self.store.attempt_started_at(&task).await?)
            .as_secs()
            .max(0) as u64;
        let remaining = Duration::from_secs(task.spec.timeout_secs.saturating_sub(elapsed));
        let stop = tokio::select! {
            biased;
            () = self.stopping.cancelled() => Some(Stop::Shutdown),
            () = sleep(remaining) => Some(Stop::TimedOut),
            cancelled = self.await_cancel(task.task_id) => {
                Some(cancelled.err().map_or(Stop::Cancelled, Stop::Failed))
            },
            result = self.execute(&task, recovering) => result.err().map(|error| {
                if error.code == "RECOVERY_UNCERTAIN" { Stop::Recovery } else { Stop::Failed(error) }
            }),
        };
        if let Some(stop) = stop {
            if let Stop::Failed(error) = &stop {
                tracing::warn!(task_id = %task.task_id, attempt = task.attempt, %error, "Attempt failed");
            }
            self.stop(&task, stop).await?;
        }
        Ok(())
    }

    async fn await_cancel(&self, id: Uuid) -> Result<()> {
        loop {
            if self.store.get(id).await?.state == State::Cancelling {
                return Ok(());
            }
            sleep(Duration::from_millis(200)).await;
        }
    }

    async fn stop(&self, task: &Task, stop: Stop) -> Result<()> {
        let mut current = self.store.get(task.task_id).await?;
        if !current.state.active() || current.attempt != task.attempt {
            return Ok(());
        }
        if current.state != State::Cancelling && !matches!(stop, Stop::Failed(_) | Stop::Recovery) {
            current = self.store.cancel(task.task_id).await?;
        }
        let session = async {
            // Without a sandbox, the interruption below is the stop itself and must be confirmed.
            if !self.config.lightweight()
                && matches!(current.state, State::Running | State::Cancelling)
            {
                let _ = self.agent.interrupt(&task.session_id).await;
            }
        };
        let (_, isolated) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(4), session),
            self.quiesce(task),
        );
        let current = self.store.get(task.task_id).await?;
        if isolated.is_err() {
            self.store.change(&current, State::Interrupted).await?;
            if self.config.lightweight() {
                tracing::warn!(task_id = %task.task_id, "OpenCode did not confirm that the task stopped");
                return Ok(());
            }
            return Err(Error::new(
                "PERMISSION_DENIED",
                "A previous execution could not be stopped",
            ));
        }
        let reason = match &stop {
            Stop::Failed(error) => error.code,
            Stop::Cancelled => "CANCELLED",
            Stop::TimedOut => "TIMEOUT",
            Stop::Shutdown | Stop::Recovery => "INTERRUPTED",
        };
        let restored = current.state == State::Verifying
            && reason == "SCOPE_VIOLATION"
            && self.restore_rejected_attempt(&current).await.is_ok();
        let (artifacts, changes) = if restored {
            (Vec::new(), Vec::new())
        } else {
            self.preserve(&current).await.unwrap_or_else(|error| {
                tracing::warn!(task_id = %task.task_id, %error, "Partial changes were not preserved");
                (Vec::new(), Vec::new())
            })
        };
        let diff = artifacts.first().map_or_else(
            || json!({"available": false}),
            |artifact| json!({"bytes": artifact.bytes, "sha256": artifact.sha256, "available": true}),
        );
        let failure = match &stop {
            Stop::Failed(error) => json!({"code": error.code, "message": error.message}),
            _ => Value::Null,
        };
        let mut current = current;
        loop {
            let (state, reason) = match (&stop, current.state) {
                (Stop::Recovery, _) | (Stop::Shutdown, State::Cancelling) => {
                    (State::Interrupted, "INTERRUPTED")
                }
                (Stop::TimedOut, State::Cancelling) => (State::TimedOut, "TIMEOUT"),
                (_, State::Cancelling) => (State::Cancelled, "CANCELLED"),
                _ if restored => (State::NeedsRevision, reason),
                _ => (State::Failed, reason),
            };
            let result = json!({
                "task_id": current.task_id, "attempt": current.attempt, "state_at_completion": state,
                "summary": "", "changed_files": changes, "verification": [], "scope_check": if reason == "SCOPE_VIOLATION" { "failed" } else { "unavailable" },
                "unresolved": [reason], "error": failure, "diff": diff,
                "usage": {"local_input_tokens": null, "local_output_tokens": null}, "truncated": false,
            });
            let result = cap_result(result, self.config.server.result_max_bytes)?;
            match self
                .store
                .finish(&current, state, &result, &artifacts, &[])
                .await
            {
                Err(error) if error.code == "CONFLICT" && current.state != State::Cancelling => {
                    let updated = self.store.get(current.task_id).await?;
                    if updated.attempt != current.attempt || updated.state != State::Cancelling {
                        return Err(error);
                    }
                    current = updated;
                }
                result => return result,
            }
        }
    }

    /// Save what a stopped attempt left behind, so that it can be reviewed and cleaned up.
    async fn preserve(&self, task: &Task) -> Result<(Vec<CompletedArtifact>, Vec<Change>)> {
        let path = self.worktrees.join(task.task_id.to_string());
        if !tokio::fs::try_exists(path)
            .await
            .map_err(|_| Error::internal())?
        {
            return Ok((Vec::new(), Vec::new()));
        }
        let project = self
            .config
            .projects
            .get(&task.spec.project_id)
            .ok_or_else(Error::internal)?;
        let base = &task.spec.base_commit;
        let worktree = git::open(&project.root, &self.worktrees, task.task_id, base, true).await?;
        let (snapshot, _) = self.snapshot(&worktree, task).await?;
        let patch = Patch::new(
            worktree
                .diff(
                    base,
                    &snapshot.tree,
                    None,
                    self.config.server.artifact_max_bytes,
                )
                .await?,
            &worktree.names(base, &snapshot.tree).await?,
        )?;
        let changes = patch.changes();
        let metadata = vec![patch.metadata(Comparison::Baseline)];
        self.artifacts
            .save(
                task.task_id,
                task.attempt,
                snapshot.tree,
                vec![(Comparison::Baseline, patch)],
            )
            .await?;
        Ok((metadata, changes))
    }

    /// Permitted changes and, in lightweight mode, the other changed paths. A sandboxed
    /// worker must not have made any others, so there they are an error.
    pub(super) async fn snapshot(
        &self,
        worktree: &git::Worktree,
        task: &Task,
    ) -> Result<(git::Snapshot, Vec<String>)> {
        let scope = Scope::new(&task.spec.allowed_files)?;
        let base = &task.spec.base_commit;
        let private = &self.config.server.data_dir;
        if self.config.lightweight() {
            let excludes = self.excludes.as_deref();
            return worktree
                .snapshot_in_scope(base, &scope, task.spec.mode, excludes, private)
                .await;
        }
        let snapshot = worktree
            .snapshot(base, &scope, task.spec.mode, private)
            .await?;
        Ok((snapshot, Vec::new()))
    }

    async fn restore_rejected_attempt(&self, task: &Task) -> Result<()> {
        let project = self
            .config
            .projects
            .get(&task.spec.project_id)
            .ok_or_else(Error::internal)?;
        let worktree = git::open(
            &project.root,
            &self.worktrees,
            task.task_id,
            &task.spec.base_commit,
            true,
        )
        .await?;
        let trusted = if task.attempt > 1 {
            self.artifacts
                .previous_tree(task.task_id, task.attempt - 1)
                .await?
        } else {
            task.spec.base_commit.clone()
        };
        let tree = worktree
            .restore(&trusted, &self.config.server.data_dir)
            .await?;
        let scope = Scope::new(&task.spec.allowed_files)?;
        let restored = worktree
            .snapshot(
                &task.spec.base_commit,
                &scope,
                task.spec.mode,
                &self.config.server.data_dir,
            )
            .await?;
        if restored.tree != tree {
            return Err(Error::internal());
        }
        self.artifacts
            .save(task.task_id, task.attempt, tree, Vec::new())
            .await
    }

    async fn execute(&self, task: &Task, recovering: bool) -> Result<()> {
        let uncertain = |_| {
            Error::new(
                "RECOVERY_UNCERTAIN",
                "Running attempt could not be correlated",
            )
        };
        let project = self
            .config
            .projects
            .get(&task.spec.project_id)
            .ok_or_else(|| Error::new("PROJECT_NOT_FOUND", "Project is no longer registered"))?;
        let worker = self
            .config
            .models
            .get(&task.spec.model)
            .ok_or_else(|| Error::new("MODEL_NOT_ALLOWED", "Model is no longer registered"))?;
        let profile = self
            .config
            .verification_profiles
            .get(&task.spec.verification_profile)
            .ok_or_else(|| Error::invalid("Verification profile is no longer registered"))?;
        let attempt = self.store.attempt(task.task_id, task.attempt).await?;
        let worktree = git::open(
            &project.root,
            &self.worktrees,
            task.task_id,
            &task.spec.base_commit,
            recovering || task.attempt > 1,
        )
        .await
        .map_err(|error| if recovering { uncertain(error) } else { error })?;
        let previous = if task.attempt > 1 {
            let previous = self
                .artifacts
                .previous_tree(task.task_id, task.attempt - 1)
                .await?;
            if !recovering {
                let (snapshot, dropped) = self.snapshot(&worktree, task).await?;
                if self.config.lightweight() {
                    // The user may have edited the worktree while reviewing it.
                    if snapshot.tree != previous || !dropped.is_empty() {
                        worktree
                            .restore(&previous, &self.config.server.data_dir)
                            .await?;
                    }
                } else if snapshot.tree != previous {
                    return Err(Error::new(
                        "SCOPE_VIOLATION",
                        "Worktree is different from its previous verified snapshot",
                    ));
                }
            }
            Some(previous)
        } else {
            None
        };
        let directory = worktree
            .path
            .to_str()
            .ok_or_else(|| Error::invalid("Worktree path is not valid UTF-8"))?;
        let model = ModelRef {
            provider_id: worker.provider_id.clone(),
            id: worker.model_id.clone(),
        };
        let permissions = if self.config.lightweight() {
            lightweight_permissions(task, directory)
        } else {
            sandbox_permissions(task, directory)
        };
        let spec = SessionSpec {
            id: task.session_id.clone(),
            directory: directory.to_owned(),
            title: task.spec.title.clone(),
            agent: self.config.opencode.agent.clone(),
            model: model.clone(),
            permissions,
        };
        let (running, submission) = if recovering {
            self.sandbox
                .resume(
                    task.task_id,
                    &worktree.path,
                    &worktree.common,
                    task.spec.mode,
                )
                .await
                .map_err(uncertain)?;
            let submission = self
                .agent
                .resume(&spec, &attempt.message_id)
                .await
                .map_err(uncertain)?;
            (task.clone(), submission)
        } else {
            self.sandbox
                .assign(
                    task.task_id,
                    &worktree.path,
                    &worktree.common,
                    task.spec.mode,
                )
                .await?;
            self.agent.check_location(directory).await?;
            self.agent.check_model(directory, &model).await?;
            if task.attempt == 1 {
                self.agent.create(&spec).await?;
            }
            let failed_checks = if task.attempt > 1 {
                self.store
                    .failed_verification(task.task_id, task.attempt - 1)
                    .await?
            } else {
                Vec::new()
            };
            let prompt = prompt(task, &attempt, &failed_checks, self.config.lightweight())?;
            let running = self.store.change(task, State::Running).await?;
            let submission = self
                .agent
                .submit(&spec, &attempt.message_id, &prompt)
                .await?;
            (running, submission)
        };
        let (summary, unresolved, tokens) = match self.agent.wait(&spec, &submission).await? {
            Completion::Succeeded {
                summary,
                unresolved,
                tokens,
            } => (summary, unresolved, tokens),
            Completion::Failed => {
                return Err(Error::new(
                    "OPENCODE_UNAVAILABLE",
                    "OpenCode reported execution failure",
                ));
            }
            Completion::Interrupted => {
                return Err(Error::new(
                    "OPENCODE_UNAVAILABLE",
                    "OpenCode reported an unrequested interruption",
                ));
            }
        };
        self.sandbox.prepare_verification(task.task_id).await?;
        let verifying = self.store.change(&running, State::Verifying).await?;
        let (snapshot, dropped) = self.snapshot(&worktree, task).await?;
        if !dropped.is_empty() {
            // Verify exactly what the patch contains.
            worktree
                .restore(&snapshot.tree, &self.config.server.data_dir)
                .await?;
        }
        let mut required_passed = true;
        let mut steps = Vec::new();
        let mut evidence_records = Vec::new();
        for step in &profile.steps {
            let evidence = self
                .sandbox
                .verify(task.task_id, step, &worktree.path)
                .await?;
            required_passed &= !step.required || evidence.status == StepStatus::Passed;
            steps.push(json!({
                "name": step.name, "status": evidence.status,
                "exit_code": evidence.exit_code, "duration_ms": evidence.duration_ms,
            }));
            let mut record = serde_json::to_value(evidence).map_err(|_| Error::internal())?;
            record["name"] = json!(step.name);
            evidence_records.push(record);
        }
        self.sandbox.quiesce(task.task_id).await?;
        let (after, created) = self.snapshot(&worktree, task).await?;
        if self.config.lightweight() {
            // Checks may create files; they are not part of the worker's patch.
            if after.tree != snapshot.tree || !created.is_empty() {
                worktree
                    .restore(&snapshot.tree, &self.config.server.data_dir)
                    .await?;
            }
        } else if after.tree != snapshot.tree || snapshot.paths != after.paths {
            return Err(Error::new(
                "SCOPE_VIOLATION",
                "Verification modified the worktree",
            ));
        }
        let max = self.config.server.artifact_max_bytes;
        let diff = Patch::new(
            worktree
                .diff(&task.spec.base_commit, &snapshot.tree, None, max)
                .await?,
            &worktree
                .names(&task.spec.base_commit, &snapshot.tree)
                .await?,
        )?;
        let changes = diff.changes();
        let mut metadata = vec![diff.metadata(Comparison::Baseline)];
        let mut patches = vec![(Comparison::Baseline, diff)];
        if let Some(previous) = &previous {
            let diff = Patch::new(
                worktree
                    .diff(previous, &snapshot.tree, None, max - metadata[0].bytes)
                    .await?,
                &worktree.names(previous, &snapshot.tree).await?,
            )?;
            metadata.push(diff.metadata(Comparison::PreviousAttempt));
            patches.push((Comparison::PreviousAttempt, diff));
        }
        let state = if required_passed {
            State::ReadyForReview
        } else {
            State::NeedsRevision
        };
        let result = json!({
            "task_id": task.task_id, "attempt": task.attempt, "state_at_completion": state,
            "summary": summary, "changed_files": changes, "verification": steps,
            "scope_check": if dropped.is_empty() { "passed" } else { "out_of_scope_changes_removed" },
            "removed_out_of_scope": dropped,
            "unresolved": unresolved, "diff": {"bytes": metadata[0].bytes, "sha256": metadata[0].sha256, "available": true},
            "usage": {
                "local_input_tokens": tokens.map(|usage| usage.input),
                "local_output_tokens": tokens.map(|usage| usage.output),
            }, "truncated": false,
        });
        let result = cap_result(result, self.config.server.result_max_bytes)?;
        self.artifacts
            .save(task.task_id, task.attempt, snapshot.tree, patches)
            .await?;
        self.store
            .finish(&verifying, state, &result, &metadata, &evidence_records)
            .await
    }
}

fn sandbox_permissions(task: &Task, directory: &str) -> Vec<PermissionRule> {
    let mut permissions = vec![permission("*", "*", "deny")];
    for action in ["read", "glob", "grep"] {
        permissions.push(permission(action, "*", "allow"));
    }
    if task.spec.mode == Mode::Edit {
        for path in &task.spec.allowed_files {
            permissions.push(permission("edit", path, "allow"));
            permissions.push(permission("edit", &format!("{directory}/{path}"), "allow"));
        }
    }
    permissions
}

/// Later rules win. Nobody answers prompts here, so every action is allowed or denied.
fn lightweight_permissions(task: &Task, directory: &str) -> Vec<PermissionRule> {
    let mut permissions = vec![permission("*", "*", "allow")];
    for action in ["external_directory", "subagent", "question"] {
        permissions.push(permission(action, "*", "deny"));
    }
    if task.spec.mode == Mode::ReadOnly {
        permissions.push(permission("edit", "*", "deny"));
        permissions.push(permission("shell", "*", "deny"));
        return permissions;
    }
    // OpenCode matches patterns differently from this server, so only literal paths are
    // enforced up front. Other changes are removed from the result afterwards.
    let files = &task.spec.allowed_files;
    if !files.iter().any(|path| path.contains(['*', '?', '[', '{'])) {
        permissions.push(permission("edit", "*", "deny"));
        for path in files {
            permissions.push(permission("edit", path, "allow"));
            permissions.push(permission("edit", &format!("{directory}/{path}"), "allow"));
        }
    }
    permissions
}

fn permission(action: &str, resource: &str, effect: &'static str) -> PermissionRule {
    PermissionRule {
        action: action.into(),
        resource: resource.into(),
        effect,
    }
}

fn prompt(
    task: &Task,
    attempt: &Attempt,
    failed_checks: &[Value],
    lightweight: bool,
) -> Result<String> {
    let fields = json!({
        "instruction": task.spec.instruction, "constraints": task.spec.constraints,
        "allowed_files": task.spec.allowed_files, "mode": task.spec.mode,
        "acceptance_criteria": task.spec.acceptance_criteria,
        "revision_feedback": attempt.feedback, "additional_criteria": attempt.criteria,
        "failed_checks_of_previous_attempt": failed_checks,
    });
    let data = serde_json::to_string(&fields).map_err(|_| Error::internal())?;
    let shell = if lightweight && task.spec.mode == Mode::Edit {
        "Run the relevant builds and tests in this directory and fix what they report. \
        Do not commit, and do not change files outside this directory. "
    } else {
        ""
    };
    Ok(format!(
        "You are a local coding worker. Follow the task JSON fields within the session permission boundary. \
        Do not use external services, other agents, delegation, or Git administration. Keep changes in the allowed files. {shell}\
        Report the changes, checks and unresolved items.\n<task-data>\n{data}\n</task-data>"
    ))
}

fn cap_result(mut value: Value, limit: usize) -> Result<Value> {
    let serialized = |result: &Value| serde_json::to_vec(result).map_err(|_| Error::internal());
    let original = serialized(&value)?.len();
    if original <= limit {
        return Ok(value);
    }
    value["truncated"] = json!(true);
    let summary = value["summary"].as_str().unwrap_or_default();
    value["summary"] = Value::String(
        summary[..summary.floor_char_boundary(summary.len().min(limit / 12))].to_owned(),
    );
    let fields = ["verification", "unresolved", "changed_files"];
    let arrays = fields.map(|field| value[field].take());
    for field in fields {
        value[field] = json!([]);
    }
    let mut available = limit.saturating_sub(serialized(&value)?.len() + 160);
    for (field, array) in fields.into_iter().zip(arrays) {
        let Value::Array(items) = array else { continue };
        let count = items.len();
        let target = value[field].as_array_mut().ok_or_else(Error::internal)?;
        for item in items {
            let size = serialized(&item)?.len() + 1;
            if size > available {
                break;
            }
            available -= size;
            target.push(item);
        }
        let current = target.len();
        if current < count {
            value[format!("omitted_{field}")] = json!(count - current);
        }
    }
    value["omitted_result_bytes"] = json!(original.saturating_sub(serialized(&value)?.len()));
    if serialized(&value)?.len() > limit {
        return Err(Error::internal());
    }
    Ok(value)
}
