CREATE TABLE plans (
    seq          INTEGER PRIMARY KEY,
    goal         TEXT    NOT NULL,
    state        TEXT    NOT NULL,
    planner_task INTEGER,
    created_ms   INTEGER NOT NULL,
    decided_ms   INTEGER
);

ALTER TABLE tasks ADD COLUMN kind          TEXT    NOT NULL DEFAULT 'work';
ALTER TABLE tasks ADD COLUMN plan_seq      INTEGER;
ALTER TABLE tasks ADD COLUMN plan_task     TEXT;                       -- local id inside the plan
ALTER TABLE tasks ADD COLUMN agents        TEXT    NOT NULL DEFAULT '[]';  -- JSON ProfileId
ALTER TABLE tasks ADD COLUMN depends_on    TEXT    NOT NULL DEFAULT '[]';  -- JSON TaskId
ALTER TABLE tasks ADD COLUMN verify        TEXT;                       -- JSON command array, NULL = herd.toml
ALTER TABLE tasks ADD COLUMN allow_overlap INTEGER NOT NULL DEFAULT 0;

CREATE TABLE notes (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id       TEXT    NOT NULL REFERENCES runs(id),
    text         TEXT    NOT NULL,
    created_ms   INTEGER NOT NULL,
    delivered_ms INTEGER
);
CREATE INDEX notes_undelivered_idx ON notes(run_id) WHERE delivered_ms IS NULL;
