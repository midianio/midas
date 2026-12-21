//! SQLite owns transitions. A per-job file lock serializes writers and is released on
//! process death, so recovery never has to guess whether a recorded PID still belongs to us.
use super::{task, Job, Status};
use crate::agent::{config::Env, quota, AgentId};
use crate::core::CliError;
use anyhow::{bail, ensure, Context, Result};
use serde_json::json;
use sqlx::{sqlite::SqliteConnectOptions, Connection, SqliteConnection};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tokio::runtime::Runtime;

pub(super) struct Store {
    pub root: PathBuf,
    pub(super) db: SqliteConnection,
    pub(super) rt: Runtime,
}

pub(in crate::cmd) fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    ensure!(
        path.symlink_metadata()?.is_dir(),
        "expected private directory {}",
        path.display()
    );
    Ok(())
}

pub(in crate::cmd) fn state_root(env: &Env) -> Result<PathBuf> {
    let root = env
        .state_home()
        .context("set XDG_STATE_HOME or HOME for job storage")?
        .join("midas");
    ensure!(
        root.is_absolute()
            && !root
                .components()
                .any(|c| c == std::path::Component::ParentDir),
        "state directory must be absolute without '..'"
    );
    let existing = root
        .ancestors()
        .find(|p| p.exists())
        .context("cannot resolve job storage")?;
    Ok(existing.canonicalize()?.join(root.strip_prefix(existing)?))
}

pub(super) fn valid_job_id(id: &str) -> bool {
    id.starts_with('J') && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(in crate::cmd) struct Owner {
    file: File,
    holder: Option<PathBuf>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(path) = &self.holder {
            let _ = fs::remove_file(path);
        }
        // A child forked on another thread can keep the open file description
        // (and its flock) alive until exec. Release it before closing our copy.
        let _ = self.file.unlock();
    }
}

// Windows LockFileEx requires a read/write handle, not append-only.
fn lock_file(path: &Path) -> std::io::Result<File> {
    File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
}

