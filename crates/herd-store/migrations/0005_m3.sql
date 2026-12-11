ALTER TABLE runs ADD COLUMN mcp_token TEXT;   -- 64 hex chars, NULL when the kind does not use MCP
ALTER TABLE runs ADD COLUMN prompt    TEXT;   -- the run's own prompt (reassign), NULL = the task's prompt
