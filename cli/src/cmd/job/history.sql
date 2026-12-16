-- v5. Preserve retired keys without rewriting jobs held by running supervisors.
CREATE TABLE project_history (retired TEXT PRIMARY KEY, project TEXT NOT NULL);
CREATE INDEX project_history_project ON project_history(project);
-- Bound recovery of keys lost by earlier builds to this checkout and project.
CREATE INDEX jobs_by_project ON jobs(document->>'$.repository', coalesce(document->>'$.project',''),
    document->>'$.project_key', document->>'$.policy_sha') WHERE json_valid(document);
PRAGMA user_version = 5;
