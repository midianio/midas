//! Project-local task graph. All eligibility checks and writes share a SQLite transaction.
use super::{expected, store, workspace, Brief, Store};
use crate::agent::{config::Env, exec};
use crate::core::{exit::CliResult, CliError, Ctx};
use crate::flow::instance::Repo;
use anyhow::{ensure, Context, Result};
use clap::{Args, Subcommand};
use serde::Serialize;
use sqlx::{Connection, Row, SqliteConnection};
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum Command {
    /// Save an offline goal or a full JSON job brief.
    Add(Add),
    /// List open tasks with no unresolved blockers or live claim, oldest first.
    Ready,
    /// Inspect a task and its dependencies, lease and generation.
    Show { id: i64 },
    /// Require BLOCKER to close before ID can be claimed.
    BlockOn { id: i64, blocker: i64 },
    /// Claim a ready task and return a new generation.
    Claim {
        id: i64,
        /// Worker name to match on subsequent updates.
        #[arg(long)]
        owner: String,
        /// Lease length in seconds, renewed by heartbeat.
        #[arg(long,default_value_t=300,value_parser=clap::value_parser!(i64).range(1..=86400))]
        lease_seconds: i64,
    },
    /// Renew a matching manual claim for its original duration.
    Heartbeat(Token),
    /// Return a manually claimed task to the ready pool.
    Release(Token),
    /// Complete a manually claimed task and unblock dependents.
    Close(Token),
}

#[derive(Args)]
pub struct Add {
    /// Goal text. Use --brief instead to include acceptance criteria or non-goals.
    #[arg(required_unless_present = "brief")]
    goal: Option<String>,
    /// Path to a JSON job brief.
    #[arg(long,conflicts_with_all=["goal","allow","branch","verify"])]
    brief: Option<PathBuf>,
    /// Optional offline SWA-123 label.
    #[arg(long)]
    swa: Option<String>,
    /// Allowed path glob for a writing job (repeatable).
    #[arg(long)]
    allow: Vec<String>,
    /// Branch for a job started from this task.
    #[arg(long)]
    branch: Option<String>,
    /// Base verification profile for the job.
    #[arg(long)]
    verify: Option<String>,
    /// Task ID that must close first (repeatable).
    #[arg(long)]
    blocked_by: Vec<i64>,
}

#[derive(Args)]
pub struct Token {
    id: i64,
    /// Worker name used at claim time.
    #[arg(long)]
    owner: String,
    /// Generation returned by claim.
    #[arg(long)]
    generation: i64,
}

impl Add {
    fn load(&self) -> Result<Brief> {
        let mut brief = match &self.brief {
            Some(path) => serde_json::from_slice(
                &std::fs::read(path).with_context(|| format!("read brief {}", path.display()))?,
            )?,
            None => Brief {
                goal: self.goal.clone().context("provide a goal or --brief")?,
                allowed_paths: self.allow.clone(),
                non_goals: vec![],
                acceptance: vec![],
                branch: self.branch.clone(),
                verification: self.verify.clone(),
                swa: None,
            },
        };
        if let Some(label) = &self.swa {
            ensure!(
                brief.swa.as_ref().is_none_or(|s| s == label),
                "conflicting SWA labels"
            );
            brief.swa = Some(label.clone());
        }
        brief.validate()?;
        Ok(brief)
    }
}

#[derive(Serialize)]
struct Task {
    id: i64,
    status: String,
    brief: Brief,
    blocked_by: Vec<i64>,
    unresolved: Vec<i64>,
    generation: i64,
    owner: Option<String>,
    expires_at: Option<i64>,
    lease_seconds: Option<i64>,
    job_id: Option<String>,
}

