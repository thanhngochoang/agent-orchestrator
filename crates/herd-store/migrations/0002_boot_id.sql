-- Boot identity of the machine when supervisor_pid / agent_pgid were recorded.
-- After a reboot those numbers may belong to unrelated processes.
ALTER TABLE runs ADD COLUMN boot_id TEXT;
