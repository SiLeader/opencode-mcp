use std::{path::Path, time::Duration};

use jiff::Timestamp;
use serde_json::Value;
use sqlx::{
    FromRow, Sqlite, SqliteConnection, SqlitePool, Transaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use uuid::Uuid;

use crate::{
    domain::task::{State, Task, TaskSpec},
    error::{Error, Result},
};

pub struct Store {
    pool: SqlitePool,
}

#[derive(FromRow)]
struct TaskRow {
    task_id: String,
    spec: String,
    state: String,
    revision: i64,
    attempt: u32,
    session_id: String,
    updated_at: String,
    enqueued_at: String,
}

impl TryFrom<TaskRow> for Task {
    type Error = Error;

    fn try_from(row: TaskRow) -> Result<Self> {
        Ok(Self {
            task_id: row.task_id.parse().map_err(|_| Error::internal())?,
            state: row.state.parse()?,
            revision: row.revision,
            attempt: row.attempt,
            spec: serde_json::from_str(&row.spec).map_err(|_| Error::internal())?,
            session_id: row.session_id,
            updated_at: row.updated_at,
            enqueued_at: row.enqueued_at,
        })
    }
}

pub struct Attempt {
    pub number: u32,
    pub message_id: String,
    pub feedback: Option<String>,
    pub criteria: Vec<String>,
}

pub struct Revision<'a> {
    pub request_id: Uuid,
    pub fingerprint: &'a str,
    pub task_id: Uuid,
    pub expected: u32,
    pub feedback: &'a str,
    pub criteria: &'a [String],
}

pub struct CompletedArtifact {
    pub comparison: &'static str,
    pub bytes: usize,
    pub sha256: String,
}

fn now() -> String {
    format!("{:.3}", Timestamp::now())
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|_| Error::internal())
}

