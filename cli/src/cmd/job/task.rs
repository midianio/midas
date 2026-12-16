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
    /// Attach a missing or invalid Swarm label to an open, unclaimed task.
    Link {
        id: i64,
        #[arg(long)]
        swa: String,
    },
    /// List legacy tasks that need a Swarm label, including blocked tasks.
    Unlinked,
    /// List open tasks with no unresolved blockers or live claim, oldest first.
    Ready,
    /// Inspect a task and its dependencies, lease and generation.
    Show { id: i64 },
    /// Require BLOCKER to close before ID can be claimed.
    BlockOn { id: i64, blocker: i64 },
    /// Remove a prerequisite from an open, unclaimed task.
    Unblock { id: i64, blocker: i64 },
    /// Remove open unclaimed sub-work with no dependents.
    Remove { id: i64 },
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
    /// Required offline label, e.g. --swa SWA-123, even with --brief.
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
        let label = self
            .swa
            .as_deref()
            .context("task add requires --swa SWA-123")?;
        ensure!(super::run::swa(label), "expected --swa SWA-123");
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
        ensure!(
            brief.swa.as_deref().is_none_or(|s| s == label),
            "conflicting SWA labels in --brief and --swa"
        );
        brief.swa = Some(label.to_owned());
        brief.validate()?;
        Ok(brief)
    }
}

#[derive(Serialize)]
struct Task {
    id: i64,
    status: String,
    brief: Option<Brief>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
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
        let Some(brief) = &self.brief else {
            return format!(
                "{} · {}",
                self.id,
                self.reason.as_deref().unwrap_or("invalid brief")
            );
        };
        let mut line = format!("{} · {} · {}", self.id, self.status, brief.goal);
        if let Some(reason) = &self.reason {
            line.push_str(&format!(" · {reason}"));
        } else if let Some(swa) = &brief.swa {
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

// Keep aliases in state, never in the checkout. On filesystems with birth times
// the Git directory survives a same-filesystem rename without confusing reused inodes.
fn identity(primary: &Path, rel: &Path) -> Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = primary.join(".git").metadata()?;
        if let Ok(birth) = meta.created() {
            return Ok(format!(
                "{}:{}:{}:{}",
                meta.dev(),
                meta.ino(),
                birth.duration_since(std::time::UNIX_EPOCH)?.as_nanos(),
                rel.display()
            ));
        }
    }
    Ok(primary.join(rel).display().to_string())
}

pub(super) fn project(ctx: &Ctx, env: &Env, root: &Path) -> Result<(Store, String), CliError> {
    let cwd = crate::manifest::resolve_root(&ctx.global)?.canonicalize()?;
    let repo = Repo::at(&cwd).map_err(expected)?;
    let rel = cwd.strip_prefix(&repo.toplevel).map_err(CliError::tool)?;
    let local = workspace::local(&repo, rel, env).map_err(expected)?;
    let siblings = &local.config.jobs.sibling_clones;
    let paths = if siblings
        .iter()
        .any(|p| p.canonicalize().ok().as_ref() == Some(&repo.main_worktree))
    {
        siblings.as_slice()
    } else {
        std::slice::from_ref(&repo.main_worktree)
    };
    let mut aliases = vec![];
    for path in paths {
        let primary = path
            .canonicalize()
            .with_context(|| format!("cannot resolve task checkout {}", path.display()))
            .map_err(expected)?;
        if root.starts_with(&primary) || root.starts_with(&repo.toplevel) {
            return Err(CliError::usage("task state must be outside the worktree"));
        }
        let legacy = primary
            .join(rel)
            .into_os_string()
            .into_string()
            .map_err(|_| CliError::usage("task needs a UTF-8 project path"))?;
        let alias = identity(&primary, rel)
            .with_context(|| format!("identify task checkout {}", primary.display()))
            .map_err(expected)?;
        aliases.push((alias, legacy));
    }
    let mut store = Store::open(root.to_owned())?;
    let key = store
        .rt
        .block_on(resolve_project(&mut store.db, aliases))
        .map_err(expected)?;
    Ok((store, key))
}

