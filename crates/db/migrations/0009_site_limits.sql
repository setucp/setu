-- Per-site limit overrides (site limits, 2026-12-01). A separate table, like
-- `site_options`, so the queries that read `sites` do not change. A NULL
-- column follows the site's plan; a site without a row follows it fully.
CREATE TABLE site_limits (
    site_id TEXT PRIMARY KEY REFERENCES sites(id) ON DELETE CASCADE,
    memory_mb INTEGER NULL CHECK (memory_mb > 0),
    cpu_percent INTEGER NULL CHECK (cpu_percent > 0),
    CHECK (memory_mb IS NOT NULL OR cpu_percent IS NOT NULL)
);

-- The limits_update job (stores nothing itself: the API writes the plan and
-- the overrides with the job; the job rewrites the unit and applies the
-- limits to the running service).
ALTER TABLE jobs DROP CONSTRAINT jobs_kind_check;
ALTER TABLE jobs ADD CONSTRAINT jobs_kind_check CHECK (kind IN
    ('provision_site', 'update_site', 'backup_site', 'restore_site',
     'delete_site', 'delete_backup', 'env_update', 'restart_site',
     'stop_site', 'start_site', 'route_update', 'limits_update'));
