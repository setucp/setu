-- Job commands ahead of read-only ones (S-M3). `read_only` is set at
-- enqueue from `Command::is_read_only` (status, fetch_logs, inventory,
-- cert_status, fetch_system_logs); `next_for` delivers `false` rows first,
-- each group oldest first, so a backlog of log fetches never delays a job
-- step. Rows queued before this migration are job commands (FALSE): they
-- keep their place. An older control plane inserting without the column
-- gets the same default.
ALTER TABLE agent_commands ADD COLUMN read_only BOOLEAN NOT NULL DEFAULT FALSE;
DROP INDEX agent_commands_server_status_created_idx;
CREATE INDEX agent_commands_server_status_priority_idx
    ON agent_commands (server_id, status, read_only, created_at);