pub(in crate::cmd) fn owner(dir: &Path) -> Result<Option<Owner>> {
    ensure!(dir.symlink_metadata()?.is_dir(), "invalid job directory");
    let file = lock_file(&dir.join("owner.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Owner { file, holder: None })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// Diagnostics only. Windows can prevent reads of owner.lock while it is locked.
// Replace any stale record under the lock, never use a PID to decide ownership.
pub(super) fn job_owner(dir: &Path, id: &str) -> Result<Option<Owner>> {
    let Some(mut lock) = owner(dir)? else {
        return Ok(None);
    };
    let path = dir.join("holder.json");
    let mut record = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut record, &(id, std::process::id()))?;
    record.persist(&path)?;
    lock.holder = Some(path);
    Ok(Some(lock))
}

pub(super) fn holder(dir: &Path) -> Option<String> {
    let (id, pid): (String, u32) =
        serde_json::from_slice(&fs::read(dir.join("holder.json")).ok()?).ok()?;
    valid_job_id(&id).then(|| format!("{id} (PID {pid})"))
}

/// A short inspection/export can overlap a human command. Bound the wait for a live job.
pub(super) fn writer(dir: &Path, id: &str) -> Result<Owner> {
    for _ in 0..25 {
        if let Some(lock) = job_owner(dir, id)? {
            return Ok(lock);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    bail!("job is running · {}", holder(dir).as_deref().unwrap_or(id))
}

pub(super) fn publication_error(error: anyhow::Error) -> CliError {
    error.downcast::<CliError>().unwrap_or_else(CliError::tool)
}

/// Only the provider process lifetime is reserved. A dead supervisor releases
/// the lock, allowing the next budget or queue inspection to finish the call.
pub(in crate::cmd) struct DirectCall {
    store: Store,
    id: i64,
    _owner: File,
}

impl DirectCall {
    pub(in crate::cmd) fn start(
        root: PathBuf,
        agent: AgentId,
        model: Option<&str>,
    ) -> Result<Self> {
        let mut store = Store::open(root)?;
        let _admission = store.direct_admission()?;
        let (id, file) = store.rt.block_on(async {
            let mut tx = store.db.begin_with("BEGIN IMMEDIATE").await?;
            sqlx::query("DELETE FROM direct_calls WHERE finished < ?")
                .bind(quota::now_epoch() - super::retention::WINDOW)
                .execute(&mut *tx)
                .await?;
            let id = sqlx::query("INSERT INTO direct_calls(agent,model) VALUES(?,?)")
                .bind(agent.as_str())
                .bind(model)
                .execute(&mut *tx)
                .await?
                .last_insert_rowid();
            let file = lock_file(&store.root.join(format!("direct-{id}.lock")))?;
            file.try_lock()?;
            tx.commit().await?;
            Ok::<_, anyhow::Error>((id, file))
        })?;
        Ok(Self {
            store,
            id,
            _owner: file,
        })
    }
}

impl Drop for DirectCall {
    fn drop(&mut self) {
        if let Ok(_admission) = self.store.direct_admission() {
            let _ = self.store.finish_direct(self.id);
        }
    }
}

impl Store {
    /// Analytics and explanation must not initialize state, migrate, or recover jobs.
    pub fn read_only(env: &Env) -> Result<Option<Self>> {
        if env.state_home().is_none() {
            return Ok(None);
        }
        let root = state_root(env)?;
        let file = root.join("state.sqlite3");
        if !file.try_exists()? {
            return Ok(None);
        }
        ensure!(!file.is_symlink(), "state.sqlite3 must not be a symlink");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut db = rt.block_on(SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(file)
                .read_only(true)
                .busy_timeout(std::time::Duration::from_millis(250)),
        ))?;
        let version: i64 =
            rt.block_on(sqlx::query_scalar("PRAGMA user_version").fetch_one(&mut db))?;
        ensure!(
            (1..=6).contains(&version),
            "unsupported job database version {version}, upgrade midas"
        );
        Ok(Some(Self { root, db, rt }))
    }

    pub fn open(root: PathBuf) -> Result<Self> {
        private_dir(&root.join("jobs"))?;
        let file = root.join("state.sqlite3");
        ensure!(!file.is_symlink(), "state.sqlite3 must not be a symlink");
        let mut create = File::options();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            create.mode(0o600);
        }
        create.create(true).append(true).open(&file)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let db = rt.block_on(async {
            let mut db =
                SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(file)).await?;
            let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
            let version: i64 = sqlx::query_scalar("PRAGMA user_version")
                .fetch_one(&mut *tx)
                .await?;
            match version {
                0 => {
                    sqlx::raw_sql(include_str!("schema.sql"))
                        .execute(&mut *tx)
                        .await?;
                }
                1..=6 => {}
                _ => bail!("unsupported job database version {version}, upgrade midas"),
            }
            if version < 2 {
                sqlx::raw_sql(include_str!("queue.sql"))
                    .execute(&mut *tx)
                    .await?;
            }
            if version < 3 {
                sqlx::raw_sql(include_str!("tasks.sql"))
                    .execute(&mut *tx)
                    .await?;
            }
            if version < 4 {
                sqlx::raw_sql(include_str!("retention.sql"))
                    .execute(&mut *tx)
                    .await?;
            }
            if version < 5 {
                sqlx::raw_sql(include_str!("history.sql"))
                    .execute(&mut *tx)
                    .await?;
            }
            if version < 6 {
                sqlx::raw_sql(include_str!("direct_calls.sql"))
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok::<_, anyhow::Error>(db)
        })?;
        Ok(Self { root, db, rt })
    }

    pub fn enqueue(&mut self, project: &str, document: String) -> Result<i64> {
        Ok(self
            .rt
            .block_on(
                sqlx::query("INSERT INTO backfill(project,document) VALUES(?,?)")
                    .bind(project)
                    .bind(document)
                    .execute(&mut self.db),
            )?
            .last_insert_rowid())
    }

    pub fn queued(&mut self, project: &str) -> Result<Vec<(i64, String)>> {
        Ok(self.rt.block_on(
            sqlx::query_as("SELECT id,document FROM backfill WHERE project=? ORDER BY id")
                .bind(project)
                .fetch_all(&mut self.db),
        )?)
    }

    pub fn pending(&mut self, id: i64) -> Result<bool> {
        Ok(self.rt.block_on(
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM backfill WHERE id=?)")
                .bind(id)
                .fetch_one(&mut self.db),
        )?)
    }

    pub fn remove(&mut self, project: &str, id: i64) -> Result<bool> {
        Ok(self
            .rt
            .block_on(
                sqlx::query("DELETE FROM backfill WHERE project=? AND id=?")
                    .bind(project)
                    .bind(id)
                    .execute(&mut self.db),
            )?
            .rows_affected()
            == 1)
    }

    pub fn last_call(&mut self, agent: AgentId) -> Result<Option<i64>> {
        Ok(self.rt.block_on(
            sqlx::query_scalar("SELECT finished FROM last_call WHERE agent=?")
                .bind(agent.as_str())
                .fetch_optional(&mut self.db),
        )?)
    }

    /// Held from the quota/idle check through the SQL publication of the call.
    pub fn admission(&self) -> Result<File> {
        let lock = lock_file(&self.root.join("admission.lock"))?;
        lock.lock()?;
        Ok(lock)
    }

    // Let parallel council calls serialize their inserts. A busy store must
    // never hold up an interactive command indefinitely.
    fn direct_admission(&self) -> Result<File> {
        let lock = lock_file(&self.root.join("admission.lock"))?;
        for _ in 0..25 {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(e) => return Err(e.into()),
            }
        }
        bail!("admission busy")
    }

    fn finish_direct(&mut self, id: i64) -> Result<()> {
        // The completion trigger advances last_call in the same transaction.
        self.rt.block_on(
            sqlx::query("UPDATE direct_calls SET finished=? WHERE id=? AND finished IS NULL")
                .bind(quota::now_epoch())
                .bind(id)
                .execute(&mut self.db),
        )?;
        let _ = fs::remove_file(self.root.join(format!("direct-{id}.lock")));
        Ok(())
    }

    /// Call with admission held. Never wait for an owner, which may itself need admission.
    pub fn active(&mut self) -> Result<bool> {
        let ids: Vec<String> = self.rt.block_on(
            sqlx::query_scalar(
                "SELECT id FROM jobs WHERE document->>'$.status'='running'
                 OR json_array_length(document,'$.cleanup_pending')>0",
            )
            .fetch_all(&mut self.db),
        )?;
        let direct: Vec<i64> = self.rt.block_on(
            sqlx::query_scalar("SELECT id FROM direct_calls WHERE finished IS NULL")
                .fetch_all(&mut self.db),
        )?;
        let mut active = false;
        for id in direct {
            let file = lock_file(&self.root.join(format!("direct-{id}.lock")))?;
            match file.try_lock() {
                Ok(()) => self.finish_direct(id)?,
                Err(fs::TryLockError::WouldBlock) => active = true,
                Err(e) => return Err(e.into()),
            }
        }
        for id in ids {
            let job = self.inspect(&id)?;
            active |= job.status == Status::Running || !job.cleanup_pending.is_empty();
        }
        Ok(active)
    }

    /// Read live reservations and completions together so a concurrent finish cannot
    /// be missed or double counted. Previous attempts remain in the latest job document.
    pub fn estimates(
        &mut self,
        agent: AgentId,
        fetched: Option<i64>,
    ) -> Result<Vec<(Option<String>, bool)>> {
        Ok(self.rt.block_on(
            sqlx::query_as(
                "SELECT c.value->>'$.model', c.value->>'$.finished_at' IS NULL
             FROM jobs j, json_each(j.document,'$.usage') c
             WHERE c.value->>'$.agent' = ?1 AND (
               c.value->>'$.finished_at' >= ?2 OR
               (c.value->>'$.finished_at' IS NULL AND j.document->>'$.status'='running'
                AND c.value->>'$.attempt'=j.document->>'$.attempt'))
             UNION ALL
             SELECT model, finished IS NULL FROM direct_calls
             WHERE agent=?1 AND (finished IS NULL OR finished >= ?2)",
            )
            .bind(agent.as_str())
            .bind(fetched)
            .fetch_all(&mut self.db),
        )?)
    }

    /// A policy owns a child slice. Serialize setup and the last user's restoration.
    pub fn cap_slice(&mut self, bytes: u64, restore: bool) -> Result<()> {
        let lock = File::options()
            .create(true)
            // read + write, not append: Windows LockFileEx rejects
            // append-only handles (FILE_APPEND_DATA, os error 5).
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.root.join("slice.lock"))?;
        lock.lock()?;
        if restore {
            let busy: bool = self.rt.block_on(sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE (document->>'$.status'='running'
                    OR json_array_length(document,'$.cleanup_pending')>0)
                    AND json_extract(document,'$.slice_active') AND json_extract(document,'$.limits.slice_memory_max')=?)"
            ).bind(i64::try_from(bytes)?).fetch_one(&mut self.db))?;
            if busy {
                return Ok(());
            }
        }
        crate::agent::resources::cap_slice(bytes, restore)
    }

    /// Called with the checkout lock held. A dead supervisor released its
    /// file lock, but its managed scopes can still be writing to this path.
    pub fn check_checkout(&mut self, path: &Path) -> Result<()> {
        let ids: Vec<String> = self.rt.block_on(
            sqlx::query_scalar(
                "SELECT id FROM jobs WHERE document->>'$.worktree'=? AND
                 (document->>'$.status'='running' OR json_array_length(document,'$.cleanup_pending')>0)",
            )
            .bind(path.to_str().context("expected UTF-8 checkout path")?)
            .fetch_all(&mut self.db),
        )?;
        for id in ids {
            let job = self.inspect(&id)?;
            job.ensure_cleaned_up()?;
            ensure!(
                job.status != Status::Running,
                "another job owns this checkout · {}",
                holder(&self.dir(&job)).unwrap_or(id)
            );
        }
        Ok(())
    }

    pub fn stop_units(&mut self, job: &mut Job) -> bool {
        let mut oom = false;
        if job.cleanup_pending.is_empty() {
            job.cleanup_pending = job.units.iter().map(|unit| unit.name.clone()).collect();
        }
        job.cleanup_pending.retain(|name| {
            let stopped = job
                .units
                .iter()
                .enumerate()
                .find(|(_, unit)| unit.name == *name)
                .context("missing stored scope identity")
                .and_then(|(i, unit)| unit.stop(&job.id, job.attempt, i, &mut oom));
            if let Err(e) = stopped {
                let warning = format!("scope cleanup: {name}: {e:#}");
                if !job.warnings.contains(&warning) {
                    job.warnings.push(warning);
                }
                return true;
            }
            false
        });
        oom
    }

    pub fn finish(&mut self, job: &mut Job, kind: &str) -> Result<()> {
        if let Err(error) = job.ensure_cleaned_up() {
            if job.status == Status::ReadyForReview {
                job.status = Status::Failed;
                job.reason = error.to_string();
            } else {
                job.reason.push_str(&format!(" ({error})"));
            }
        }
        let restore = job.cleanup_pending.is_empty() && std::mem::take(&mut job.slice_active);
        self.save(job, kind)?;
        if let Some(limits) = job.limits.filter(|_| restore) {
            if let Err(e) = self.cap_slice(limits.slice_memory_max, true) {
                job.warnings.push(format!("slice cleanup: {e:#}"));
            }
        }
        if !job.warnings.is_empty() {
            self.save(job, "cleanup-warning")?;
        }
        Ok(())
    }

    pub fn dir(&self, job: &Job) -> PathBuf {
        self.root.join("jobs").join(&job.id)
    }

    pub fn ids(&mut self) -> Result<Vec<String>> {
        Ok(self.rt.block_on(
            sqlx::query_scalar("SELECT id FROM jobs ORDER BY updated DESC, rowid DESC")
                .fetch_all(&mut self.db),
        )?)
    }

    pub fn load(&mut self, id: &str) -> Result<Job> {
        let doc: String = self
            .rt
            .block_on(
                sqlx::query_scalar("SELECT document FROM jobs WHERE id=?")
                    .bind(id)
                    .fetch_optional(&mut self.db),
            )?
            .with_context(|| format!("unknown job {id}"))?;
        let job: Job = serde_json::from_str(&doc)?;
        ensure!(job.id == id && valid_job_id(id), "invalid stored job id");
        Ok(job)
    }

    pub fn inspect(&mut self, id: &str) -> Result<Job> {
        let mut job = self.load(id)?;
        let dir = self.dir(&job);
        let missing = !dir.try_exists()?;
        if job.status != Status::Running && job.cleanup_pending.is_empty() {
            if missing {
                if !job.reason.contains("missing job directory") {
                    job.reason.push_str(" (missing job directory)");
                }
                return Ok(job);
            }
            if dir.join("manifest.json").try_exists()? {
                return Ok(job);
            }
        }
        // Serialize recovery even when the original owner.lock disappeared.
        // Rebuild the private export directory from SQLite, never the checkout.
        if missing {
            private_dir(&dir)?;
        }
        if let Some(_owner) = owner(&dir)? {
            // The old owner may have finished while we acquired the lock.
            let mut job = self.load(id)?;
            if job.status == Status::Running {
                let attempt = dir.join(format!("attempt-{}", job.attempt));
                if attempt.is_dir() {
                    if let Err(e) = super::stop_previews(&attempt, false) {
                        job.warnings.push(format!("preview cleanup: {e:#}"));
                    }
                }
                let oom = self.stop_units(&mut job);
                job.status = Status::Interrupted;
                job.reason =
                    "supervisor exited before completion; inspect the checkout before resuming"
                        .into();
                if missing {
                    job.reason.push_str(" (missing job directory)");
                }
                if oom {
                    job.reason.push_str(" (oom_kill)");
                }
                self.finish(&mut job, "interrupted")?;
            } else if !job.cleanup_pending.is_empty() {
                let pending = job.cleanup_pending.clone();
                let warnings = job.warnings.len();
                self.stop_units(&mut job);
                if job.cleanup_pending.is_empty() {
                    job.reason = "scope cleanup completed after stopped attempt".into();
                    self.finish(&mut job, "cleaned-up")?;
                } else if job.cleanup_pending != pending || job.warnings.len() != warnings {
                    job.reason = format!(
                        "scope cleanup pending for {}",
                        job.cleanup_pending.join(", ")
                    );
                    self.save(&mut job, "cleanup-warning")?;
                } else if !dir.join("manifest.json").try_exists()? {
                    self.export(&job)?;
                }
            } else if !dir.join("manifest.json").try_exists()? {
                self.export(&job)?;
            }
            return Ok(job);
        }
        Ok(job)
    }

    /// Caller owns owner.lock through the SQL commit and the subsequent export.
    pub fn save(&mut self, job: &mut Job, kind: &str) -> Result<()> {
        self.commit(job, kind)?;
        self.export(job)
    }

    pub fn commit(&mut self, job: &mut Job, kind: &str) -> Result<()> {
        self.rt.block_on(async {
            let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
            task::transition(&mut tx, job, kind).await?;
            let now = quota::now_epoch();
            let doc = serde_json::to_string(&*job)?;
            let body = json!({"v":1, "job":job.id, "type":kind, "at":now, "attempt":job.attempt,
                "task":job.task,"agent":job.agent,"warnings":job.warnings,"status":job.status,"reason":job.reason,"patch_sha256":job.patch_sha256});
            if let Some(id) = job.queue_id.filter(|_| kind == "started" && job.attempt == 1) {
                let removed = sqlx::query("DELETE FROM backfill WHERE id=?").bind(id).execute(&mut *tx).await?;
                ensure!(removed.rows_affected()==1,"queue item already removed or started");
            }
            if matches!(kind, "finished" | "interrupted") {
                for call in job.usage.iter().filter(|call| call.attempt == job.attempt) {
                    sqlx::query("INSERT INTO last_call VALUES(?,?) ON CONFLICT(agent) DO UPDATE SET finished=max(finished, excluded.finished)")
                        .bind(call.agent.as_str()).bind(now).execute(&mut *tx).await?;
                }
            }
            sqlx::query("INSERT INTO jobs VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET updated=excluded.updated, document=excluded.document")
                .bind(&job.id).bind(now).bind(&doc).execute(&mut *tx).await?;
            if let Some(outcome) = &job.outcome {
                sqlx::query("INSERT INTO outcomes VALUES(?,?,?,?)").bind(&job.id).bind(&outcome.revision)
                    .bind(outcome.accepted).bind(&outcome.reason).execute(&mut *tx).await?;
            } else {
                sqlx::query("INSERT OR REPLACE INTO attempts VALUES(?,?,?)").bind(&job.id).bind(job.attempt).bind(&doc).execute(&mut *tx).await?;
            }
            if let Some(hash) = &job.patch_sha256 {
                sqlx::query("INSERT OR REPLACE INTO artifacts VALUES(?,?,?,?)").bind(&job.id).bind(job.attempt)
                    .bind(format!("attempt-{}/{}",job.attempt,job.patch_file.as_deref().unwrap_or("changes.patch"))).bind(hash).execute(&mut *tx).await?;
            }
            sqlx::query("INSERT INTO events(job,body) VALUES(?,?)").bind(&job.id).bind(body.to_string()).execute(&mut *tx).await?;
            tx.commit().await?;
            Ok::<_,anyhow::Error>(())
        })
    }

    pub fn export(&mut self, job: &Job) -> Result<()> {
        let dir = self.dir(job);
        let rows: Vec<(i64, String)> = self.rt.block_on(
            sqlx::query_as("SELECT seq,body FROM events WHERE job=? ORDER BY seq")
                .bind(&job.id)
                .fetch_all(&mut self.db),
        )?;
        let mut lines = Vec::new();
        for (seq, body) in rows {
            let mut event: serde_json::Value = serde_json::from_str(&body)?;
            event["id"] = seq.into();
            serde_json::to_writer(&mut lines, &event)?;
            lines.push(b'\n');
        }
        // Append the missing suffix on a normal run. Repair a torn or corrupt export
        // from committed events, without ever importing data from a sidecar.
        let events = dir.join("events.jsonl");
        let mut file = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(events)?;
        let mut existing = Vec::new();
        file.read_to_end(&mut existing)?;
        if !lines.starts_with(&existing) {
            file.seek(SeekFrom::Start(0))?;
            file.set_len(0)?;
            file.write_all(&lines)?;
        } else {
            file.write_all(&lines[existing.len()..])?;
        }
        fs::write(dir.join("manifest.json"), serde_json::to_vec_pretty(job)?)?;
        fs::write(
            dir.join("brief.json"),
            serde_json::to_vec_pretty(&job.brief)?,
        )?;
        fs::write(
            dir.join("checks.json"),
            serde_json::to_vec_pretty(&job.checks)?,
        )?;
        fs::write(dir.join("report.md"), job.report())?;
        if let Some(outcome) = &job.outcome {
            fs::write(
                dir.join("outcome.json"),
                serde_json::to_vec_pretty(outcome)?,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_owner_releases_lock_even_with_an_inherited_descriptor() {
        let temp = tempfile::tempdir().unwrap();
        let lock = owner(temp.path()).unwrap().unwrap();
        // Like a child between fork and exec, keep the same open file description alive.
        let inherited = lock.file.try_clone().unwrap();
        assert!(owner(temp.path()).unwrap().is_none());
        drop(lock);
        assert!(owner(temp.path()).unwrap().is_some());
        drop(inherited);
    }

    #[test]
    fn holder_record_is_replaced_under_lock_and_cleared_on_release() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        fs::write(dir.join("holder.json"), r#"["J1",123]"#).unwrap();
        let live = job_owner(dir, "J2").unwrap().unwrap();
        assert!(job_owner(dir, "J3").unwrap().is_none());
        assert_eq!(
            holder(dir),
            Some(format!("J2 (PID {})", std::process::id()))
        );
        drop(live);
        assert!(holder(dir).is_none());
    }

    #[test]
    fn writer_waits_for_a_brief_inspection() {
        let temp = tempfile::tempdir().unwrap();
        let inspector = owner(temp.path()).unwrap().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(inspector);
        });
        assert!(writer(temp.path(), "J1").is_ok());
        release.join().unwrap();
    }

    #[test]
    fn read_only_sees_committed_history_without_migrating_legacy_stores() {
        for version in [1, 2, 3, 4] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("midas");
            private_dir(&root).unwrap();
            let env = Env([("XDG_STATE_HOME".into(), tmp.path().to_str().unwrap().into())].into());
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let mut writer = rt.block_on(async {
                let mut db = SqliteConnection::connect_with(
                    &SqliteConnectOptions::new()
                        .filename(root.join("state.sqlite3"))
                        .create_if_missing(true),
                )
                .await
                .unwrap();
                let migrations = [
                    include_str!("schema.sql"),
                    include_str!("queue.sql"),
                    include_str!("tasks.sql"),
                    include_str!("retention.sql"),
                ];
                for sql in &migrations[..version] {
                    sqlx::raw_sql(sql).execute(&mut db).await.unwrap();
                }
                sqlx::raw_sql(
                    "INSERT INTO jobs VALUES('J1',1,'{}');
                    BEGIN IMMEDIATE;
                    INSERT INTO jobs VALUES('J2',2,'{}');",
                )
                .execute(&mut db)
                .await
                .unwrap();
                db
            });
            let mut reader = Store::read_only(&env).unwrap().unwrap();
            assert_eq!(reader.ids().unwrap(), ["J1"]);
            rt.block_on(sqlx::query("COMMIT").execute(&mut writer))
                .unwrap();
            assert_eq!(reader.ids().unwrap(), ["J2", "J1"]);
            assert!(reader
                .rt
                .block_on(sqlx::query("DELETE FROM jobs").execute(&mut reader.db))
                .is_err());
            let unchanged: i64 = rt
                .block_on(sqlx::query_scalar("PRAGMA user_version").fetch_one(&mut writer))
                .unwrap();
            assert_eq!(unchanged, version as i64);
            assert!(!root.join("jobs").exists());
        }
    }

    #[test]
    fn abandoned_direct_call_is_recovered_and_requires_a_new_collector_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::open(temp.path().into()).unwrap();
        let agent = AgentId::Codex;
        let call = DirectCall::start(store.root.clone(), agent, Some("spark")).unwrap();
        let _admission = store.admission().unwrap();
        assert!(store.active().unwrap());
        assert_eq!(
            store.estimates(agent, None).unwrap(),
            [(Some("spark".into()), true)]
        );
        // Releasing the per-call lock without recording a finish simulates process death.
        call._owner.unlock().unwrap();
        assert!(!store.active().unwrap());
        let finished = store.last_call(agent).unwrap().unwrap();
        assert_eq!(
            store.estimates(agent, Some(finished)).unwrap(),
            [(Some("spark".into()), false)]
        );
        assert!(store
            .estimates(agent, Some(finished + 1))
            .unwrap()
            .is_empty());
        drop(_admission);
        drop(call);
    }

    #[test]
    fn migrations_reopen_and_refuse_future_versions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let mut store = Store::open(root.clone()).unwrap();
        assert!(store.ids().unwrap().is_empty());
        drop(store);
        let mut store = Store::open(root.clone()).unwrap();
        store
            .rt
            .block_on(sqlx::query("PRAGMA user_version=7").execute(&mut store.db))
            .unwrap();
        drop(store);
        assert!(Store::open(root)
            .err()
            .unwrap()
            .to_string()
            .contains("version 7, upgrade midas"));
    }

    #[test]
    fn version_two_queue_survives_task_migration() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path().to_owned()).unwrap();
        let id = store.enqueue("project", "brief".into()).unwrap();
        store.rt.block_on(sqlx::raw_sql(
            "DROP INDEX jobs_by_project; DROP TABLE project_history; DROP TABLE context_symbols_v2; DROP TABLE expired_job_dirs; DROP INDEX jobs_updated; DROP VIEW ready_tasks; DROP VIEW unresolved; DROP TABLE task_edges; DROP TABLE tasks; PRAGMA user_version=2;"
        ).execute(&mut store.db)).unwrap();
        drop(store);
        let mut store = Store::open(tmp.path().to_owned()).unwrap();
        assert_eq!(store.queued("project").unwrap(), [(id, "brief".into())]);
        let count: i64 = store
            .rt
            .block_on(
                sqlx::query_scalar("SELECT count(*) FROM ready_tasks").fetch_one(&mut store.db),
            )
            .unwrap();
        assert_eq!(count, 0);
        let index: String = store
            .rt
            .block_on(
                sqlx::query_scalar("SELECT name FROM pragma_index_info('task_blocker')")
                    .fetch_one(&mut store.db),
            )
            .unwrap();
        assert_eq!(index, "blocker");
    }

    #[test]
    fn version_one_history_survives_and_failed_publication_does_not_consume_an_item() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let mut store = Store::open(root.clone()).unwrap();
        store.rt.block_on(sqlx::raw_sql(
            "DROP INDEX jobs_by_project; DROP TABLE project_history; DROP TABLE context_symbols_v2; DROP TABLE expired_job_dirs; DROP INDEX jobs_updated; DROP VIEW ready_tasks; DROP VIEW unresolved; DROP TABLE task_edges; DROP TABLE tasks; DROP TABLE backfill; DROP TABLE last_call; INSERT INTO jobs VALUES('Jold',1,'{}'); PRAGMA user_version=1;"
        ).execute(&mut store.db)).unwrap();
        drop(store);
        let mut store = Store::open(root).unwrap();
        assert_eq!(store.ids().unwrap(), ["Jold"]);
        let id = store.enqueue("repo", "{}".into()).unwrap();
        let mut job: Job=serde_json::from_value(json!({
            "id":"Jnew","brief":{"goal":"review"},"worktree":"/test","repository":"/test",
            "contributors":[],"branch":"main","base_sha":"a","policy_sha":"b","permission":"read-only",
            "agent":"codex","attempt":1,"status":"running","reason":"","duration_ms":0,
            "changed_paths":[],"scope_drift":[],"checks":[],"queue_id":id
        })).unwrap();
        store.rt.block_on(sqlx::raw_sql(
            "CREATE TRIGGER fail_before_publication BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'test rollback'); END;"
        ).execute(&mut store.db)).unwrap();
        assert!(store.save(&mut job, "started").is_err());
        assert_eq!(store.queued("repo").unwrap().len(), 1);
        assert_eq!(store.ids().unwrap(), ["Jold"]);
        assert!(store.queued("other").unwrap().is_empty());
        assert!(!store.remove("other", id).unwrap());
    }

    #[test]
    fn live_owner_prevents_recovery_and_sql_repairs_a_torn_export() {
        let temp = tempfile::tempdir().unwrap();
        let mut store = Store::open(temp.path().to_owned()).unwrap();
        let mut job: Job = serde_json::from_value(json!({
            "id":"J1","brief":{"goal":"goal"},"worktree":"/missing","repository":"/missing","contributors":[],"branch":"job",
            "base_sha":"a","policy_sha":"b","permission":"workspace-write","agent":"codex",
            "attempt":1,"status":"running","reason":"","duration_ms":0,
            "changed_paths":[],"scope_drift":[],"checks":[]
        }))
        .unwrap();
        let dir = store.dir(&job);
        private_dir(&dir).unwrap();
        let lock = owner(&dir).unwrap().unwrap();
        store.save(&mut job, "started").unwrap();
        assert_eq!(store.inspect("J1").unwrap().status, Status::Running);
        let path = dir.join("events.jsonl");
        let first = fs::read_to_string(&path).unwrap();
        fs::write(&path, "bad data").unwrap();
        fs::remove_file(dir.join("manifest.json")).unwrap();
        drop(lock);
        let attempt = dir.join("attempt-1");
        private_dir(&attempt).unwrap();
        let lease = super::super::preview_lease(&attempt).unwrap();
        lease.lock_shared().unwrap();
        let recovered = store.inspect("J1").unwrap();
        assert_eq!(recovered.status, Status::Interrupted);
        assert!(recovered.warnings[0].contains("preview still stopping"));
        drop(lease);
        assert!(dir.join("manifest.json").is_file());
        let lines = fs::read_to_string(&path).unwrap();
        assert!(lines.starts_with(&first));
        assert_eq!(lines.lines().count(), 3);
        fs::write(&path, &lines[..lines.len() - 3]).unwrap();
        fs::remove_file(dir.join("manifest.json")).unwrap();
        store.inspect("J1").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), lines);
    }
}