impl Store {
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5))
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        sqlx::migrate!().run(&pool).await?;
        Ok(Self { pool })
    }

    async fn load(connection: &mut SqliteConnection, id: Uuid) -> Result<Task> {
        sqlx::query_as::<_, TaskRow>("SELECT * FROM tasks WHERE task_id = ?")
            .bind(id.to_string())
            .fetch_optional(connection)
            .await?
            .ok_or_else(|| Error::new("TASK_NOT_FOUND", "Task was not found"))?
            .try_into()
    }

    pub async fn get(&self, id: Uuid) -> Result<Task> {
        Self::load(&mut *self.pool.acquire().await?, id).await
    }

    async fn lookup(
        connection: &mut SqliteConnection,
        request: Uuid,
        fingerprint: &str,
    ) -> Result<Option<Task>> {
        let result: Option<(String, String)> = sqlx::query_as(
            "SELECT fingerprint, task_id FROM idempotency_keys WHERE request_id = ?",
        )
        .bind(request.to_string())
        .fetch_optional(&mut *connection)
        .await?;
        let Some((previous, task_id)) = result else {
            return Ok(None);
        };
        if fingerprint != previous {
            return Err(Error::new(
                "CONFLICT",
                "Request ID was used for different input",
            ));
        }
        Self::load(connection, task_id.parse().map_err(|_| Error::internal())?)
            .await
            .map(Some)
    }

    pub async fn replay(&self, request: Uuid, fingerprint: &str) -> Result<Option<Task>> {
        Self::lookup(&mut *self.pool.acquire().await?, request, fingerprint).await
    }

    async fn remember(
        tx: &mut Transaction<'_, Sqlite>,
        request: Uuid,
        fingerprint: &str,
        task: &Task,
    ) -> Result<()> {
        sqlx::query("INSERT INTO idempotency_keys VALUES (?, ?, ?, ?)")
            .bind(request.to_string())
            .bind(fingerprint)
            .bind(task.task_id.to_string())
            .bind(task.attempt)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    async fn event(tx: &mut Transaction<'_, Sqlite>, task: &Task) -> Result<()> {
        sqlx::query("INSERT INTO state_events VALUES (?, ?, ?, ?, ?)")
            .bind(task.task_id.to_string())
            .bind(task.revision)
            .bind(task.attempt)
            .bind(task.state.as_str())
            .bind(&task.updated_at)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    async fn check_queue(tx: &mut Transaction<'_, Sqlite>, limit: u32) -> Result<()> {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks WHERE state = 'queued'")
            .fetch_one(&mut **tx)
            .await?;
        if count >= i64::from(limit) {
            let mut error = Error::new("QUEUE_FULL", "Task queue has reached its limit");
            error.retryable = true;
            return Err(error);
        }
        Ok(())
    }

    pub async fn enqueue(
        &self,
        request: Uuid,
        fingerprint: &str,
        spec: TaskSpec,
        queue_limit: u32,
    ) -> Result<Task> {
        let mut tx = self.pool.begin().await?;
        if let Some(task) = Self::lookup(&mut tx, request, fingerprint).await? {
            return Ok(task);
        }
        Self::check_queue(&mut tx, queue_limit).await?;
        let task_id = Uuid::new_v4();
        let session_id = format!("ses_{}", task_id.simple());
        let time = now();
        sqlx::query("INSERT INTO tasks VALUES (?, ?, ?, 'queued', 1, 1, ?, ?, ?, ?)")
            .bind(task_id.to_string())
            .bind(&spec.project_id)
            .bind(to_json(&spec)?)
            .bind(session_id)
            .bind(&time)
            .bind(&time)
            .bind(&time)
            .execute(&mut *tx)
            .await?;
        let task = Self::load(&mut tx, task_id).await?;
        Self::record_attempt(&mut tx, &task, None, &[]).await?;
        Self::event(&mut tx, &task).await?;
        Self::remember(&mut tx, request, fingerprint, &task).await?;
        tx.commit().await?;
        Ok(task)
    }

    async fn record_attempt(
        tx: &mut Transaction<'_, Sqlite>,
        task: &Task,
        feedback: Option<&str>,
        criteria: &[String],
    ) -> Result<()> {
        let message_id = format!("msg_{}", Uuid::new_v4().simple());
        sqlx::query("INSERT INTO attempts (task_id, attempt, message_id, feedback, acceptance_criteria_additions) VALUES (?, ?, ?, ?, ?)")
            .bind(task.task_id.to_string()).bind(task.attempt).bind(message_id).bind(feedback).bind(to_json(&criteria)?)
            .execute(&mut **tx).await?;
        Ok(())
    }

    pub async fn attempt(&self, id: Uuid, number: u32) -> Result<Attempt> {
        let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT message_id, feedback, acceptance_criteria_additions FROM attempts WHERE task_id = ? AND attempt <= ? ORDER BY attempt",
        ).bind(id.to_string()).bind(number).fetch_all(&self.pool).await?;
        let row = rows.last().ok_or_else(Error::internal)?;
        let mut criteria = Vec::new();
        for (_, _, additions) in &rows {
            criteria.extend(
                serde_json::from_str::<Vec<String>>(additions).map_err(|_| Error::internal())?,
            );
        }
        Ok(Attempt {
            number,
            message_id: row.0.clone(),
            feedback: row.1.clone(),
            criteria,
        })
    }

    pub async fn revise(&self, revision: Revision<'_>, queue_limit: u32) -> Result<Task> {
        let Revision {
            request_id,
            fingerprint,
            task_id,
            expected,
            feedback,
            criteria,
        } = revision;
        let mut tx = self.pool.begin().await?;
        if let Some(task) = Self::lookup(&mut tx, request_id, fingerprint).await? {
            return Ok(task);
        }
        let mut task = Self::load(&mut tx, task_id).await?;
        if task.attempt != expected || !task.state.permits(State::Queued) {
            return Err(Error::new(
                "CONFLICT",
                "Task is not ready for the requested revision",
            ));
        }
        if task.attempt >= task.spec.max_attempts {
            return Err(Error::new(
                "ATTEMPT_LIMIT",
                "Task has reached its attempt limit",
            ));
        }
        Self::check_queue(&mut tx, queue_limit).await?;
        task.attempt += 1;
        task.enqueued_at = now();
        Self::transition(&mut tx, &mut task, State::Queued).await?;
        Self::record_attempt(&mut tx, &task, Some(feedback), criteria).await?;
        Self::event(&mut tx, &task).await?;
        Self::remember(&mut tx, request_id, fingerprint, &task).await?;
        tx.commit().await?;
        Ok(task)
    }

    async fn transition(
        tx: &mut Transaction<'_, Sqlite>,
        task: &mut Task,
        next: State,
    ) -> Result<()> {
        if !task.state.permits(next) {
            return Err(Error::new("CONFLICT", "Task state has changed"));
        }
        let time = now();
        let changed = sqlx::query(
            "UPDATE tasks SET state = ?, revision = revision + 1, attempt = ?, updated_at = ?, enqueued_at = ? WHERE task_id = ? AND revision = ?",
        )
        .bind(next.as_str()).bind(task.attempt).bind(&time).bind(&task.enqueued_at)
        .bind(task.task_id.to_string()).bind(task.revision).execute(&mut **tx).await?;
        if changed.rows_affected() != 1 {
            return Err(Error::new("CONFLICT", "Task state has changed"));
        }
        task.state = next;
        task.revision += 1;
        task.updated_at = time;
        Ok(())
    }

    pub async fn change(&self, task: &Task, state: State) -> Result<Task> {
        let mut task = task.clone();
        let mut tx = self.pool.begin().await?;
        Self::transition(&mut tx, &mut task, state).await?;
        Self::event(&mut tx, &task).await?;
        tx.commit().await?;
        Ok(task)
    }

    pub async fn cancel(&self, id: Uuid) -> Result<Task> {
        self.cancel_with_reason(id, None).await
    }

    pub async fn cancel_with_reason(&self, id: Uuid, reason: Option<&str>) -> Result<Task> {
        let mut tx = self.pool.begin().await?;
        let mut task = Self::load(&mut tx, id).await?;
        let next = match task.state {
            State::Queued => State::Cancelled,
            State::Preparing | State::Running | State::Verifying => State::Cancelling,
            _ => return Ok(task),
        };
        Self::transition(&mut tx, &mut task, next).await?;
        Self::event(&mut tx, &task).await?;
        if let Some(reason) = reason {
            sqlx::query("INSERT INTO cancellation_requests VALUES (?, ?, ?)")
                .bind(id.to_string())
                .bind(task.revision)
                .bind(reason)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(task)
    }

    pub async fn dequeue(&self, queue_wait: u64) -> Result<Option<Task>> {
        self.dequeue_matching(queue_wait, |_, _| true).await
    }

    pub async fn dequeue_matching(
        &self,
        queue_wait: u64,
        eligible: impl Fn(&Task, &[Task]) -> bool,
    ) -> Result<Option<Task>> {
        let mut tx = self.pool.begin().await?;
        let active = Self::load_active(&mut tx).await?;
        let rows = sqlx::query_as::<_, TaskRow>(
            "SELECT * FROM tasks WHERE state = 'queued' ORDER BY enqueued_at, task_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let now = Timestamp::now();
        let mut selected = None;
        for row in rows {
            let mut task = Task::try_from(row)?;
            let enqueued = task
                .enqueued_at
                .parse::<Timestamp>()
                .map_err(|_| Error::internal())?;
            let elapsed = now.duration_since(enqueued).as_secs();
            let expired = u64::try_from(elapsed).is_ok_and(|seconds| seconds >= queue_wait);
            let state = if expired {
                State::TimedOut
            } else if selected.is_none() && eligible(&task, &active) {
                State::Preparing
            } else {
                continue;
            };
            Self::transition(&mut tx, &mut task, state).await?;
            Self::event(&mut tx, &task).await?;
            if !expired {
                selected = Some(task);
            }
        }
        tx.commit().await?;
        Ok(selected)
    }

    async fn load_active(connection: &mut SqliteConnection) -> Result<Vec<Task>> {
        let rows = sqlx::query_as::<_, TaskRow>(
            "SELECT * FROM tasks WHERE state IN ('preparing', 'running', 'verifying', 'cancelling')
             ORDER BY updated_at, task_id",
        )
        .fetch_all(connection)
        .await?;
        rows.into_iter().map(Task::try_from).collect()
    }

    pub async fn active(&self) -> Result<Vec<Task>> {
        Self::load_active(&mut *self.pool.acquire().await?).await
    }

    pub async fn attempt_started_at(&self, task: &Task) -> Result<Timestamp> {
        let time: String = sqlx::query_scalar(
            "SELECT recorded_at FROM state_events WHERE task_id = ? AND attempt = ? AND state = 'preparing'",
        )
        .bind(task.task_id.to_string())
        .bind(task.attempt)
        .fetch_one(&self.pool)
        .await?;
        time.parse().map_err(|_| Error::internal())
    }

    pub async fn finish(
        &self,
        task: &Task,
        state: State,
        result: &Value,
        artifacts: &[CompletedArtifact],
        verification: &[Value],
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let mut task = task.clone();
        Self::transition(&mut tx, &mut task, state).await?;
        sqlx::query("UPDATE attempts SET state_at_completion = ?, result = ? WHERE task_id = ? AND attempt = ? AND result IS NULL")
            .bind(state.as_str()).bind(to_json(result)?).bind(task.task_id.to_string()).bind(task.attempt)
            .execute(&mut *tx).await?;
        for artifact in artifacts {
            sqlx::query("INSERT INTO artifacts VALUES (?, ?, ?, ?, ?)")
                .bind(task.task_id.to_string())
                .bind(task.attempt)
                .bind(artifact.comparison)
                .bind(i64::try_from(artifact.bytes).map_err(|_| Error::internal())?)
                .bind(&artifact.sha256)
                .execute(&mut *tx)
                .await?;
        }
        for (index, step) in verification.iter().enumerate() {
            sqlx::query("INSERT INTO verification_results VALUES (?, ?, ?, ?)")
                .bind(task.task_id.to_string())
                .bind(task.attempt)
                .bind(i64::try_from(index).map_err(|_| Error::internal())?)
                .bind(to_json(step)?)
                .execute(&mut *tx)
                .await?;
        }
        if state == State::Interrupted {
            Self::record_stop(&mut tx, task.task_id, task.attempt).await?;
        }
        Self::event(&mut tx, &task).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn result(&self, id: Uuid, attempt: Option<u32>) -> Result<Value> {
        self.get(id).await?;
        let result: Option<String> = sqlx::query_scalar(
            "SELECT result FROM attempts WHERE task_id = ? AND (? IS NULL OR attempt = ?) AND result IS NOT NULL ORDER BY attempt DESC LIMIT 1",
        ).bind(id.to_string()).bind(attempt).bind(attempt).fetch_optional(&self.pool).await?;
        let result =
            result.ok_or_else(|| Error::new("NOT_READY", "Attempt has no completed result"))?;
        serde_json::from_str(&result).map_err(|_| Error::internal())
    }

    pub async fn failed_verification(&self, id: Uuid, attempt: u32) -> Result<Vec<Value>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT result FROM verification_results WHERE task_id = ? AND attempt = ?
             AND json_extract(result, '$.status') <> 'passed' ORDER BY step_index",
        )
        .bind(id.to_string())
        .bind(attempt)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| serde_json::from_str(row).map_err(|_| Error::internal()))
            .collect()
    }

    pub async fn artifact_hash(&self, id: Uuid, attempt: u32, comparison: &str) -> Result<String> {
        self.get(id).await?;
        sqlx::query_scalar(
            "SELECT sha256 FROM artifacts WHERE task_id = ? AND attempt = ? AND comparison = ?
             AND NOT EXISTS(SELECT 1 FROM artifact_expirations e WHERE e.task_id = artifacts.task_id)",
        )
        .bind(id.to_string())
        .bind(attempt)
        .bind(comparison)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| Error::new("NOT_READY", "The selected attempt has no diff"))
    }

    pub async fn interrupted(&self) -> Result<Vec<Task>> {
        let rows = sqlx::query_as::<_, TaskRow>(
            "SELECT * FROM tasks t WHERE state = 'interrupted' AND NOT EXISTS(
                 SELECT 1 FROM execution_stops s WHERE s.task_id = t.task_id AND s.attempt = t.attempt
             )",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(Task::try_from).collect()
    }

    async fn record_stop(connection: &mut SqliteConnection, id: Uuid, attempt: u32) -> Result<()> {
        sqlx::query("INSERT INTO execution_stops VALUES (?, ?, ?) ON CONFLICT DO NOTHING")
            .bind(id.to_string())
            .bind(attempt)
            .bind(now())
            .execute(connection)
            .await?;
        Ok(())
    }

    pub async fn confirm_interrupted_stop(&self, task: &Task) -> Result<()> {
        Self::record_stop(&mut *self.pool.acquire().await?, task.task_id, task.attempt).await
    }

    pub async fn has_saved_snapshot(&self, id: Uuid, attempt: u32) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM attempts a WHERE task_id = ? AND attempt = ? AND (
                (a.state_at_completion = 'needs_revision' AND json_extract(a.result, '$.scope_check') = 'failed')
                OR EXISTS(SELECT 1 FROM artifacts f WHERE f.task_id = a.task_id AND f.attempt = a.attempt)
             ))",
        )
        .bind(id.to_string())
        .bind(attempt)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn expire_before(&self, cutoff: Timestamp) -> Result<Vec<Uuid>> {
        let mut tx = self.pool.begin().await?;
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT task_id FROM tasks t
             WHERE updated_at <= ?
             AND (state IN ('finalized', 'cancelled', 'timed_out', 'failed') OR
                  (state = 'interrupted' AND EXISTS(
                      SELECT 1 FROM execution_stops s
                      WHERE s.task_id = t.task_id AND s.attempt = t.attempt AND s.confirmed_at <= ?
                  )))
             AND NOT EXISTS(SELECT 1 FROM artifact_expirations e WHERE e.task_id = t.task_id)
             ORDER BY updated_at, task_id LIMIT 32",
        )
        .bind(format!("{cutoff:.3}"))
        .bind(format!("{cutoff:.3}"))
        .fetch_all(&mut *tx)
        .await?;
        for id in ids {
            sqlx::query("INSERT INTO artifact_expirations VALUES (?, ?, NULL)")
                .bind(&id)
                .bind(now())
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE attempts SET result = json_set(result, '$.diff', json_object('available', json('false')))
                 WHERE task_id = ? AND json_extract(result, '$.diff.available') = 1",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE verification_results SET result = json_remove(result, '$.stdout_excerpt', '$.stderr_excerpt')
                 WHERE task_id = ?",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        }
        let pending: Vec<String> = sqlx::query_scalar(
            "SELECT task_id FROM artifact_expirations WHERE files_removed_at IS NULL ORDER BY expired_at, task_id",
        )
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        pending
            .into_iter()
            .map(|id| id.parse().map_err(|_| Error::internal()))
            .collect()
    }

    pub async fn mark_expired_files_removed(&self, id: Uuid) -> Result<()> {
        sqlx::query("UPDATE artifact_expirations SET files_removed_at = ? WHERE task_id = ? AND files_removed_at IS NULL")
            .bind(now())
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[derive(serde::Serialize)]
pub struct ListedTask {
    pub task_id: Uuid,
    pub project_id: String,
    pub title: String,
    pub state: State,
    pub attempt: u32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(FromRow)]
struct ListingRow {
    task_id: String,
    spec: String,
    state: String,
    attempt: u32,
    created_at: String,
    updated_at: String,
}

impl Store {
    pub async fn list(
        &self,
        project: Option<&str>,
        state: Option<State>,
        position: Option<(&str, Uuid)>,
        limit: u32,
    ) -> Result<Vec<ListedTask>> {
        let timestamp = position.map(|(timestamp, _)| timestamp);
        let id = position.map(|(_, id)| id.to_string());
        let state = state.map(State::as_str);
        let rows: Vec<ListingRow> = sqlx::query_as(
            "SELECT task_id, spec, state, attempt, created_at, updated_at FROM tasks
             WHERE (? IS NULL OR project_id = ?) AND (? IS NULL OR state = ?)
             AND (? IS NULL OR (created_at, task_id) > (?, ?))
             ORDER BY created_at, task_id LIMIT ?",
        )
        .bind(project)
        .bind(project)
        .bind(state)
        .bind(state)
        .bind(timestamp)
        .bind(timestamp)
        .bind(id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let spec: TaskSpec =
                    serde_json::from_str(&row.spec).map_err(|_| Error::internal())?;
                Ok(ListedTask {
                    task_id: row.task_id.parse().map_err(|_| Error::internal())?,
                    project_id: spec.project_id,
                    title: spec.title,
                    state: row.state.parse()?,
                    attempt: row.attempt,
                    created_at: row.created_at,
                    updated_at: row.updated_at,
                })
            })
            .collect()
    }

    pub async fn finalize(
        &self,
        id: Uuid,
        expected: u32,
        decision: crate::domain::task::Decision,
        note: Option<&str>,
    ) -> Result<Task> {
        use crate::domain::task::Decision;
        let mut tx = self.pool.begin().await?;
        let mut task = Self::load(&mut tx, id).await?;
        if task.attempt != expected
            || !task.state.permits(State::Finalized)
            || (decision == Decision::Accepted && task.state != State::ReadyForReview)
        {
            return Err(Error::new(
                "CONFLICT",
                "Task is not available for this review decision",
            ));
        }
        Self::transition(&mut tx, &mut task, State::Finalized).await?;
        sqlx::query("INSERT INTO task_reviews VALUES (?, ?, ?, ?, ?)")
            .bind(id.to_string())
            .bind(expected)
            .bind(decision.as_str())
            .bind(note)
            .bind(&task.updated_at)
            .execute(&mut *tx)
            .await?;
        Self::event(&mut tx, &task).await?;
        tx.commit().await?;
        Ok(task)
    }

    pub async fn cleaned(&self, id: Uuid) -> Result<bool> {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspace_cleanup WHERE task_id = ?)")
                .bind(id.to_string())
                .fetch_one(&self.pool)
                .await?;
        Ok(exists)
    }

    pub async fn mark_cleaned(&self, id: Uuid) -> Result<()> {
        sqlx::query("INSERT INTO workspace_cleanup VALUES (?, ?) ON CONFLICT(task_id) DO NOTHING")
            .bind(id.to_string())
            .bind(now())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
