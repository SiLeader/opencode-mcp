use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    artifact::Comparison,
    domain::task::{MAX_TIMEOUT_SECS, Mode, TaskSpec},
};

#[derive(Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delegate {
    /// A new UUID. Reuse it only to retry the same request.
    pub request_id: Uuid,
    pub project_id: String,
    #[schemars(length(min = 1, max = 200))]
    pub title: String,
    #[schemars(length(min = 1, max = 32768))]
    /// Everything the worker needs to know; it cannot see this conversation.
    pub instruction: String,
    #[serde(default)]
    pub mode: Mode,
    /// Alias from local_list_models. Defaults to the project's model.
    pub model: Option<String>,
    /// HEAD or a full commit SHA.
    #[serde(default = "head")]
    pub base_commit: String,
    #[serde(default)]
    #[schemars(length(max = 100))]
    /// Repository-relative paths or globs (`*` stays within a directory, `**` does not) that
    /// the worker may change.
    pub allowed_files: Vec<String>,
    #[serde(default)]
    #[schemars(length(max = 32))]
    pub constraints: Vec<String>,
    #[schemars(length(min = 1, max = 32))]
    pub acceptance_criteria: Vec<String>,
    pub verification_profile: Option<String>,
    #[serde(default = "task_timeout")]
    #[schemars(range(min = 30, max = MAX_TIMEOUT_SECS))]
    /// Limit for the worker's part of one attempt; the checks that follow have their own limits.
    /// Omit it unless the user asks for another limit: local models can be slow, and reaching
    /// the limit ends the task.
    pub timeout_secs: u64,
    #[serde(default = "max_attempts")]
    #[schemars(range(min = 1, max = 5))]
    /// Includes the first attempt.
    pub max_attempts: u32,
}

fn head() -> String {
    "HEAD".into()
}
const fn task_timeout() -> u64 {
    3600
}
const fn max_attempts() -> u32 {
    3
}
const fn page_size() -> usize {
    8192
}

impl From<Delegate> for TaskSpec {
    fn from(input: Delegate) -> Self {
        Self {
            project_id: input.project_id,
            title: input.title,
            instruction: input.instruction,
            mode: input.mode,
            model: input.model.unwrap_or_default(),
            base_commit: input.base_commit,
            allowed_files: input.allowed_files,
            constraints: input.constraints,
            acceptance_criteria: input.acceptance_criteria,
            verification_profile: input.verification_profile.unwrap_or_default(),
            timeout_secs: input.timeout_secs,
            max_attempts: input.max_attempts,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Status {
    pub task_id: Uuid,
    #[serde(default)]
    #[schemars(range(max = 30))]
    pub wait_secs: u64,
    /// Return at once if the task's revision already differs from this one.
    pub known_revision: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaskResult {
    pub task_id: Uuid,
    pub attempt: Option<u32>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Diff {
    pub task_id: Uuid,
    #[schemars(range(min = 1))]
    pub attempt: u32,
    pub path: Option<String>,
    pub cursor: Option<String>,
    #[serde(default = "page_size")]
    #[schemars(range(min = 1024, max = 32768))]
    pub max_bytes: usize,
    #[serde(default)]
    pub compare_to: Comparison,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Revise {
    pub request_id: Uuid,
    pub task_id: Uuid,
    pub expected_attempt: u32,
    #[schemars(length(min = 1, max = 32768))]
    pub feedback: String,
    #[serde(default)]
    #[schemars(length(max = 32))]
    pub acceptance_criteria_additions: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Cancel {
    pub task_id: Uuid,
    #[schemars(length(max = 1024))]
    pub reason: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTasks {
    pub project_id: Option<String>,
    pub state: Option<crate::domain::task::State>,
    pub cursor: Option<String>,
    #[serde(default = "list_limit")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: u32,
}

const fn list_limit() -> u32 {
    20
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Finalize {
    pub task_id: Uuid,
    pub expected_attempt: u32,
    pub decision: crate::domain::task::Decision,
    pub note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Cleanup {
    pub task_id: Uuid,
    /// Must be true.
    pub confirm: bool,
    /// Also delete changes that were not preserved as a patch.
    #[serde(default)]
    pub discard: bool,
}
