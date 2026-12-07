-- OOM kills of a site's unit (0.1.11), reported by the agent from the
-- journal. Keyed on the journal time, so a kill the agent reports again
-- (it re-reads an overlapping window) stays one row. `notified_at` is set
-- once the alert webhook accepted it; with no webhook it stays NULL, and
-- a webhook configured later sends the kills stored in the last 24 h.
CREATE TABLE site_oom_kills (
    site_id TEXT NOT NULL REFERENCES sites(id) ON DELETE CASCADE,
    at TIMESTAMPTZ NOT NULL,
    memory_peak_bytes BIGINT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    notified_at TIMESTAMPTZ,
    PRIMARY KEY (site_id, at)
);

CREATE INDEX site_oom_kills_unnotified ON site_oom_kills (created_at)
    WHERE notified_at IS NULL;
