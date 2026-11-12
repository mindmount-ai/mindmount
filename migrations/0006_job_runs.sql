-- When each background job last finished, shared by every server instance and kept across
-- restarts. Not tenant data, so no row-level security. A job with no row is due.
CREATE TABLE job_runs (
    job              TEXT PRIMARY KEY,
    last_finished_at TIMESTAMPTZ NOT NULL
);
GRANT SELECT, INSERT, UPDATE ON job_runs TO mindmount_app;
