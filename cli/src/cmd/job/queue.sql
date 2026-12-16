-- v2. A queue item is consumed in the transaction that publishes its first job attempt.
CREATE TABLE backfill (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    project TEXT NOT NULL,
    document TEXT NOT NULL
);
CREATE INDEX backfill_project ON backfill(project, id);
CREATE TABLE last_call (agent TEXT PRIMARY KEY, finished INTEGER NOT NULL);
PRAGMA user_version = 2;