impl Task {
    fn line(&self) -> String {
        let mut line = format!("{} · {} · {}", self.id, self.status, self.brief.goal);
        if let Some(swa) = &self.brief.swa {
            line.push_str(&format!(" · {swa}"));
        }
        if !self.blocked_by.is_empty() {
            line.push_str(&format!(
                " · blocked by {:?} (unresolved {:?})",
                self.blocked_by, self.unresolved
            ));
        }
        if let (Some(owner), Some(until)) = (&self.owner, self.expires_at) {
            line.push_str(&format!(
                " · {owner} · generation {} · expires {}",
                self.generation,
                crate::date::utc_timestamp(until)
            ));
        } else if let Some(job) = &self.job_id {
            line.push_str(&format!(" · job {job}"));
        }
        line
    }
}

// Normalize linked worktrees and explicitly grouped local clones to the same primary.
fn project(ctx: &Ctx, env: &Env, root: &Path) -> Result<String, CliError> {
    let cwd = crate::manifest::resolve_root(&ctx.global)?.canonicalize()?;
    let repo = Repo::at(&cwd).map_err(expected)?;
    let rel = cwd.strip_prefix(&repo.toplevel).map_err(CliError::tool)?;
    let local = workspace::local(&repo, rel, env).map_err(expected)?;
    let siblings = &local.config.jobs.sibling_clones;
    let mut primary = repo.main_worktree.clone();
    if siblings
        .iter()
        .any(|p| p.canonicalize().ok().as_ref() == Some(&primary))
    {
        primary = siblings[0].canonicalize()?;
    }
    if [&repo.main_worktree, &repo.toplevel, &primary]
        .iter()
        .any(|p| root.starts_with(p))
    {
        return Err(CliError::usage("task state must be outside the worktree"));
    }
    primary
        .join(rel)
        .into_os_string()
        .into_string()
        .map_err(|_| CliError::usage("task needs a UTF-8 project path"))
}

pub fn run(ctx: &Ctx, cmd: Command) -> CliResult {
    let env = Env::from_process();
    if !matches!(cmd, Command::Ready | Command::Show { .. }) {
        exec::nested_guard(&env, false).map_err(CliError::expected)?;
    }
    let root = store::state_root(&env)?;
    let key = project(ctx, &env, &root)?;
    let mut store = Store::open(root)?;
    let detail = matches!(cmd, Command::Show { .. });
    let result = store.rt.block_on(execute(&mut store.db, &key, cmd))?;
    match result {
        Output::Ready(tasks) => ctx.out.data(&tasks, |_| {
            if tasks.is_empty() {
                "No ready tasks.".into()
            } else {
                tasks.iter().map(Task::line).collect::<Vec<_>>().join("\n")
            }
        }),
        Output::One(task) => ctx.out.data(&task, |_| {
            let mut line = task.line();
            if detail {
                let brief = &task.brief;
                for (label, values) in [
                    ("Branch", brief.branch.as_slice()),
                    ("Verification", brief.verification.as_slice()),
                    ("Allowed paths", brief.allowed_paths.as_slice()),
                    ("Non-goals", brief.non_goals.as_slice()),
                    ("Acceptance", brief.acceptance.as_slice()),
                ] {
                    if !values.is_empty() {
                        line.push_str(&format!("\n  {label} · {}", values.join(", ")));
                    }
                }
            }
            line
        }),
    }
    Ok(())
}

enum Output {
    Ready(Vec<Task>),
    One(Box<Task>),
}

