-- Version 1. Job documents and attempt snapshots are versioned by this migration.
CREATE TABLE jobs (
    id TEXT PRIMARY KEY, updated INTEGER NOT NULL, document TEXT NOT NULL
);
CREATE TABLE attempts (
    job TEXT NOT NULL REFERENCES jobs(id), number INTEGER NOT NULL,
    document TEXT NOT NULL, PRIMARY KEY(job, number)
);
CREATE TABLE events (
    seq INTEGER PRIMARY KEY, job TEXT NOT NULL REFERENCES jobs(id), body TEXT NOT NULL
);
CREATE INDEX job_events ON events(job, seq);
CREATE TABLE artifacts (
    job TEXT NOT NULL REFERENCES jobs(id), attempt INTEGER NOT NULL,
    path TEXT NOT NULL, sha256 TEXT NOT NULL, PRIMARY KEY(job, attempt, path)
);
CREATE TABLE outcomes (
    job TEXT PRIMARY KEY REFERENCES jobs(id), revision TEXT NOT NULL,
    accepted INTEGER NOT NULL, reason TEXT NOT NULL
);
PRAGMA user_version = 1;
