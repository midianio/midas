-- v6. Direct CLI calls share job pacing but have no job, prompt or artifacts.
CREATE TABLE IF NOT EXISTS direct_calls (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    agent TEXT NOT NULL,
    model TEXT,
    finished INTEGER
);
CREATE INDEX IF NOT EXISTS direct_finished ON direct_calls(finished);
CREATE TRIGGER IF NOT EXISTS direct_completion AFTER UPDATE OF finished ON direct_calls
WHEN NEW.finished IS NOT NULL
BEGIN
    INSERT INTO last_call VALUES(NEW.agent, NEW.finished)
    ON CONFLICT(agent) DO UPDATE SET finished=max(finished, excluded.finished);
END;
PRAGMA user_version = 6;
