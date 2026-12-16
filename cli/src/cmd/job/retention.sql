-- Some v3 stores predate these additive extensions.
CREATE INDEX IF NOT EXISTS task_blocker ON task_edges(blocker);
CREATE TABLE IF NOT EXISTS task_projects(identity TEXT PRIMARY KEY, project TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS context_symbols_v1(blob TEXT PRIMARY KEY, names TEXT NOT NULL);

-- v4. Existing blob facts have no insertion time. Give them one full window
-- from upgrade and preserve row order for the independent FIFO size cap.
CREATE TABLE context_symbols_v2 (
    blob TEXT PRIMARY KEY, names TEXT NOT NULL, cached_at INTEGER NOT NULL DEFAULT (unixepoch())
);
INSERT INTO context_symbols_v2(blob,names) SELECT blob,names FROM context_symbols_v1 ORDER BY rowid;
DROP TABLE context_symbols_v1;
CREATE INDEX jobs_updated ON jobs(updated);
CREATE INDEX tasks_job ON tasks(job_id) WHERE job_id IS NOT NULL;
-- A crash between SQL commit and filesystem cleanup must leave a retry record.
CREATE TABLE expired_job_dirs (id TEXT PRIMARY KEY);
PRAGMA user_version = 4;