async fn execute(db: &mut SqliteConnection, key: &str, cmd: Command) -> Result<Output, CliError> {
    // Never wait on brief file I/O with the database write lock held.
    let document = if let Command::Add(args) = &cmd {
        let brief = args.load().map_err(|e| CliError::usage(format!("{e:#}")))?;
        Some(serde_json::to_string(&brief).map_err(CliError::tool)?)
    } else {
        None
    };
    let read = matches!(cmd, Command::Ready | Command::Show { .. });
    let mut tx = db
        .begin_with(if read { "BEGIN" } else { "BEGIN IMMEDIATE" })
        .await
        .map_err(CliError::tool)?;
    let id = match &cmd {
        Command::Ready => None,
        Command::Show { id } => Some(*id),
        Command::Add(args) => {
            let id = sqlx::query("INSERT INTO tasks(project,brief) VALUES(?,?)")
                .bind(key)
                .bind(document)
                .execute(&mut *tx)
                .await
                .map_err(CliError::tool)?
                .last_insert_rowid();
            for &blocker in &args.blocked_by {
                edge(&mut tx, key, id, blocker).await?;
            }
            Some(id)
        }
        Command::BlockOn { id, blocker } => {
            edge(&mut tx, key, *id, *blocker).await?;
            Some(*id)
        }
        Command::Claim {
            id,
            owner,
            lease_seconds,
        } => {
            if owner.trim().is_empty() {
                return Err(CliError::usage("owner must be nonempty"));
            }
            claim(&mut tx, key, *id, owner, *lease_seconds, None).await?;
            Some(*id)
        }
        Command::Heartbeat(token) | Command::Release(token) | Command::Close(token) => {
            let change = match cmd {
                Command::Heartbeat(_) => "expires_at=unixepoch()+lease_seconds",
                Command::Release(_) => "owner=NULL,expires_at=NULL,lease_seconds=NULL",
                _ => "status='closed',owner=NULL,expires_at=NULL,lease_seconds=NULL",
            };
            let sql = format!(
                "UPDATE tasks SET {change} WHERE project=? AND id=? AND status='open'
                AND job_id IS NULL AND owner=? AND generation=?"
            );
            let result = sqlx::query(&sql)
                .bind(key)
                .bind(token.id)
                .bind(&token.owner)
                .bind(token.generation)
                .execute(&mut *tx)
                .await
                .map_err(CliError::tool)?;
            if result.rows_affected() != 1 {
                return Err(CliError::expected(
                    "no matching manual claim (check owner and generation)",
                ));
            }
            Some(token.id)
        }
    };
    let mut tasks = select(&mut tx, key, id).await?;
    let output = match id {
        None => Output::Ready(tasks),
        Some(id) => Output::One(Box::new(
            tasks
                .pop()
                .ok_or_else(|| CliError::expected(format!("unknown task {id}")))?,
        )),
    };
    tx.commit().await.map_err(CliError::tool)?;
    Ok(output)
}

async fn select(db: &mut SqliteConnection, key: &str, id: Option<i64>) -> Result<Vec<Task>> {
    let rows = sqlx::query(
        "SELECT t.*, t.expires_at>unixepoch() AS live,
            (SELECT json_group_array(blocker ORDER BY blocker) FROM task_edges WHERE task=t.id) AS blockers,
            (SELECT json_group_array(blocker ORDER BY blocker) FROM unresolved WHERE task=t.id) AS remaining
        FROM tasks t WHERE project=? AND (id=? OR (? IS NULL AND id IN (SELECT id FROM ready_tasks)))
        ORDER BY t.id",
    )
    .bind(key)
    .bind(id)
    .bind(id)
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| {
            let live = row.try_get::<Option<bool>, _>("live")?.unwrap_or(false);
            let status: String = row.try_get("status")?;
            Ok(Task {
                id: row.try_get("id")?,
                brief: serde_json::from_str(row.try_get("brief")?)?,
                generation: row.try_get("generation")?,
                blocked_by: serde_json::from_str(row.try_get("blockers")?)?,
                unresolved: serde_json::from_str(row.try_get("remaining")?)?,
                owner: row.try_get::<Option<String>, _>("owner")?.filter(|_| live),
                expires_at: row
                    .try_get::<Option<i64>, _>("expires_at")?
                    .filter(|_| live),
                lease_seconds: row
                    .try_get::<Option<i64>, _>("lease_seconds")?
                    .filter(|_| live),
                job_id: row
                    .try_get::<Option<String>, _>("job_id")?
                    .filter(|_| live || status != "open"),
                status,
            })
        })
        .collect()
}

