-- v5. Preserve retired keys without rewriting jobs held by running supervisors.
CREATE TABLE project_history (retired TEXT PRIMARY KEY, project TEXT NOT NULL);
CREATE INDEX project_history_project ON project_history(project);
PRAGMA user_version = 5;
