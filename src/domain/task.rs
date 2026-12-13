use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{Error, Result};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Edit,
    ReadOnly,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Preparing,
    Running,
    Verifying,
    ReadyForReview,
    NeedsRevision,
    Failed,
    Cancelling,
    Cancelled,
    TimedOut,
    Interrupted,
    Finalized,
}

impl State {
    pub const fn permits(self, next: Self) -> bool {
        use State::*;
        matches!(
            (self, next),
            (Queued, Preparing | Cancelled | TimedOut)
                | (Preparing, Running | Failed | Cancelling | Interrupted)
                | (Running, Verifying | Failed | Cancelling | Interrupted)
                | (
                    Verifying,
                    ReadyForReview | NeedsRevision | Failed | Cancelling | Interrupted
                )
                | (Cancelling, Cancelled | TimedOut | Interrupted)
                | (ReadyForReview | NeedsRevision, Queued | Finalized)
                | (Failed | Cancelled | TimedOut | Interrupted, Finalized)
        )
    }

    pub const fn active(self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Running | Self::Verifying | Self::Cancelling
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Verifying => "verifying",
            Self::ReadyForReview => "ready_for_review",
            Self::NeedsRevision => "needs_revision",
            Self::Failed => "failed",
            Self::Cancelling => "cancelling",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
            Self::Finalized => "finalized",
        }
    }
}

impl FromStr for State {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        serde_json::from_value(serde_json::Value::String(value.to_owned()))
            .map_err(|_| Error::internal())
    }
}

pub const MAX_TIMEOUT_SECS: u64 = 4 * 60 * 60;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskSpec {
    pub project_id: String,
    pub title: String,
    pub instruction: String,
    pub mode: Mode,
    pub model: String,
    pub base_commit: String,
    pub allowed_files: Vec<String>,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub verification_profile: String,
    pub timeout_secs: u64,
    pub max_attempts: u32,
}

#[derive(Clone, Debug)]
pub struct Task {
    pub task_id: Uuid,
    pub state: State,
    pub revision: i64,
    pub attempt: u32,
    pub updated_at: String,
    pub(crate) enqueued_at: String,
    pub spec: TaskSpec,
    pub session_id: String,
}

#[cfg(test)]
mod tests {
    use super::State::*;

    #[test]
    fn cancellation_requires_confirmation_and_active_attempts_cannot_restart() {
        for state in [Preparing, Running, Verifying] {
            assert!(state.permits(Cancelling));
            assert!(!state.permits(Cancelled));
            assert!(!state.permits(Queued));
        }
        assert!(Cancelling.permits(Interrupted));
        assert!(Cancelling.permits(Cancelled));
        assert!(!Interrupted.permits(Queued));
        assert!(NeedsRevision.permits(Queued));
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Accepted,
    Rejected,
}

impl Decision {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
        }
    }
}
