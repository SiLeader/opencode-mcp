CREATE TABLE tasks (
    task_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    spec TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN (
        'queued', 'preparing', 'running', 'verifying', 'ready_for_review',
        'needs_revision', 'failed', 'cancelling', 'cancelled', 'timed_out',
        'interrupted', 'finalized'
    )),
    revision INTEGER NOT NULL CHECK (revision > 0),
    attempt INTEGER NOT NULL CHECK (attempt BETWEEN 1 AND 5),
    session_id TEXT NOT NULL UNIQUE,
    enqueued_at TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
) STRICT;

CREATE TABLE attempts (
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    attempt INTEGER NOT NULL CHECK (attempt BETWEEN 1 AND 5),
    message_id TEXT NOT NULL UNIQUE,
    feedback TEXT,
    acceptance_criteria_additions TEXT NOT NULL,
    state_at_completion TEXT,
    result TEXT,
    PRIMARY KEY (task_id, attempt)
) STRICT;

CREATE TABLE artifacts (
    task_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    comparison TEXT NOT NULL CHECK (comparison IN ('baseline', 'previous_attempt')),
    bytes INTEGER NOT NULL CHECK (bytes >= 0),
    sha256 TEXT NOT NULL,
    PRIMARY KEY (task_id, attempt, comparison),
    FOREIGN KEY (task_id, attempt) REFERENCES attempts(task_id, attempt)
) STRICT;

CREATE TABLE verification_results (
    task_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    step_index INTEGER NOT NULL CHECK (step_index >= 0),
    result TEXT NOT NULL,
    PRIMARY KEY (task_id, attempt, step_index),
    FOREIGN KEY (task_id, attempt) REFERENCES attempts(task_id, attempt)
) STRICT;

CREATE TABLE idempotency_keys (
    request_id TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    task_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    FOREIGN KEY (task_id, attempt) REFERENCES attempts(task_id, attempt)
) STRICT;

CREATE TABLE state_events (
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    revision INTEGER NOT NULL,
    attempt INTEGER NOT NULL,
    state TEXT NOT NULL,
    recorded_at TEXT NOT NULL,
    PRIMARY KEY (task_id, revision),
    FOREIGN KEY (task_id, attempt) REFERENCES attempts(task_id, attempt)
) STRICT;

CREATE INDEX tasks_queue ON tasks(state, enqueued_at, task_id);
CREATE INDEX tasks_project_state ON tasks(project_id, state, created_at);
