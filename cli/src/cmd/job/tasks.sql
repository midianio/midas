-- v3. A task keeps its generation across releases, expiry and review.
CREATE TABLE tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project TEXT NOT NULL,
    brief TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'review', 'closed')),
    generation INTEGER NOT NULL DEFAULT 0,
    owner TEXT,
    expires_at INTEGER,
    lease_seconds INTEGER,
    job_id TEXT,
    CHECK ((owner IS NULL AND expires_at IS NULL AND lease_seconds IS NULL) OR
           (status = 'open' AND owner IS NOT NULL AND expires_at IS NOT NULL AND lease_seconds > 0))
);
CREATE INDEX tasks_project ON tasks(project, status, id);
CREATE TABLE task_edges (
    task INTEGER NOT NULL REFERENCES tasks(id),
    blocker INTEGER NOT NULL REFERENCES tasks(id),
    PRIMARY KEY(task, blocker),
    CHECK(task <> blocker)
);
CREATE VIEW unresolved AS
    SELECT e.task, e.blocker FROM task_edges e JOIN tasks b ON b.id=e.blocker
    WHERE b.status <> 'closed';
CREATE VIEW ready_tasks AS
    SELECT * FROM tasks t WHERE t.status='open'
        AND (t.expires_at IS NULL OR t.expires_at <= unixepoch())
        AND NOT EXISTS (SELECT 1 FROM unresolved u WHERE u.task=t.id);
PRAGMA user_version = 3;