async fn edge(db: &mut SqliteConnection, key: &str, id: i64, blocker: i64) -> Result<(), CliError> {
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tasks t JOIN tasks b ON t.project=b.project
        WHERE t.project=? AND t.id=? AND b.id=? AND t.status='open'
        AND (t.expires_at IS NULL OR t.expires_at<=unixepoch()))",
    )
    .bind(key)
    .bind(id)
    .bind(blocker)
    .fetch_one(&mut *db)
    .await
    .map_err(CliError::tool)?;
    if !valid {
        return Err(CliError::expected(
            "need an open unclaimed task and a blocker in this project",
        ));
    }
    let cycle: bool = sqlx::query_scalar(
        "WITH RECURSIVE upstream(id) AS (
        SELECT ? UNION SELECT e.blocker FROM task_edges e JOIN upstream u ON u.id=e.task
    ) SELECT EXISTS(SELECT 1 FROM upstream WHERE id=?)",
    )
    .bind(blocker)
    .bind(id)
    .fetch_one(&mut *db)
    .await
    .map_err(CliError::tool)?;
    if cycle {
        return Err(CliError::expected("dependency would create a cycle"));
    }
    // Editing prerequisites after expiry must fence the old worker just like replacement.
    sqlx::query(
        "UPDATE tasks SET owner=NULL,job_id=NULL,expires_at=NULL,lease_seconds=NULL WHERE id=?",
    )
    .bind(id)
    .execute(&mut *db)
    .await
    .map_err(CliError::tool)?;
    sqlx::query("INSERT INTO task_edges(task,blocker) VALUES(?,?) ON CONFLICT DO NOTHING")
        .bind(id)
        .bind(blocker)
        .execute(db)
        .await
        .map_err(CliError::tool)?;
    Ok(())
}

async fn claim(
    db: &mut SqliteConnection,
    key: &str,
    id: i64,
    owner: &str,
    seconds: i64,
    job: Option<&str>,
) -> Result<i64, CliError> {
    sqlx::query_scalar(
        "UPDATE tasks SET generation=generation+1, owner=?, lease_seconds=?,
        expires_at=unixepoch()+?,job_id=? WHERE project=? AND id=? AND id IN (SELECT id FROM ready_tasks)
        RETURNING generation",
    )
    .bind(owner)
    .bind(seconds)
    .bind(seconds)
    .bind(job)
    .bind(key)
    .bind(id)
    .fetch_optional(db)
    .await
    .map_err(CliError::tool)?
    .ok_or_else(|| not_ready(id))
}

fn not_ready(id: i64) -> CliError {
    CliError::expected(format!(
        "task {id} is not ready or does not belong to this project"
    ))
}

// Keep the project key with the job so a resume does not depend on the caller's cwd.
#[derive(Clone, Serialize, serde::Deserialize)]
pub(super) struct Link {
    pub id: i64,
    pub generation: i64,
    project: String,
}

pub(super) fn load(ctx: &Ctx, env: &Env, root: &Path, id: i64) -> Result<(Brief, Link), CliError> {
    let link = Link {
        id,
        generation: 0,
        project: project(ctx, env, root)?,
    };
    let mut store = Store::open(root.to_owned())?;
    let brief = link.ready(&mut store)?;
    Ok((brief, link))
}

impl Link {
    /// Early refusal avoids checkout work. The publishing transaction checks again.
    pub fn ready(&self, store: &mut Store) -> Result<Brief, CliError> {
        let doc: String = store
            .rt
            .block_on(
                sqlx::query_scalar("SELECT brief FROM ready_tasks WHERE project=? AND id=?")
                    .bind(&self.project)
                    .bind(self.id)
                    .fetch_optional(&mut store.db),
            )
            .map_err(CliError::tool)?
            .ok_or_else(|| not_ready(self.id))?;
        let brief: Brief = serde_json::from_str(&doc).map_err(CliError::tool)?;
        brief.validate().map_err(expected)?;
        Ok(brief)
    }
}

const JOB_LEASE: i64 = 60;

