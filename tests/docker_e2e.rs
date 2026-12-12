use std::{path::Path, process::Stdio, time::Duration};

use rmcp::{RoleClient, ServiceExt, model::CallToolRequestParams, service::RunningService};
use serde_json::{Value, json};
use sqlx::sqlite::SqliteConnectOptions;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

async fn call(client: &RunningService<RoleClient, ()>, name: &'static str, input: Value) -> Value {
    let response = client
        .call_tool(
            CallToolRequestParams::new(name).with_arguments(input.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert_ne!(response.is_error, Some(true), "{response:?}");
    response.structured_content.unwrap()
}

async fn completed(client: &RunningService<RoleClient, ()>, id: &Value) -> Value {
    timeout(Duration::from_secs(230), async {
        loop {
            let status = call(client, "local_get_task_status", json!({"task_id": id})).await;
            match status["state"].as_str().unwrap() {
                "queued" | "preparing" | "running" | "verifying" | "cancelling" => {
                    sleep(Duration::from_millis(300)).await;
                }
                _ => break call(client, "local_get_task_result", json!({"task_id": id})).await,
            }
        }
    })
    .await
    .expect("local model exceeded the E2E deadline")
}

async fn session(db: &sqlx::SqlitePool, task: &Value) -> String {
    sqlx::query_scalar("SELECT session_id FROM tasks WHERE task_id = ?")
        .bind(task.as_str().unwrap())
        .fetch_one(db)
        .await
        .unwrap()
}

async fn connect(root: &Path) -> (tokio::process::Child, RunningService<RoleClient, ()>) {
    let secret = std::fs::read_to_string(root.join("secret")).unwrap();
    let mut stdio = tokio::process::Command::new(env!("CARGO_BIN_EXE_local-agent-mcp"))
        .arg("--config")
        .arg(root.join("config.toml"))
        .env("E2E_OPENCODE_PASSWORD", secret)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mcp = ().serve((stdio.stdout.take().unwrap(), stdio.stdin.take().unwrap())).await.unwrap();
    (stdio, mcp)
}

async fn worker_db(root: &Path, task: &Value) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(
                root.join("supervisor/sessions")
                    .join(task.as_str().unwrap())
                    .join("opencode/opencode.db"),
            )
            .read_only(true),
    )
    .await
    .unwrap()
}