async fn resolve_project(
    db: &mut SqliteConnection,
    aliases: Vec<(String, String)>,
) -> Result<String> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let mut keys = std::collections::BTreeSet::<String>::new();
    let mut previous = None;
    for (alias, legacy) in &aliases {
        // Recognize pre-alias v3 tasks. Never silently combine independent graphs.
        let rows:Vec<String> = sqlx::query_scalar(
            "SELECT project FROM task_projects WHERE identity=? AND project IN (SELECT project FROM tasks)
             UNION SELECT project FROM tasks WHERE project=?")
            .bind(alias).bind(legacy).fetch_all(&mut *tx).await?;
        keys.extend(rows);
        if previous.is_none() {
            previous = sqlx::query_scalar("SELECT project FROM task_projects WHERE identity=?")
                .bind(alias)
                .fetch_optional(&mut *tx)
                .await?;
        }
    }
    ensure!(
        keys.len() <= 1,
        "sibling checkouts have distinct task projects {keys:?}, check sibling_clones"
    );
    let key = match keys.pop_first().or(previous) {
        Some(key) => key,
        None => {
            sqlx::query_scalar("SELECT lower(hex(randomblob(16)))")
                .fetch_one(&mut *tx)
                .await?
        }
    };
    for (alias, _) in aliases {
        sqlx::query("INSERT INTO task_projects VALUES(?,?) ON CONFLICT(identity) DO UPDATE SET project=excluded.project
            WHERE task_projects.project != excluded.project")
            .bind(alias).bind(&key).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(key)
}

pub fn run(ctx: &Ctx, cmd: Command) -> CliResult {
    let env = Env::from_process();
    if !matches!(
        cmd,
        Command::Ready | Command::Unlinked | Command::Show { .. }
    ) {
        exec::nested_guard(&env, false).map_err(CliError::expected)?;
    }
    let root = store::state_root(&env)?;
    let (mut store, key) = project(ctx, &env, &root)?;
    let unlinked = matches!(cmd, Command::Unlinked);
    let detail = matches!(cmd, Command::Show { .. });
    let result = store
        .rt
        .block_on(execute(&mut store.db, &store.root, &key, cmd))?;
    match result {
        Output::Removed(id) => ctx.out.data(&serde_json::json!({"removed":id}), |_| {
            format!("Removed task {id}")
        }),
        Output::List(tasks) => ctx.out.data(&tasks, |_| {
            if tasks.is_empty() {
                if unlinked {
                    "No unlinked tasks."
                } else {
                    "No ready tasks."
                }
                .into()
            } else {
                tasks.iter().map(Task::line).collect::<Vec<_>>().join("\n")
            }
        }),
        Output::One(task) => ctx.out.data(&task, |_| {
            let mut line = task.line();
            if let Some(brief) = task.brief.as_ref().filter(|_| detail) {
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
    Removed(i64),
    List(Vec<Task>),
    One(Box<Task>),
}

async fn execute(
    db: &mut SqliteConnection,
    root: &Path,
    key: &str,
    cmd: Command,
) -> Result<Output, CliError> {
    // Never wait on brief file I/O with the database write lock held.
    let document = if let Command::Add(args) = &cmd {
        let brief = args.load().map_err(|e| CliError::usage(format!("{e:#}")))?;
        Some(serde_json::to_string(&brief).map_err(CliError::tool)?)
    } else {
        None
    };
    let read = matches!(
        cmd,
        Command::Ready | Command::Unlinked | Command::Show { .. }
    );
    let mut tx = db
        .begin_with(if read { "BEGIN" } else { "BEGIN IMMEDIATE" })
        .await
        .map_err(CliError::tool)?;
    // Expiry allows explicit takeover. Do not let a graph edit silently
    // displace a running supervisor between lease renewals. BEGIN IMMEDIATE
    // prevents a new claim from publishing between this probe and the edit.
    if let Command::Link { id, .. }
    | Command::Remove { id }
    | Command::BlockOn { id, .. }
    | Command::Unblock { id, .. } = &cmd
    {
        let job: Option<String> = sqlx::query_scalar(
            "SELECT job_id FROM tasks WHERE project=? AND id=? AND status='open'
             AND job_id IS NOT NULL",
        )
        .bind(key)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(CliError::tool)?;
        if let Some(job) = job {
            if !store::valid_job_id(&job) {
                return Err(CliError::expected("invalid stored job id"));
            }
            let dir = root.join("jobs").join(&job);
            if dir.try_exists()? && store::owner(&dir)?.is_none() {
                return Err(CliError::expected(format!(
                    "task still has a live job {job}"
                )));
            }
        }
    }
    let id = match &cmd {
        Command::Ready | Command::Unlinked => None,
        Command::Link { id, swa } => {
            if !super::run::swa(swa) {
                return Err(CliError::usage("expected --swa SWA-123"));
            }
            let doc: String = sqlx::query_scalar(
                "SELECT brief FROM tasks WHERE project=? AND id=? AND status='open'
                 AND (expires_at IS NULL OR expires_at<=unixepoch())",
            )
            .bind(key)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(CliError::tool)?
            .ok_or_else(|| CliError::expected("need an open unclaimed task in this project"))?;
            let mut brief: Brief = serde_json::from_str(&doc)
                .map_err(|e| CliError::expected(format!("invalid task brief: {e}")))?;
            if linked(&brief) {
                return Err(CliError::expected("task already has a valid SWA link"));
            }
            brief.swa = Some(swa.clone());
            brief.validate().map_err(expected)?;
            // Fence any expired claim just as a dependency edit does.
            sqlx::query(
                "UPDATE tasks SET brief=json_set(brief,'$.swa',?), owner=NULL, job_id=NULL,
                         expires_at=NULL, lease_seconds=NULL WHERE id=?",
            )
            .bind(swa)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(CliError::tool)?;
            Some(*id)
        }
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
                edge(&mut tx, key, id, blocker, false).await?;
            }
            Some(id)
        }
        Command::Remove { id } => {
            // Roll back outgoing edge removal too if any prerequisite guard fails.
            sqlx::query("DELETE FROM task_edges WHERE task=?")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(CliError::tool)?;
            let result = sqlx::query(
                "DELETE FROM tasks WHERE project=? AND id=? AND status='open'
                AND (expires_at IS NULL OR expires_at<=unixepoch())
                AND NOT EXISTS(SELECT 1 FROM task_edges WHERE blocker=?)",
            )
            .bind(key)
            .bind(id)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(CliError::tool)?;
            if result.rows_affected() != 1 {
                return Err(CliError::expected(
                    "need an open unclaimed task with no dependents in this project",
                ));
            }
            tx.commit().await.map_err(CliError::tool)?;
            return Ok(Output::Removed(*id));
        }
        Command::BlockOn { id, blocker } | Command::Unblock { id, blocker } => {
            edge(
                &mut tx,
                key,
                *id,
                *blocker,
                matches!(cmd, Command::Unblock { .. }),
            )
            .await?;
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
    let unlinked = matches!(cmd, Command::Unlinked);
    let mut tasks = select(&mut tx, key, id, unlinked).await?;
    if unlinked {
        tasks.retain(|task| task.brief.as_ref().is_some_and(|b| !linked(b)));
    }
    let output = match id {
        None => Output::List(tasks),
        Some(id) => Output::One(Box::new(
            tasks
                .pop()
                .ok_or_else(|| CliError::expected(format!("unknown task {id}")))?,
        )),
    };
    tx.commit().await.map_err(CliError::tool)?;
    Ok(output)
}

fn linked(brief: &Brief) -> bool {
    brief.swa.as_deref().is_some_and(super::run::swa)
}

fn needs_link(id: i64) -> String {
    format!("needs a SWA link (midas task link {id} --swa SWA-123)")
}

async fn select(
    db: &mut SqliteConnection,
    key: &str,
    id: Option<i64>,
    all: bool,
) -> Result<Vec<Task>> {
    let rows = sqlx::query(
        "SELECT t.*, t.expires_at>unixepoch() AS live,
            (SELECT json_group_array(blocker ORDER BY blocker) FROM task_edges WHERE task=t.id) AS blockers,
            (SELECT json_group_array(blocker ORDER BY blocker) FROM unresolved WHERE task=t.id) AS remaining
        FROM tasks t WHERE project=? AND (? OR id=? OR (? IS NULL AND id IN (SELECT id FROM ready_tasks)))
        ORDER BY t.id",
    )
    .bind(key)
    .bind(all)
    .bind(id)
    .bind(id)
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| {
            let live = row.try_get::<Option<bool>, _>("live")?.unwrap_or(false);
            let status: String = row.try_get("status")?;
            let parsed = (|| -> Result<Brief> {
                let mut brief: Brief = serde_json::from_str(row.try_get("brief")?)?;
                // Preserve the stored label for inspection, even if it needs repair.
                let label = brief.swa.take();
                brief.validate()?;
                brief.swa = label;
                Ok(brief)
            })();
            let (brief, reason) = match parsed {
                Ok(brief) if !linked(&brief) => (Some(brief), Some(needs_link(row.try_get("id")?))),
                Ok(brief) => (Some(brief), None),
                Err(e) => (None, Some(format!("invalid task brief: {e:#}"))),
            };
            Ok(Task {
                id: row.try_get("id")?,
                brief,
                reason,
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

async fn edge(
    db: &mut SqliteConnection,
    key: &str,
    id: i64,
    blocker: i64,
    remove: bool,
) -> Result<(), CliError> {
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
    // Editing prerequisites after expiry must fence the old worker just like replacement.
    sqlx::query(
        "UPDATE tasks SET owner=NULL,job_id=NULL,expires_at=NULL,lease_seconds=NULL WHERE id=?",
    )
    .bind(id)
    .execute(&mut *db)
    .await
    .map_err(CliError::tool)?;
    if remove {
        sqlx::query("DELETE FROM task_edges WHERE task=? AND blocker=?")
            .bind(id)
            .bind(blocker)
            .execute(&mut *db)
            .await
            .map_err(CliError::tool)?;
        return Ok(());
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
    ready_brief(db, key, id).await?;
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
    let (mut store, project) = project(ctx, env, root)?;
    let link = Link {
        id,
        generation: 0,
        project,
    };
    let brief = link.ready(&mut store)?;
    Ok((brief, link))
}

pub(super) fn brief(store: &mut Store, key: &str, id: i64) -> Result<Brief, CliError> {
    let task = store
        .rt
        .block_on(select(&mut store.db, key, Some(id), false))?
        .pop()
        .ok_or_else(|| CliError::expected(format!("unknown task {id}")))?;
    task.brief
        .ok_or_else(|| CliError::expected(task.reason.unwrap_or_default()))
}

impl Link {
    /// Early refusal avoids checkout work. The publishing transaction checks again.
    pub fn ready(&self, store: &mut Store) -> Result<Brief, CliError> {
        store
            .rt
            .block_on(ready_brief(&mut store.db, &self.project, self.id))
    }
}

async fn ready_brief(db: &mut SqliteConnection, project: &str, id: i64) -> Result<Brief, CliError> {
    let doc: String = sqlx::query_scalar("SELECT brief FROM ready_tasks WHERE project=? AND id=?")
        .bind(project)
        .bind(id)
        .fetch_optional(db)
        .await
        .map_err(CliError::tool)?
        .ok_or_else(|| not_ready(id))?;
    let brief: Brief = serde_json::from_str(&doc)
        .map_err(|e| CliError::expected(format!("invalid task brief: {e}")))?;
    if !linked(&brief) {
        return Err(CliError::expected(needs_link(id)));
    }
    brief.validate().map_err(expected)?;
    Ok(brief)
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
