use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    domain::task::{Decision, State},
    error::{Error, Result},
    workspace::{git, scope::Scope},
};

use super::TaskService;

#[derive(Deserialize, Serialize)]
struct Cursor {
    project_id: Option<String>,
    state: Option<State>,
    created_at: String,
    task_id: Uuid,
}

impl TaskService {
    pub fn list_projects(&self) -> Value {
        let projects: Vec<_> = self.config.projects.iter().map(|(id, project)| json!({
            "project_id": id, "description": project.description,
            "verification_profiles": self.config.verification_profiles.keys().collect::<Vec<_>>(),
        })).collect();
        json!({"projects": projects})
    }

    pub async fn list_models(&self) -> Value {
        let available = self.agent.models().await.ok();
        let models: Vec<_> = self
            .config
            .models
            .iter()
            .map(|(alias, model)| {
                let status = match &available {
                    Some(available)
                        if available.iter().any(|entry| {
                            entry.id == model.model_id && entry.provider_id == model.provider_id
                        }) =>
                    {
                        "available"
                    }
                    Some(_) => "unavailable",
                    None => "unknown",
                };
                json!({"alias": alias, "provider": model.provider_id, "model_id": model.model_id,
                "availability": status, "capabilities": []})
            })
            .collect();
        json!({"models": models})
    }

    pub async fn list_tasks(
        &self,
        project: Option<String>,
        state: Option<State>,
        cursor: Option<String>,
        limit: u32,
    ) -> Result<Value> {
        if !(1..=100).contains(&limit) {
            return Err(Error::invalid("Invalid task list page size"));
        }
        if project
            .as_ref()
            .is_some_and(|id| !self.config.projects.contains_key(id))
        {
            return Err(Error::new("PROJECT_NOT_FOUND", "Project is not registered"));
        }
        let invalid = || Error::invalid("Invalid task cursor");
        let cursor = cursor
            .map(|cursor| {
                if cursor.len() > 1024 {
                    return Err(invalid());
                }
                let decoded = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
                let cursor: Cursor = serde_json::from_slice(&decoded).map_err(|_| invalid())?;
                if cursor.project_id != project
                    || cursor.state != state
                    || cursor.created_at.parse::<jiff::Timestamp>().is_err()
                {
                    return Err(invalid());
                }
                Ok(cursor)
            })
            .transpose()?;
        let position = cursor
            .as_ref()
            .map(|cursor| (cursor.created_at.as_str(), cursor.task_id));
        let mut rows = self
            .store
            .list(project.as_deref(), state, position, limit + 1)
            .await?;
        let next = if rows.len() > limit as usize {
            rows.pop();
            let last = rows.last().ok_or_else(Error::internal)?;
            let cursor = Cursor {
                project_id: project,
                state,
                created_at: last.created_at.clone(),
                task_id: last.task_id,
            };
            Some(
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).map_err(|_| Error::internal())?),
            )
        } else {
            None
        };
        Ok(json!({"tasks": rows, "next_cursor": next}))
    }

    pub async fn finalize(
        &self,
        id: Uuid,
        expected: u32,
        decision: Decision,
        note: Option<&str>,
    ) -> Result<Value> {
        if expected == 0 || note.is_some_and(|note| note.len() > 1024) {
            return Err(Error::invalid("Invalid review decision input"));
        }
        let task = self.store.get(id).await?;
        if task.state == State::Interrupted && decision == Decision::Rejected {
            self.sandbox.quiesce(id).await?;
        }
        let task = self.store.finalize(id, expected, decision, note).await?;
        Ok(
            json!({"task_id": id, "attempt": task.attempt, "state": task.state, "decision": decision}),
        )
    }

    pub async fn cleanup(&self, id: Uuid, confirm: bool) -> Result<Value> {
        if !confirm {
            return Err(Error::invalid("Cleanup requires confirmation"));
        }
        let _exclusive = self.cleaning.lock().await;
        let task = self.store.get(id).await?;
        if !matches!(
            task.state,
            State::Finalized
                | State::Cancelled
                | State::Failed
                | State::TimedOut
                | State::Interrupted
        ) {
            return Err(Error::new(
                "CONFLICT",
                "Task is not in a state that permits cleanup",
            ));
        }
        if !self.store.cleaned(id).await? {
            let project = self
                .config
                .projects
                .get(&task.spec.project_id)
                .ok_or_else(|| Error::new("PROJECT_NOT_FOUND", "Project is not registered"))?;
            self.sandbox.quiesce(id).await?;
            let managed_path = self.worktrees.join(id.to_string());
            match tokio::fs::symlink_metadata(managed_path).await {
                Ok(_) => {
                    self.store
                        .preserved_baseline(id, task.attempt)
                        .await
                        .map_err(|_| {
                            Error::new(
                                "CONFLICT",
                                "Worktree has no preserved artifact for this attempt",
                            )
                        })?;
                    let saved = self.artifacts.previous_tree(id, task.attempt).await?;
                    let worktree = git::open(
                        &project.root,
                        &self.worktrees,
                        id,
                        &task.spec.base_commit,
                        true,
                    )
                    .await?;
                    let scope = Scope::new(&task.spec.allowed_files)?;
                    let current = worktree
                        .snapshot(
                            &task.spec.base_commit,
                            &scope,
                            task.spec.mode,
                            &self.config.server.data_dir,
                        )
                        .await?;
                    if current.tree != saved {
                        return Err(Error::new(
                            "CONFLICT",
                            "Worktree changed after its artifact was preserved",
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(Error::internal()),
            }
            git::cleanup(&project.root, &self.worktrees, id).await?;
            self.store.mark_cleaned(id).await?;
        }
        Ok(json!({"task_id": id, "cleaned": true}))
    }

    pub(super) async fn expire_artifacts(&self) -> Result<()> {
        let retention =
            jiff::SignedDuration::from_hours(i64::from(self.config.server.retention_days) * 24);
        let cutoff = jiff::Timestamp::now()
            .checked_sub(retention)
            .unwrap_or(jiff::Timestamp::MIN);
        let mut failure = None;
        for id in self.store.expire_before(cutoff).await? {
            if self.stopping.is_cancelled() {
                break;
            }
            match self.artifacts.expire(id).await {
                Ok(()) => self.store.mark_expired_files_removed(id).await?,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}
