CREATE TABLE requests (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id     TEXT    NOT NULL REFERENCES runs(id),
    kind       TEXT    NOT NULL,
    summary    TEXT    NOT NULL,
    detail     TEXT    NOT NULL,          -- JSON
    state      TEXT    NOT NULL,
    answer     TEXT,
    created_ms INTEGER NOT NULL,
    decided_ms INTEGER
);
CREATE INDEX requests_pending_idx ON requests(run_id) WHERE state = 'pending';
CREATE TABLE profile_status (
    profile    TEXT    PRIMARY KEY,
    status     TEXT    NOT NULL,
    until_ms   INTEGER,
    reason     TEXT    NOT NULL,
    updated_ms INTEGER NOT NULL
);
ALTER TABLE tasks ADD COLUMN picked_run TEXT;
ALTER TABLE tasks ADD COLUMN conflict INTEGER NOT NULL DEFAULT 0;
