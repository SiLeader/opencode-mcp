use local_agent_mcp::{
    domain::task::{Mode, State, TaskSpec},
    persistence::Store,
};
use tempfile::TempDir;
use uuid::Uuid;

fn spec() -> TaskSpec {
    TaskSpec {
        project_id: "fixture".into(),
        title: "fixture".into(),
        instruction: "fixture".into(),
        mode: Mode::ReadOnly,
        model: "coder".into(),
        base_commit: "0123456789012345678901234567890123456789".into(),
        allowed_files: vec![],
        constraints: vec![],
        acceptance_criteria: vec!["fixture".into()],
        verification_profile: "fixture".into(),
        timeout_secs: 30,
        max_attempts: 3,
    }
}

#[tokio::test]
async fn queue_idempotency_and_restart_do_not_resubmit_active_attempts() {
    let directory = TempDir::new().unwrap();
    let db = directory.path().join("tasks.db");
    let store = Store::open(&db).await.unwrap();
    let key = Uuid::new_v4();
    let (one, two) = tokio::join!(
        store.enqueue(key, "same", spec(), 32),
        store.enqueue(key, "same", spec(), 32),
    );
    let one = one.unwrap();
    assert_eq!(one.task_id, two.unwrap().task_id);
    assert_eq!(
        store
            .enqueue(key, "different", spec(), 32)
            .await
            .unwrap_err()
            .code,
        "CONFLICT"
    );

    let task = store
        .dequeue_matching(3600, |_, _| true)
        .await
        .unwrap()
        .unwrap();
    let task = store.change(&task, State::Running).await.unwrap();
    let attempt_before = store.attempt(task.task_id, 1).await.unwrap();

    let pending = store
        .enqueue(Uuid::new_v4(), "queued", spec(), 32)
        .await
        .unwrap();
    drop(store);
    let store = Store::open(&db).await.unwrap();
    let active = store.active().await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].task_id, task.task_id);
    let interrupted = store.change(&active[0], State::Interrupted).await.unwrap();
    assert_eq!(interrupted.state, State::Interrupted);
    assert!(interrupted.revision > task.revision);
    assert_eq!(
        store.attempt(task.task_id, 1).await.unwrap().message_id,
        attempt_before.message_id
    );
    assert_eq!(
        store
            .dequeue_matching(3600, |_, _| true)
            .await
            .unwrap()
            .unwrap()
            .task_id,
        pending.task_id
    );
    assert!(
        store
            .dequeue_matching(3600, |_, _| true)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn queue_claims_skip_saturated_groups_and_never_claim_twice() {
    let directory = TempDir::new().unwrap();
    let store = Store::open(&directory.path().join("tasks.db"))
        .await
        .unwrap();
    let mut ids = Vec::new();
    for (project, model) in [("a", "one"), ("b", "one"), ("a", "two"), ("c", "two")] {
        let mut spec = spec();
        spec.project_id = project.into();
        spec.model = model.into();
        let task = store
            .enqueue(Uuid::new_v4(), "fixture", spec, 32)
            .await
            .unwrap();
        ids.push(task.task_id);
    }
    store
        .dequeue_matching(3600, |task, _| task.task_id == ids[0])
        .await
        .unwrap()
        .unwrap();
    let available = |task: &local_agent_mcp::domain::task::Task, active: &[_]| {
        active
            .iter()
            .all(|other: &local_agent_mcp::domain::task::Task| {
                other.spec.project_id != task.spec.project_id && other.spec.model != task.spec.model
            })
    };
    let (first, second) = tokio::join!(
        store.dequeue_matching(3600, available),
        store.dequeue_matching(3600, available),
    );
    let claims: Vec<_> = [first.unwrap(), second.unwrap()]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].task_id, ids[3]);
    assert_eq!(store.get(ids[1]).await.unwrap().state, State::Queued);
    assert_eq!(store.get(ids[2]).await.unwrap().state, State::Queued);
}

