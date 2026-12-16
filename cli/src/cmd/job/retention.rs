//! Expire settled history without running recovery or touching any checkout.
use super::{store, Store};
use crate::{
    agent::{config::Env, exec, quota},
    core::Ctx,
};
use anyhow::{ensure, Result};
use sqlx::Connection;
use std::fs;

pub(super) const WINDOW: i64 = 30 * 86_400;

enum JobDir {
    Missing,
    Busy,
    Locked(fs::File),
}

// Inspect the entry itself so even a dangling symlink fails the owner check.
fn probe(dir: &std::path::Path) -> Result<JobDir> {
    match dir.symlink_metadata() {
        Ok(_) => Ok(store::owner(dir)?.map_or(JobDir::Busy, JobDir::Locked)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(JobDir::Missing),
        Err(e) => Err(e.into()),
    }
}

impl Store {
    pub(super) fn maintain(&mut self, ctx: &Ctx, env: &Env) {
        if exec::depth(env) >= 1 {
            return;
        }
        match self.prune(quota::now_epoch() - WINDOW) {
            Ok(warnings) => {
                for warning in warnings {
                    ctx.out.warn(warning);
                }
            }
            Err(e) => ctx
                .out
                .warn(format!("local history cleanup deferred: {e:#}")),
        }
    }

    fn prune(&mut self, cutoff: i64) -> Result<Vec<String>> {
        let mut warnings = vec![];
        let jobs = self.root.join("jobs");
        let pending: Vec<String> = self.rt.block_on(async {
            let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
            sqlx::query("DELETE FROM context_symbols_v2 WHERE cached_at < ?")
                .bind(cutoff)
                .execute(&mut *tx)
                .await?;
            // Cancelled is resumable. Backfill stores independent briefs, never
            // job IDs. A task can retain its accepted job even after closure.
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT j.id FROM jobs j JOIN outcomes o ON j.id=o.job
                 WHERE j.updated < ? AND json_valid(j.document)
                   AND j.document->>'$.id'=j.id
                   AND j.document->>'$.status' IN ('accepted','rejected')
                   AND NOT EXISTS (SELECT 1 FROM tasks WHERE job_id=j.id)",
            )
            .bind(cutoff)
            .fetch_all(&mut *tx)
            .await?;
            for id in ids {
                if !store::valid_job_id(&id) {
                    continue;
                }
                let dir = jobs.join(&id);
                // Never wait for an owner while holding the SQL write lock.
                let _owner = match probe(&dir) {
                    Ok(JobDir::Busy) => continue,
                    Ok(JobDir::Missing) => None,
                    Ok(JobDir::Locked(lock)) => Some(lock),
                    Err(e) => {
                        warnings.push(format!("skipping cleanup of {id}: {e:#}"));
                        continue;
                    }
                };
                sqlx::query("INSERT INTO expired_job_dirs VALUES(?)")
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                for sql in [
                    "DELETE FROM events WHERE job=?",
                    "DELETE FROM attempts WHERE job=?",
                    "DELETE FROM artifacts WHERE job=?",
                    "DELETE FROM outcomes WHERE job=?",
                    "DELETE FROM jobs WHERE id=?",
                ] {
                    sqlx::query(sql).bind(&id).execute(&mut *tx).await?;
                }
            }
            let pending = sqlx::query_scalar("SELECT id FROM expired_job_dirs")
                .fetch_all(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok::<_, anyhow::Error>(pending)
        })?;
        // Filesystem work happens only after commit. A failed removal or crash
        // leaves the ID queued for the next writer, never an orphan scan.
        for id in pending {
            if let Err(e) = self.remove_expired(&id) {
                warnings.push(format!("directory cleanup deferred for {id}: {e:#}"));
            }
        }
        Ok(warnings)
    }

    fn remove_expired(&mut self, id: &str) -> Result<()> {
        ensure!(store::valid_job_id(id), "invalid expired job ID");
        let dir = self.root.join("jobs").join(id);
        match probe(&dir)? {
            JobDir::Busy => return Ok(()),
            JobDir::Missing => {}
            JobDir::Locked(_owner) => {
                let expired: bool = self.rt.block_on(
                    sqlx::query_scalar(
                        "SELECT EXISTS(SELECT 1 FROM expired_job_dirs d WHERE d.id=?
                 AND NOT EXISTS(SELECT 1 FROM jobs WHERE id=d.id)
                 AND NOT EXISTS(SELECT 1 FROM tasks WHERE job_id=d.id))",
                    )
                    .bind(id)
                    .fetch_one(&mut self.db),
                )?;
                if !expired {
                    return Ok(());
                }
                fs::remove_dir_all(dir)?;
            }
        }
        self.rt.block_on(
            sqlx::query("DELETE FROM expired_job_dirs WHERE id=?")
                .bind(id)
                .execute(&mut self.db),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sql(store: &mut Store, statement: &str) {
        store
            .rt
            .block_on(sqlx::raw_sql(statement).execute(&mut store.db))
            .unwrap();
    }

    #[test]
    fn only_unreferenced_final_verdicts_and_old_blob_facts_expire() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path().into()).unwrap();
        let jobs = tmp.path().join("jobs");
        let cutoff = 1_800_000_000 - WINDOW;
        for (i, status) in [
            "accepted",
            "rejected",
            "running",
            "limited",
            "blocked: auth",
            "failed",
            "interrupted",
            "cancelled",
            "ready-for-review",
            "accepted",
            "accepted",
            "rejected",
        ]
        .into_iter()
        .enumerate()
        {
            let id = format!("J{i}");
            let doc = json!({"id":id,"status":status});
            let at = if i == 10 { cutoff } else { cutoff - 1 };
            sql(
                &mut store,
                &format!(
                    "INSERT INTO jobs VALUES('{id}',{at},'{doc}');
                INSERT INTO attempts VALUES('{id}',1,'{doc}');
                INSERT INTO events(job,body) VALUES('{id}','{doc}');
                INSERT INTO artifacts VALUES('{id}',1,'changes.patch','hash');
                INSERT INTO outcomes VALUES('{id}','rev','{status}'='accepted','human');"
                ),
            );
            fs::create_dir(jobs.join(&id)).unwrap();
            fs::write(jobs.join(id).join("changes.patch"), "saved").unwrap();
        }
        sql(
            &mut store,
            &format!(
                "INSERT INTO tasks(project,brief,status,job_id) VALUES('p','{{}}','closed','J9');
            INSERT INTO backfill(project,document) VALUES('p','queued');
            INSERT INTO context_symbols_v2 VALUES('old','[]',{}),('edge','[]',{cutoff});",
                cutoff - 1
            ),
        );
        let owner = store::owner(&jobs.join("J11")).unwrap().unwrap();
        sql(&mut store,"CREATE TRIGGER rollback_prune BEFORE DELETE ON jobs BEGIN SELECT RAISE(ABORT,'rollback'); END;");
        assert!(store.prune(cutoff).is_err());
        assert!(jobs.join("J0/changes.patch").exists());
        assert_eq!(store.ids().unwrap().len(), 12);
        sql(&mut store, "DROP TRIGGER rollback_prune");
        store.prune(cutoff).unwrap();
        assert_eq!(store.ids().unwrap().len(), 10);
        for i in 0..12 {
            assert_eq!(jobs.join(format!("J{i}/changes.patch")).exists(), i >= 2);
        }
        sql(
            &mut store,
            "CREATE TEMP TABLE counts(n CHECK(n=10));
            INSERT INTO counts SELECT count(*) FROM attempts;
            INSERT INTO counts SELECT count(*) FROM events;
            INSERT INTO counts SELECT count(*) FROM artifacts;
            INSERT INTO counts SELECT count(*) FROM outcomes;
            CREATE TEMP TABLE remaining(n CHECK(n=1));
            INSERT INTO remaining SELECT count(*) FROM tasks;
            INSERT INTO remaining SELECT count(*) FROM context_symbols_v2;
            INSERT INTO remaining SELECT count(*) FROM context_symbols_v2 WHERE blob='edge';",
        );
        assert_eq!(store.queued("p").unwrap(), [(1, "queued".into())]);
        drop(owner);
        fs::create_dir(jobs.join("Jretry")).unwrap();
        sql(&mut store, "INSERT INTO expired_job_dirs VALUES('Jretry')");
        store.prune(cutoff).unwrap();
        assert!(!jobs.join("Jretry").exists());
        assert!(!jobs.join("J11").exists());
    }

    #[test]
    fn legacy_blob_facts_receive_a_window_from_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path().into()).unwrap();
        sql(
            &mut store,
            "DROP TABLE project_history; DROP TABLE context_symbols_v2; DROP TABLE expired_job_dirs;
            DROP INDEX jobs_updated; DROP INDEX tasks_job;
            CREATE TABLE context_symbols_v1(blob TEXT PRIMARY KEY,names TEXT NOT NULL);
            INSERT INTO context_symbols_v1 VALUES('legacy','[]'); PRAGMA user_version=3;",
        );
        drop(store);
        let before = quota::now_epoch();
        let mut store = Store::open(tmp.path().into()).unwrap();
        let cached: i64 = store
            .rt
            .block_on(
                sqlx::query_scalar("SELECT cached_at FROM context_symbols_v2 WHERE blob='legacy'")
                    .fetch_one(&mut store.db),
            )
            .unwrap();
        assert!((before..=quota::now_epoch()).contains(&cached));
    }
}
