CREATE TABLE tasks (
    seq        INTEGER PRIMARY KEY,
    title      TEXT    NOT NULL,
    prompt     TEXT    NOT NULL,
    scope      TEXT    NOT NULL,           -- JSON array of strings
    state      TEXT    NOT NULL,
    created_ms INTEGER NOT NULL
);

CREATE TABLE runs (
    id               TEXT    PRIMARY KEY,
    task_seq         INTEGER NOT NULL REFERENCES tasks(seq),
    profile          TEXT    NOT NULL,
    state            TEXT    NOT NULL,
    verify_passed    INTEGER,
    failure_kind     TEXT,
    retry_after_secs INTEGER,
    worktree         TEXT,
    branch           TEXT,
    base_commit      TEXT,
    supervisor_pid   INTEGER,
    agent_pgid       INTEGER,
    heartbeat_ms     INTEGER,
    abort_requested  INTEGER NOT NULL DEFAULT 0,
    exit_code        INTEGER,
    started_ms       INTEGER NOT NULL,
    ended_ms         INTEGER
);

CREATE INDEX runs_task_idx ON runs(task_seq);
CREATE INDEX runs_profile_active_idx ON runs(profile) WHERE ended_ms IS NULL;
