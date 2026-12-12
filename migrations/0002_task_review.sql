CREATE TABLE task_reviews (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    attempt INTEGER NOT NULL,
    decision TEXT NOT NULL CHECK (decision IN ('accepted', 'rejected')),
    note TEXT,
    recorded_at TEXT NOT NULL,
    FOREIGN KEY (task_id, attempt) REFERENCES attempts(task_id, attempt)
) STRICT;

CREATE TABLE workspace_cleanup (
    task_id TEXT PRIMARY KEY REFERENCES tasks(task_id),
    recorded_at TEXT NOT NULL
) STRICT;