#[tokio::test]
async fn retention_keeps_review_and_audit_metadata_and_retries_pending_deletion() {
    use local_agent_mcp::{domain::task::Decision, persistence::CompletedArtifact};
    use serde_json::json;
    let directory = TempDir::new().unwrap();
    let db = directory.path().join("tasks.db");
    let store = Store::open(&db).await.unwrap();
    let task = store
        .enqueue(Uuid::new_v4(), "fixture", spec(), 32)
        .await
        .unwrap();
    let id = task.task_id;
    let task = store
        .dequeue_matching(3600, |_, _| true)
        .await
        .unwrap()
        .unwrap();
    let task = store.change(&task, State::Running).await.unwrap();
    let task = store.change(&task, State::Verifying).await.unwrap();
    let patch = CompletedArtifact {
        comparison: "baseline",
        bytes: 12,
        sha256: "abc".into(),
    };
    store
        .finish(
            &task,
            State::ReadyForReview,
            &json!({"diff": {"available": true, "bytes": 12}, "summary": "reviewed"}),
            &[patch],
            &[json!({"status": "passed", "stdout_excerpt": "example"})],
        )
        .await
        .unwrap();
    let cutoff = jiff::Timestamp::MAX;
    assert!(store.expire_before(cutoff).await.unwrap().is_empty());
    store
        .finalize(id, 1, Decision::Accepted, Some("accepted"))
        .await
        .unwrap();
    assert!(
        store
            .expire_before(jiff::Timestamp::MIN)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.expire_before(cutoff).await.unwrap(), vec![id]);
    assert_eq!(
        store.result(id, Some(1)).await.unwrap(),
        json!({"diff": {"available": false}, "summary": "reviewed"})
    );
    assert_eq!(
        store
            .artifact_hash(id, 1, "baseline")
            .await
            .unwrap_err()
            .code,
        "NOT_READY"
    );
    assert!(store.has_saved_snapshot(id, 1).await.unwrap());
    drop(store);
    let store = Store::open(&db).await.unwrap();
    assert_eq!(store.expire_before(cutoff).await.unwrap(), vec![id]);
    store.mark_expired_files_removed(id).await.unwrap();
    assert!(store.expire_before(cutoff).await.unwrap().is_empty());
    assert_eq!(store.get(id).await.unwrap().state, State::Finalized);
}

#[tokio::test]
async fn upgrade_preserves_previous_attempts_and_requires_stop_confirmation() {
    use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};

    let directory = TempDir::new().unwrap();
    let db = directory.path().join("tasks.db");
    let pool = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&db)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    let mut legacy = sqlx::migrate!("./migrations");
    legacy
        .migrations
        .to_mut()
        .retain(|migration| migration.version < 3);
    legacy.run(&pool).await.unwrap();
    let id = Uuid::new_v4();
    let timestamp = "2026-01-01T00:00:00.000Z";
    sqlx::query(
        "INSERT INTO tasks VALUES (?, 'fixture', ?, 'interrupted', 4, 1, 'ses_existing', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(serde_json::to_string(&spec()).unwrap())
    .bind(timestamp)
    .bind(timestamp)
    .bind(timestamp)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO attempts VALUES (?, 1, 'msg_existing', NULL, '[]', NULL, NULL)")
        .bind(id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let store = Store::open(&db).await.unwrap();
    assert_eq!(
        store.attempt(id, 1).await.unwrap().message_id,
        "msg_existing"
    );
    assert!(
        store
            .expire_before(jiff::Timestamp::MAX)
            .await
            .unwrap()
            .is_empty()
    );
    let unresolved = store.interrupted().await.unwrap();
    assert_eq!(unresolved.len(), 1);
    store
        .confirm_interrupted_stop(&unresolved[0])
        .await
        .unwrap();
    assert!(store.interrupted().await.unwrap().is_empty());
    assert_eq!(
        store.expire_before(jiff::Timestamp::MAX).await.unwrap(),
        vec![id]
    );
}
