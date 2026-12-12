ALTER TABLE runs ADD COLUMN session_id TEXT;                      -- CLI session/thread id, NULL until reported
ALTER TABLE runs ADD COLUMN resumes INTEGER NOT NULL DEFAULT 0;   -- times `herd resume` restarted this run
