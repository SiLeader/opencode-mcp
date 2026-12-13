use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use rmcp::{RoleClient, ServiceExt, model::CallToolRequestParams, service::RunningService};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

type Client = RunningService<RoleClient, ()>;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    project: PathBuf,
}

fn git(path: &Path, args: &[&str]) {
    let output = Command::new("/usr/bin/git")
        .arg("-C")
        .arg(path)
        .args(["-c", "user.name=Fixture"])
        .args(["-c", "user.email=fixture@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

impl Fixture {
    fn new() -> Self {
        let temp = TempDir::new().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project = root.join("project");
        for directory in ["project", "state", "home/.config/git"] {
            fs::create_dir_all(root.join(directory)).unwrap();
        }
        fs::write(root.join("home/.config/git/ignore"), "personal.txt\n").unwrap();
        fs::write(project.join("answer.txt"), "0\n").unwrap();
        fs::write(project.join(".gitignore"), "build/\n").unwrap();
        fs::write(
            project.join("check.sh"),
            "touch created-by-check\nif [ -e stray.txt ]; then echo STRAY; exit 1; fi\n\
             echo \"got $(cat answer.txt)\" >&2\ngrep -q 42 answer.txt\n",
        )
        .unwrap();
        git(&project, &["init", "-q", "--template="]);
        git(&project, &["add", "."]);
        git(&project, &["commit", "-qm", "Base"]);

        let opencode = root.join("opencode");
        fs::write(&opencode, include_str!("fixtures/fake-opencode.py")).unwrap();
        fs::set_permissions(&opencode, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            root.join("config.toml"),
            format!(
                r#"
[opencode]
binary = {opencode:?}
[models.coder]
provider_id = "any"
model_id = "org/coder"
[projects.sample]
root = {project:?}
verification_profile = "check"
[verification_profiles.check]
steps = [{{ name = "check", program = "sh", args = ["check.sh"], timeout_secs = 5, required = true }}]
"#
            ),
        )
        .unwrap();
        Self {
            _temp: temp,
            root,
            project,
        }
    }

    async fn connect(&self) -> (tokio::process::Child, Client) {
        let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_local-agent-mcp"))
            .arg("--config")
            .arg(self.root.join("config.toml"))
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", self.root.join("home"))
            .env("FAKE_OPENCODE_STATE", self.root.join("state"))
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

    fn state(&self, name: &str) -> String {
        fs::read_to_string(self.root.join("state").join(name)).unwrap()
    }

    async fn opencode_stops(&self) {
        let pids = self.state("pids");
        timeout(Duration::from_secs(8), async {
            for pid in pids.lines() {
                while Command::new("/bin/kill")
                    .args(["-0", pid])
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success()
                {
                    sleep(Duration::from_millis(50)).await;
                }
            }
        })
        .await
        .expect("OpenCode must not outlive the server");
    }
}

async fn call(client: &Client, tool: &'static str, args: Value) -> Value {
    let response = client
        .call_tool(
            CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    assert!(!response.content.is_empty());
    let value = response.structured_content.unwrap();
    assert_ne!(response.is_error, Some(true), "{value}");
    value
}

fn request(instruction: &str, files: Value) -> Value {
    let mut request = json!({"request_id": Uuid::new_v4(), "project_id": "sample", "title": "Answer",
        "instruction": instruction, "acceptance_criteria": ["answer.txt contains 42"]});
    if !files.is_null() {
        request["allowed_files"] = files;
    }
    request
}

async fn delegate(client: &Client, instruction: &str, files: Value) -> Value {
    call(client, "local_delegate_task", request(instruction, files)).await
}

async fn wait_for(client: &Client, id: &Value, state: &str) {
    timeout(Duration::from_secs(10), async {
        loop {
            let status = call(client, "local_get_task_status", json!({"task_id": id})).await;
            if status["state"] == state {
                return;
            }
            assert!(
                !["failed", "timed_out", "interrupted"]
                    .contains(&status["state"].as_str().unwrap()),
                "{status}"
            );
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("task should become {state}"));
}

async fn result(client: &Client, id: &Value) -> Value {
    call(client, "local_get_task_result", json!({"task_id": id})).await
}

#[tokio::test]
async fn failed_checks_reach_both_agents_and_only_permitted_changes_are_returned() {
    let fixture = Fixture::new();
    let (mut server, client) = fixture.connect().await;
    let data = fixture
        .root
        .join("home/.local/state/local-agent-mcp/instance-0");

    fs::write(fixture.project.join("personal.txt"), "globally ignored\n").unwrap();
    assert_eq!(client.list_all_tools().await.unwrap().len(), 11);
    let request = request("stray", json!(["answer.txt"]));
    let task = call(&client, "local_delegate_task", request.clone()).await;
    assert!(task.get("warning").is_none(), "{task}");
    let id = &task["task_id"];
    let repeated = call(&client, "local_delegate_task", request).await;
    assert_eq!(repeated["task_id"], *id);
    wait_for(&client, id, "needs_revision").await;

    let first = result(&client, id).await;
    assert_eq!(first["changed_files"].as_array().unwrap().len(), 1);
    assert_eq!(first["removed_out_of_scope"], json!(["stray.txt"]));
    assert_eq!(first["verification"][0]["exit_code"], 1);
    // The check ran without the stray file, on exactly what the patch contains.
    assert_eq!(first["failed_check_output"][0]["stderr_tail"], "got 41\n");
    assert_eq!(first["failed_check_output"][0]["stdout_tail"], "");
    let first_diff = json!({"task_id": id, "attempt": 1});
    let diff = call(&client, "local_get_task_diff", first_diff.clone()).await;
    assert!(diff["diff"].as_str().unwrap().contains("-0\n+41"));
    let permissions: Value = serde_json::from_str(&fixture.state("permissions")).unwrap();
    assert!(
        permissions
            .as_array()
            .unwrap()
            .contains(&json!({"action": "edit", "resource": "answer.txt", "effect": "allow"}))
    );

    call(
        &client,
        "local_revise_task",
        json!({"request_id": Uuid::new_v4(), "task_id": id, "expected_attempt": 1, "feedback": "Fix it"}),
    )
    .await;
    wait_for(&client, id, "ready_for_review").await;
    let prompts = fixture.state("prompts");
    let prompt: Value = serde_json::from_str(prompts.lines().last().unwrap()).unwrap();
    assert_eq!(
        prompt["failed_checks_of_previous_attempt"][0]["stderr_excerpt"],
        "got 41\n"
    );

    let previous = call(
        &client,
        "local_get_task_diff",
        json!({"task_id": id, "attempt": 2, "compare_to": "previous_attempt", "path": "answer.txt"}),
    )
    .await;
    assert!(previous["diff"].as_str().unwrap().contains("-41\n+42"));
    let projects = call(&client, "local_list_projects", json!({})).await;
    assert_eq!(projects["projects"][0]["project_id"], "sample");
    assert!(projects["projects"][0].get("root").is_none());
    let models = call(&client, "local_list_models", json!({})).await;
    assert_eq!(models["models"][0]["availability"], "available");
    let listed = call(&client, "local_list_tasks", json!({"project_id": "sample"})).await;
    assert_eq!(listed["tasks"][0]["task_id"], *id);

    let second = result(&client, id).await;
    assert!(second.get("failed_check_output").is_none());
    assert_eq!(
        fs::read_to_string(fixture.project.join("answer.txt")).unwrap(),
        "0\n"
    );
    git(
        &fixture.project,
        &["apply", second["patch_path"].as_str().unwrap()],
    );
    assert_eq!(
        fs::read_to_string(fixture.project.join("answer.txt")).unwrap(),
        "42\n"
    );

    call(
        &client,
        "local_finalize_task",
        json!({"task_id": id, "expected_attempt": 2, "decision": "accepted"}),
    )
    .await;
    for _ in 0..2 {
        let cleanup = json!({"task_id": id, "confirm": true});
        let cleaned = call(&client, "local_cleanup_task", cleanup).await;
        assert_eq!(cleaned["cleaned"], true);
    }
    // Patches do not change, and outlive the worktree.
    assert_eq!(call(&client, "local_get_task_diff", first_diff).await, diff);
    for directory in ["worktrees", "quarantine"] {
        assert_eq!(fs::read_dir(data.join(directory)).unwrap().count(), 0);
    }

    // Uncommitted changes, here the applied patch, do not block the next task.
    let next = delegate(&client, "write", Value::Null).await;
    assert!(next["warning"].is_string());
    wait_for(&client, &next["task_id"], "needs_revision").await;

    client.cancel().await.unwrap();
    assert!(server.wait().await.unwrap().success());
    fixture.opencode_stops().await;
}

#[tokio::test]
async fn sessions_run_side_by_side_and_cancelled_work_is_preserved() {
    let fixture = Fixture::new();
    let (mut first_server, first) = fixture.connect().await;
    let (mut second_server, second) = fixture.connect().await;

    let task = delegate(&first, "hang", Value::Null).await;
    let id = &task["task_id"];
    wait_for(&first, id, "running").await;
    let other = delegate(&second, "write", Value::Null).await;
    wait_for(&second, &other["task_id"], "needs_revision").await;
    while fixture.state("prompts").lines().count() < 2 {
        sleep(Duration::from_millis(20)).await;
    }

    call(&first, "local_cancel_task", json!({"task_id": id})).await;
    wait_for(&first, id, "cancelled").await;
    let cancelled = result(&first, id).await;
    assert_eq!(cancelled["changed_files"][0]["path"], "answer.txt");
    let diff = call(
        &first,
        "local_get_task_diff",
        json!({"task_id": id, "attempt": 1}),
    )
    .await;
    assert!(diff["diff"].as_str().unwrap().contains("+41"));
    call(
        &first,
        "local_cleanup_task",
        json!({"task_id": id, "confirm": true}),
    )
    .await;

    // Even a killed server takes its OpenCode process with it.
    first_server.kill().await.unwrap();
    second_server.kill().await.unwrap();
    fixture.opencode_stops().await;
}

#[tokio::test]
async fn the_time_limit_stops_the_worker_but_not_the_checks() {
    let fixture = Fixture::new();
    let config = fixture.root.join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    let slow = text.replace(
        r#"args = ["check.sh"], timeout_secs = 5"#,
        r#"args = ["-c", "sleep 32"], timeout_secs = 60"#,
    );
    assert_ne!(slow, text);
    fs::write(&config, slow).unwrap();
    let (_first_server, first) = fixture.connect().await;
    let (_second_server, second) = fixture.connect().await;

    let limited = |instruction| {
        let mut request = request(instruction, Value::Null);
        request["timeout_secs"] = json!(30);
        request
    };
    let hanging = call(&first, "local_delegate_task", limited("hang")).await;
    let checked = call(&second, "local_delegate_task", limited("write")).await;
    for (client, task, expected) in [
        (&first, hanging, "timed_out"),
        (&second, checked, "ready_for_review"),
    ] {
        let id = &task["task_id"];
        let status = timeout(Duration::from_secs(50), async {
            loop {
                let status = call(client, "local_get_task_status", json!({"task_id": id})).await;
                if status["result_available"] == true {
                    return status;
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(status["state"], expected);
        let result = result(client, id).await;
        assert_eq!(result["changed_files"][0]["path"], "answer.txt");
    }
}

#[tokio::test]
async fn work_interrupted_by_a_crash_is_preserved_and_not_resubmitted() {
    let fixture = Fixture::new();
    let (mut server, client) = fixture.connect().await;
    let task = delegate(&client, "hang", Value::Null).await;
    let id = &task["task_id"];
    wait_for(&client, id, "running").await;
    while !fixture.root.join("state/prompts").exists() {
        sleep(Duration::from_millis(20)).await;
    }
    server.kill().await.unwrap();
    drop(client);
    fixture.opencode_stops().await;

    let (_server, client) = fixture.connect().await;
    timeout(Duration::from_secs(10), async {
        while call(&client, "local_get_task_status", json!({"task_id": id})).await["state"]
            != "interrupted"
        {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let interrupted = result(&client, id).await;
    assert_eq!(interrupted["changed_files"][0]["path"], "answer.txt");
    assert_eq!(fixture.state("prompts").lines().count(), 1);
    let cleanup = json!({"task_id": id, "confirm": true});
    call(&client, "local_cleanup_task", cleanup).await;
}

#[tokio::test]
async fn opencode_is_restarted_after_a_crash() {
    let fixture = Fixture::new();
    let (mut server, client) = fixture.connect().await;
    for crash in 1..=2 {
        let task = delegate(&client, "hang", Value::Null).await;
        let id = &task["task_id"];
        wait_for(&client, id, "running").await;
        timeout(Duration::from_secs(5), async {
            while !fs::read_to_string(fixture.root.join("state/prompts"))
                .is_ok_and(|prompts| prompts.lines().count() > 2 * (crash - 1))
            {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let pids = fixture.state("pids");
        assert_eq!(pids.lines().count(), crash);
        assert!(
            Command::new("/bin/kill")
                .args(["-KILL", pids.lines().last().unwrap()])
                .status()
                .unwrap()
                .success()
        );
        wait_for(&client, id, "interrupted").await;
        let interrupted = result(&client, id).await;
        assert_eq!(interrupted["changed_files"][0]["path"], "answer.txt");

        // The same connection keeps working.
        let next = delegate(&client, "write", Value::Null).await;
        wait_for(&client, &next["task_id"], "needs_revision").await;
    }

    // Tasks wait while OpenCode cannot be started, and run once it can.
    let binary = fixture.root.join("opencode");
    let moved = fixture.root.join("opencode.moved");
    fs::rename(&binary, &moved).unwrap();
    let pids = fixture.state("pids");
    Command::new("/bin/kill")
        .args(["-KILL", pids.lines().last().unwrap()])
        .status()
        .unwrap();
    sleep(Duration::from_millis(500)).await;
    let waiting = delegate(&client, "write", Value::Null).await;
    let id = &waiting["task_id"];
    let status = call(&client, "local_get_task_status", json!({"task_id": id})).await;
    assert_eq!(status["state"], "queued");
    assert!(status["warning"].is_string(), "{status}");
    fs::rename(&moved, &binary).unwrap();
    wait_for(&client, id, "needs_revision").await;

    client.cancel().await.unwrap();
    assert!(server.wait().await.unwrap().success());
    fixture.opencode_stops().await;
}

#[tokio::test]
async fn a_task_that_cannot_be_stopped_does_not_block_the_server() {
    let fixture = Fixture::new();
    let (mut server, client) = fixture.connect().await;
    let task = delegate(&client, "hang", Value::Null).await;
    let id = &task["task_id"];
    wait_for(&client, id, "running").await;
    let broken = fixture.root.join("state/broken-interrupt");
    fs::write(&broken, "").unwrap();
    call(&client, "local_cancel_task", json!({"task_id": id})).await;
    wait_for(&client, id, "interrupted").await;
    server.kill().await.unwrap();
    drop(client);

    let (_server, client) = fixture.connect().await;
    let next = delegate(&client, "write", Value::Null).await;
    wait_for(&client, &next["task_id"], "needs_revision").await;
    // It can still be cleaned up once its stop is confirmed.
    fs::remove_file(broken).unwrap();
    let cleanup = json!({"task_id": id, "confirm": true, "discard": true});
    call(&client, "local_cleanup_task", cleanup).await;
}
