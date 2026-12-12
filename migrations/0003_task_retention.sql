CREATE TABLE artifact_expirations (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    expired_at TEXT NOT NULL,
    files_removed_at TEXT
) STRICT;

CREATE TABLE cancellation_requests (
    task_id TEXT NOT NULL REFERENCES tasks(task_id),
    revision INTEGER NOT NULL,
    reason TEXT NOT NULL,
    PRIMARY KEY (task_id, revision),
    FOREIGN KEY (task_id, revision) REFERENCES state_events(task_id, revision)
) STRICT;

CREATE TABLE execution_stops (
    task_id TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    confirmed_at TEXT NOT NULL,
    PRIMARY KEY (task_id, attempt),
    FOREIGN KEY (task_id, attempt) REFERENCES attempts(task_id, attempt)
) STRICT;
