use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use rmcp::{RoleClient, ServiceExt, model::CallToolRequestParams, service::RunningService};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

#[derive(Default)]
struct MockState {
    session: Option<Value>,
    submissions: Vec<String>,
    hold_completion: bool,
}

#[derive(Clone, Default)]
struct OpenCode(Arc<Mutex<MockState>>);

impl Respond for OpenCode {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().unwrap();
        let path = request.url.path();
        let parts = path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        let method = request.method.as_str();
        let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
        let body = || request.body_json::<Value>().unwrap();
        match (method, parts.as_slice()) {
            ("GET", ["openapi.json"]) => ResponseTemplate::new(200).set_body_raw(
                include_str!("../schemas/opencode-v2.json"),
                "application/json",
            ),
            ("GET", ["api", "info"]) => ok(json!({"version": "2.5.0"})),
            ("GET", ["api", "location"]) => {
                let directory = request
                    .url
                    .query_pairs()
                    .find(|(name, _)| name == "location[directory]")
                    .unwrap()
                    .1;
                ok(json!({"directory": directory}))
            }
            ("GET", ["api", "model"]) => {
                ok(json!({"data": [{"providerID": "local", "id": "coder", "enabled": true}]}))
            }
            ("POST", ["api", "session"]) => {
                assert!(state.session.is_none());
                let mut session = body();
                session["outcome"] = json!("succeeded");
                state.session = Some(session.clone());
                ok(json!({"data": session}))
            }
            ("GET", ["api", "session", id]) => {
                let mut session = state.session.clone().unwrap();
                assert_eq!(session["id"], *id);
                if !state.submissions.is_empty() {
                    session["time"] = json!({"idle": 2 * state.submissions.len()});
                }
                ok(json!({"data": session}))
            }
            ("POST", ["api", "session", id, "prompt"]) => {
                let session = state.session.as_ref().unwrap();
                assert_eq!(session["id"], *id);
                let worktree = PathBuf::from(session["location"]["directory"].as_str().unwrap());
                let text = if state.submissions.is_empty() {
                    "first\n"
                } else {
                    "corrected\n"
                };
                fs::write(worktree.join("new-file.txt"), text).unwrap();
                let prompt = body();
                let id = prompt["id"].as_str().unwrap().to_owned();
                assert!(prompt.get("model").is_none());
                state.submissions.push(id.clone());
                ok(json!({"data": {"id": id}}))
            }
            ("GET", ["api", "session", _, "permission" | "form"]) => ok(json!({"data": []})),
            ("POST", ["api", "experimental", "session", _, "wait"]) => {
                if state.hold_completion {
                    ResponseTemplate::new(204).set_delay(Duration::from_secs(3))
                } else {
                    ResponseTemplate::new(204)
                }
            }
            ("GET", ["api", "session", _, "message", id]) => {
                let position = state
                    .submissions
                    .iter()
                    .position(|prompt| prompt == id)
                    .unwrap();
                ok(
                    json!({"data": {"id": id, "type": "user", "time": {"created": 2 * position + 1}}}),
                )
            }
            ("GET", ["api", "session", id, "message"]) => {
                let session = state.session.as_ref().unwrap();
                assert_eq!(session["id"], *id);
                let mut data = Vec::new();
                for (index, prompt) in state.submissions.iter().enumerate().rev() {
                    data.push(json!({"id": format!("msg_answer{index}"), "type": "assistant",
                        "model": session["model"], "agent": session["agent"], "content": [{"type": "text", "text": "self-report says tests passed"}]}));
                    data.push(json!({"id": prompt, "type": "user"}));
                }
                ok(json!({"data": data, "cursor": {}}))
            }
            ("POST", ["api", "session", _, "interrupt"]) => ok(json!({"interrupted": false})),
            _ => ResponseTemplate::new(404),
        }
    }
}

