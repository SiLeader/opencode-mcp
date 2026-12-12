use std::sync::Arc;

use rmcp::{
    ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
};
use serde::Serialize;

use super::dto::*;
use crate::{
    application::{TaskService, fingerprint},
    artifact::PageQuery,
    error::{Error, Result as AppResult},
};

#[derive(Clone)]
pub struct DelegationServer {
    service: Arc<TaskService>,
}

impl DelegationServer {
    pub fn new(service: Arc<TaskService>) -> Self {
        Self { service }
    }
}

fn response<T: Serialize>(result: AppResult<T>) -> CallToolResult {
    match result.and_then(|value| serde_json::to_value(value).map_err(|_| Error::internal())) {
        Ok(value) => {
            let mut result = CallToolResult::structured(value);
            result.content.clear();
            result
        }
        Err(error) => CallToolResult::structured_error(serde_json::json!(error)),
    }
}

#[tool_router]
impl DelegationServer {
    #[tool(description = "Queue work for an approved local coding agent.")]
    async fn local_delegate_task(&self, Parameters(input): Parameters<Delegate>) -> CallToolResult {
        if let Err(error) = fingerprint(&input) {
            return response::<()>(Err(error));
        }
        response(self.service.enqueue(input.request_id, input.into()).await)
    }

    #[tool(description = "Read task status and optionally wait briefly for a revision change.")]
    async fn local_get_task_status(&self, Parameters(input): Parameters<Status>) -> CallToolResult {
        response(
            self.service
                .status(input.task_id, input.wait_secs, input.known_revision)
                .await,
        )
    }

    #[tool(description = "Read the independent verification and result of a completed attempt.")]
    async fn local_get_task_result(
        &self,
        Parameters(input): Parameters<TaskResult>,
    ) -> CallToolResult {
        response(self.service.result(input.task_id, input.attempt).await)
    }

    #[tool(description = "Read an immutable, paginated patch for a completed attempt.")]
    async fn local_get_task_diff(&self, Parameters(input): Parameters<Diff>) -> CallToolResult {
        response(
            self.service
                .diff(PageQuery {
                    task: input.task_id,
                    attempt: input.attempt,
                    comparison: input.compare_to,
                    path: input.path,
                    cursor: input.cursor,
                    max_bytes: input.max_bytes,
                })
                .await,
        )
    }

    #[tool(description = "Queue a revision in the existing session using the original task scope.")]
    async fn local_revise_task(&self, Parameters(input): Parameters<Revise>) -> CallToolResult {
        response(
            self.service
                .revise(
                    input.request_id,
                    input.task_id,
                    input.expected_attempt,
                    input.feedback,
                    input.acceptance_criteria_additions,
                )
                .await,
        )
    }

    #[tool(description = "Request that a queued or running task stop.")]
    async fn local_cancel_task(&self, Parameters(input): Parameters<Cancel>) -> CallToolResult {
        response(
            self.service
                .cancel(input.task_id, input.reason.as_deref())
                .await,
        )
    }

    #[tool(description = "List registered projects and verification profiles.")]
    async fn local_list_projects(&self, Parameters(_): Parameters<Empty>) -> CallToolResult {
        response(Ok(self.service.list_projects()))
    }

    #[tool(description = "List approved models and current availability.")]
    async fn local_list_models(&self, Parameters(_): Parameters<Empty>) -> CallToolResult {
        response(Ok(self.service.list_models().await))
    }

    #[tool(description = "List tasks using a stable cursor and optional filters.")]
    async fn local_list_tasks(&self, Parameters(input): Parameters<ListTasks>) -> CallToolResult {
        response(
            self.service
                .list_tasks(input.project_id, input.state, input.cursor, input.limit)
                .await,
        )
    }

    #[tool(description = "Record a review decision for the expected attempt.")]
    async fn local_finalize_task(&self, Parameters(input): Parameters<Finalize>) -> CallToolResult {
        response(
            self.service
                .finalize(
                    input.task_id,
                    input.expected_attempt,
                    input.decision,
                    input.note.as_deref(),
                )
                .await,
        )
    }

    #[tool(description = "Remove the managed worktree for a stopped task after confirmation.")]
    async fn local_cleanup_task(&self, Parameters(input): Parameters<Cleanup>) -> CallToolResult {
        response(self.service.cleanup(input.task_id, input.confirm).await)
    }
}

#[tool_handler]
impl ServerHandler for DelegationServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        )
    }
}