async fn user_messages(db: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM session_message WHERE type = 'user'")
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires the Docker supervisor and a tool-capable local GGUF"]
async fn docker_real_model_revision_and_independent_cargo_test() {
    let root = std::env::var("E2E_FIXTURE").expect("use tests/docker/run-e2e.sh");
    let root = Path::new(&root);
    let (mut stdio, mcp) = connect(root).await;
    let baseline = std::fs::read(root.join("project/src/lib.rs")).unwrap();
    let accepted = call(&mcp, "local_delegate_task", json!({
        "request_id": Uuid::new_v4(), "project_id": "fixture", "title": "Update answer()",
        "instruction": "Edit src/lib.rs using its absolute path. Only update the return expression of answer(). Use 41 for the first attempt and the value specified by revision feedback for later attempts. Finish after making the edit and give a short text reply.",
        "allowed_files": ["src/lib.rs"],
        "acceptance_criteria": ["Set answer() to the value requested for the current attempt without changing its tests."],
        "timeout_secs": 210
    })).await;
    let id = &accepted["task_id"];
    let parallel = call(&mcp, "local_delegate_task", json!({
        "request_id": Uuid::new_v4(), "project_id": "fixture", "title": "Update answer() independently",
        "instruction": "Edit src/lib.rs using its absolute path. Only update the return expression of answer(). Set its value to 42. Finish after making the edit and give a short text reply.",
        "allowed_files": ["src/lib.rs"],
        "acceptance_criteria": ["Set answer() to 42 without changing its tests."],
        "timeout_secs": 210
    })).await;
    let parallel_id = &parallel["task_id"];
    timeout(Duration::from_secs(45), async {
        loop {
            let first = call(&mcp, "local_get_task_status", json!({"task_id": id})).await;
            let second = call(
                &mcp,
                "local_get_task_status",
                json!({"task_id": parallel_id}),
            )
            .await;
            if first["state"] == "running" && second["state"] == "running" {
                break;
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("both Docker assignments must run at the same time");
    let db = sqlx::SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(root.join("data/tasks.sqlite"))
            .read_only(true),
    )
    .await
    .unwrap();
    let config = local_agent_mcp::config::Config::load(&root.join("config.toml")).unwrap();
    let secret = std::fs::read_to_string(root.join("secret")).unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let urls = async {
        let mut urls = Vec::new();
        for task in [id, parallel_id] {
            let session = session(&db, task).await;
            let message: String = sqlx::query_scalar(
                "SELECT message_id FROM attempts WHERE task_id = ? AND attempt = 1",
            )
            .bind(task.as_str().unwrap())
            .fetch_one(&db)
            .await
            .unwrap();
            urls.push(format!(
                "{}/api/session/{session}/message/{message}",
                config.opencode.base_url
            ));
        }
        urls
    }
    .await;
    timeout(Duration::from_secs(20), async {
        for url in urls {
            loop {
                let delivered = http
                    .get(&url)
                    .basic_auth("opencode", Some(secret.trim()))
                    .send()
                    .await;
                if delivered.is_ok_and(|response| response.status().is_success()) {
                    break;
                }
                sleep(Duration::from_millis(100)).await;
            }
        }
    })
    .await
    .expect("both task messages must be delivered before stopping the MCP");
    stdio.kill().await.unwrap();
    drop(mcp);
    let (mut stdio, mcp) = connect(root).await;
    let worktree_source = root
        .join("data/worktrees")
        .join(id.as_str().unwrap())
        .join("src/lib.rs");
    let original = std::str::from_utf8(&baseline).unwrap();
    let first = completed(&mcp, id).await;
    assert_eq!(first["state_at_completion"], "needs_revision", "{first}");
    assert_eq!(first["verification"][0]["status"], "failed", "{first}");
    let first_diff = call(
        &mcp,
        "local_get_task_diff",
        json!({"task_id": id, "attempt": 1}),
    )
    .await;
    assert!(
        first_diff["diff"].as_str().unwrap().contains("+    41\n"),
        "{first_diff}"
    );
    assert_eq!(
        std::fs::read_to_string(&worktree_source).unwrap(),
        original.replacen("    0\n", "    41\n", 1)
    );
    let parallel_result = completed(&mcp, parallel_id).await;
    assert_eq!(
        parallel_result["state_at_completion"], "ready_for_review",
        "{parallel_result}"
    );
    assert_eq!(
        parallel_result["verification"][0]["exit_code"], 0,
        "{parallel_result}"
    );

    assert_eq!(user_messages(&worker_db(root, parallel_id).await).await, 1);
    let first_session = session(&db, id).await;
    let revised = call(&mcp, "local_revise_task", json!({
        "request_id": Uuid::new_v4(), "task_id": id, "expected_attempt": 1,
        "feedback": "Use the edit tool to replace the existing answer() value 41 with 42. Then stop editing and reply DONE.",
        "acceptance_criteria_additions": ["answer() must return 42 after this revision."]
    })).await;
    assert_eq!(revised["attempt"], 2);
    let second = completed(&mcp, id).await;
    assert_eq!(
        second["state_at_completion"], "ready_for_review",
        "{second}"
    );
    assert_eq!(second["verification"][0]["exit_code"], 0, "{second}");
    assert_eq!(session(&db, id).await, first_session);
    let opencode = worker_db(root, id).await;
    let actual_sessions: Vec<String> = sqlx::query_scalar("SELECT id FROM session_v2")
        .fetch_all(&opencode)
        .await
        .unwrap();
    assert_eq!(
        actual_sessions.as_slice(),
        std::slice::from_ref(&first_session)
    );
    assert_eq!(
        std::fs::read_to_string(&worktree_source).unwrap(),
        original.replacen("    0\n", "    42\n", 1)
    );
    let actual_messages: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM session_message WHERE session_id = ? AND type = 'user' ORDER BY seq",
    )
    .bind(&first_session)
    .fetch_all(&opencode)
    .await
    .unwrap();
    let expected_messages: Vec<String> =
        sqlx::query_scalar("SELECT message_id FROM attempts WHERE task_id = ? ORDER BY attempt")
            .bind(id.as_str().unwrap())
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(actual_messages, expected_messages);
    let revision = call(
        &mcp,
        "local_get_task_diff",
        json!({
            "task_id": id, "attempt": 2, "compare_to": "previous_attempt", "path": "src/lib.rs"
        }),
    )
    .await;
    assert!(
        revision["diff"]
            .as_str()
            .unwrap()
            .contains("-    41\n+    42\n"),
        "{revision}"
    );
    assert_eq!(
        call(
            &mcp,
            "local_get_task_diff",
            json!({"task_id": id, "attempt": 1})
        )
        .await,
        first_diff
    );
    assert_eq!(
        std::fs::read(root.join("project/src/lib.rs")).unwrap(),
        baseline
    );
    let stopped = mcp.cancel().await;
    stopped.unwrap();
    assert!(
        timeout(Duration::from_secs(10), stdio.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    eprintln!(
        "Parallel tasks survived an MCP restart without duplicate delivery. The failed attempt was revised in {first_session}, passed isolated cargo test, and returned both diffs."
    );
}