fn git(path: &Path, args: &[&str]) {
    let output = Command::new("/usr/bin/git")
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_config(root: &Path, repository: &Path, url: &str) -> PathBuf {
    let adapter = root.join("mock-sandbox");
    let socket_path = root.join("calls");
    let script = format!(
        r#"#!/usr/bin/python3
import json, pathlib, sys
action = sys.argv[1]
payload = json.load(sys.stdin)
if action == "probe":
    answer = {{"protocol": 1, "resume": True}}
elif action in ("assign", "resume"):
    answer = {{**payload, "worktree_read_only": False,
        "git_common_read_only": True, "workspace_only": True,
        "network_local_only": True, "worker_credentials_isolated": True,
        "project_config_disabled": True}}
elif action == "verify":
    state = pathlib.Path({state:?})
    first = not state.exists()
    state.touch()
    answer = {{"status": "failed" if first else "passed", "exit_code": 1 if first else 0, "duration_ms": 1}}
elif action == "quiesce":
    answer = {{"quiescent": True}}
else:
    raise ValueError(action)
print(json.dumps(answer))
"#,
        state = socket_path.display().to_string()
    );
    fs::write(&adapter, script).unwrap();
    fs::set_permissions(&adapter, fs::Permissions::from_mode(0o700)).unwrap();
    let contents = format!(
        r#"
[server]
data_dir = {data:?}
[opencode]
base_url = {url:?}
api_generation = "v2"
expected_version = "2.5.0"
agent = "worker"
credential_env = "MCP_TEST_OPENCODE"
[isolation]
mode = "managed_sandbox"
adapter = {adapter:?}
[models.coder]
provider_id = "local"
model_id = "coder"
[projects.sample]
root = {repository:?}
default_model = "coder"
verification_profile = "default"
[verification_profiles.default]
steps = [{{ name = "cargo-test", program = "cargo", args = ["test"], timeout_secs = 5, required = true }}]
"#,
        data = root.join("data").display().to_string(),
        adapter = adapter.display().to_string(),
        repository = repository.display().to_string(),
    );
    let file = root.join("config.toml");
    fs::write(&file, contents).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    file
}

async fn call(client: &RunningService<RoleClient, ()>, tool: &'static str, args: Value) -> Value {
    let response = client
        .call_tool(
            CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert_ne!(
        response.is_error,
        Some(true),
        "{:?}",
        response.structured_content
    );
    response.structured_content.unwrap()
}

async fn outcome(client: &RunningService<RoleClient, ()>, id: &Value) -> Value {
    timeout(Duration::from_secs(8), async {
        loop {
            let status = call(client, "local_get_task_status", json!({"task_id": id})).await;
            if matches!(
                status["state"].as_str(),
                Some(
                    "ready_for_review" | "needs_revision" | "failed" | "interrupted" | "cancelled"
                )
            ) {
                return call(client, "local_get_task_result", json!({"task_id": id})).await;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("task should finish")
}

async fn connect(config: &Path) -> (tokio::process::Child, RunningService<RoleClient, ()>) {
    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_local-agent-mcp"))
        .args(["--config"])
        .arg(config)
        .env("MCP_TEST_OPENCODE", "fixture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let client =
        ().serve((server.stdout.take().unwrap(), server.stdin.take().unwrap()))
            .await
            .unwrap();
    (server, client)
}

#[tokio::test]
async fn stdio_delegation_revision_and_immutable_patches() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repository = root.join("project");
    fs::create_dir(&repository).unwrap();
    fs::write(repository.join("main.txt"), "baseline\n").unwrap();
    git(&repository, &["init", "-q", "--template="]);
    git(&repository, &["add", "."]);
    git(
        &repository,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "Baseline",
        ],
    );

    let mock = MockServer::start().await;
    let opencode = OpenCode::default();
    Mock::given(|_: &Request| true)
        .respond_with(opencode.clone())
        .mount(&mock)
        .await;
    let config = write_config(&root, &repository, &mock.uri());

    opencode.0.lock().unwrap().hold_completion = true;
    let (mut server, client) = connect(&config).await;
    let names = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 11);

    let request = json!({"request_id": Uuid::new_v4(), "project_id": "sample", "title": "Test",
        "instruction": "Create a text file.", "allowed_files": ["new-file.txt"],
        "acceptance_criteria": ["Create a new file"]});
    let queued = call(&client, "local_delegate_task", request.clone()).await;
    let id = &queued["task_id"];
    assert_eq!(queued["state"], "queued");
    assert_eq!(
        call(&client, "local_delegate_task", request).await["task_id"],
        *id
    );

    timeout(Duration::from_secs(5), async {
        while opencode.0.lock().unwrap().submissions.is_empty() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        call(&client, "local_get_task_status", json!({"task_id": id})).await["state"],
        "running"
    );
    // SIGKILL preserves the remote session and skips the MCP shutdown reconciliation.
    server.kill().await.unwrap();
    drop(client);
    opencode.0.lock().unwrap().hold_completion = false;
    let (mut server, client) = connect(&config).await;

    let first = outcome(&client, id).await;
    assert_eq!(first["state_at_completion"], "needs_revision", "{first}");
    assert_eq!(first["verification"][0]["status"], "failed");
    assert_eq!(opencode.0.lock().unwrap().submissions.len(), 1);
    let first_diff = call(
        &client,
        "local_get_task_diff",
        json!({"task_id": id, "attempt": 1}),
    )
    .await;
    assert!(first_diff["diff"].as_str().unwrap().contains("+first"));
    assert!(!repository.join("new-file.txt").exists());

    let revised = call(&client, "local_revise_task", json!({
        "request_id": Uuid::new_v4(), "task_id": id, "expected_attempt": 1, "feedback": "Fix the test."
    })).await;
    assert_eq!(revised["attempt"], 2);
    let second = outcome(&client, id).await;
    assert_eq!(
        second["state_at_completion"], "ready_for_review",
        "{second}"
    );
    let previous = call(
        &client,
        "local_get_task_diff",
        json!({
            "task_id": id, "attempt": 2, "compare_to": "previous_attempt", "path": "new-file.txt"
        }),
    )
    .await;
    assert!(
        previous["diff"]
            .as_str()
            .unwrap()
            .contains("-first\n+corrected")
    );
    assert_eq!(
        call(
            &client,
            "local_get_task_diff",
            json!({"task_id": id, "attempt": 1})
        )
        .await,
        first_diff
    );
    assert_eq!(opencode.0.lock().unwrap().submissions.len(), 2);

    let projects = call(&client, "local_list_projects", json!({})).await;
    assert_eq!(projects["projects"][0]["project_id"], "sample");
    assert!(projects["projects"][0].get("root").is_none());
    let models = call(&client, "local_list_models", json!({})).await;
    assert_eq!(models["models"][0]["availability"], "available");
    let listed = call(&client, "local_list_tasks", json!({"project_id": "sample"})).await;
    assert_eq!(listed["tasks"][0]["task_id"], *id);
    assert_eq!(
        call(
            &client,
            "local_finalize_task",
            json!({
                "task_id": id, "expected_attempt": 2, "decision": "accepted"
            })
        )
        .await["state"],
        "finalized"
    );
    for _ in 0..2 {
        assert_eq!(
            call(
                &client,
                "local_cleanup_task",
                json!({"task_id": id, "confirm": true})
            )
            .await["cleaned"],
            true
        );
    }
    assert_eq!(
        call(
            &client,
            "local_get_task_diff",
            json!({"task_id": id, "attempt": 1})
        )
        .await,
        first_diff
    );
    assert!(
        !root
            .join("data/worktrees")
            .join(id.as_str().unwrap())
            .exists()
    );
    client.cancel().await.unwrap();
    assert!(
        timeout(Duration::from_secs(5), server.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