/// Called inside the same immediate transaction as job, attempt, event and outcome writes.
pub(super) async fn transition(
    db: &mut SqliteConnection,
    job: &mut super::Job,
    kind: &str,
) -> Result<()> {
    use super::Status;
    let Some(link) = &mut job.task else {
        return Ok(());
    };
    match kind {
        "started" => {
            link.generation = claim(
                db,
                &link.project,
                link.id,
                &job.id,
                JOB_LEASE,
                Some(&job.id),
            )
            .await?;
        }
        "finished" | "interrupted" => {
            let review = job.status == Status::ReadyForReview;
            let result = sqlx::query(
                "UPDATE tasks SET status=?, job_id=?, owner=NULL,expires_at=NULL,lease_seconds=NULL
                 WHERE id=? AND project=? AND generation=? AND job_id=? AND status='open'",
            )
            .bind(if review { "review" } else { "open" })
            .bind(review.then_some(&job.id))
            .bind(link.id)
            .bind(&link.project)
            .bind(link.generation)
            .bind(&job.id)
            .execute(db)
            .await?;
            if result.rows_affected() != 1 && review {
                // Preserve evidence for the old job, never publish a late result for acceptance.
                job.status = Status::Failed;
                job.reason = "task claim was replaced before handoff".into();
            }
        }
        "accepted" | "rejected" => {
            let accepted = job.status == Status::Accepted;
            let result = sqlx::query(
                "UPDATE tasks SET status=?,job_id=? WHERE id=? AND project=? AND generation=?
                 AND job_id=? AND status='review'",
            )
            .bind(if accepted { "closed" } else { "open" })
            .bind(accepted.then_some(&job.id))
            .bind(link.id)
            .bind(&link.project)
            .bind(link.generation)
            .bind(&job.id)
            .execute(db)
            .await?;
            if result.rows_affected() != 1 {
                return Err(CliError::expected("task no longer awaits this job generation").into());
            }
        }
        _ => {}
    }
    Ok(())
}

/// Renew independently of the supervisor, including during long commands and queue waits.
/// Losing the claim asks the existing supervisor to stop only its own processes.
pub(super) struct Heartbeat {
    stop: std::sync::mpsc::Sender<()>,
    worker: std::thread::JoinHandle<Result<()>>,
}

impl Heartbeat {
    pub fn start(
        root: PathBuf,
        link: Link,
        job: String,
        interrupted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        let (stop, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = renew(root, link, job, wait);
            if result.is_err() {
                interrupted.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            result
        });
        Self { stop, worker }
    }

    pub fn stop(self) -> Result<()> {
        drop(self.stop);
        self.worker
            .join()
            .map_err(|_| anyhow::anyhow!("task heartbeat thread failed"))?
    }
}

fn renew(
    root: PathBuf,
    link: Link,
    job: String,
    wait: std::sync::mpsc::Receiver<()>,
) -> Result<()> {
    use std::time::{Duration, Instant};
    let mut store = None;
    let mut confirmed = Instant::now();
    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
        wait.recv_timeout(Duration::from_secs(5))
    {
        let mut attempt = || -> Result<u64> {
            if store.is_none() {
                store = Some(Store::open(root.clone())?);
            }
            let store = store.as_mut().unwrap();
            Ok(store
                .rt
                .block_on(
                    sqlx::query(
                        "UPDATE tasks SET expires_at=unixepoch()+lease_seconds
                     WHERE project=? AND id=? AND generation=? AND job_id=? AND status='open'",
                    )
                    .bind(&link.project)
                    .bind(link.id)
                    .bind(link.generation)
                    .bind(&job)
                    .execute(&mut store.db),
                )?
                .rows_affected())
        };
        match attempt() {
            Ok(1) => confirmed = Instant::now(),
            Ok(_) => anyhow::bail!("task claim was replaced"),
            Err(e) if confirmed.elapsed().as_secs() >= JOB_LEASE as u64 => return Err(e),
            Err(_) => store = None, // Reconnect on the next tick, including after a failed open.
        }
    }
    Ok(())
}
