//! Durable local jobs. Reading results never requires the original checkout.
pub(crate) mod budget;
pub(crate) mod context;
mod project;
mod queue;
mod retention;
mod run;
pub(crate) mod stats;
pub(super) mod store;
pub(crate) mod task;
mod workspace;

use crate::agent::{config::Env, AgentId, Permission};
use crate::core::{exit::CliResult, CliError, Ctx};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use store::Store;

#[derive(Subcommand)]
pub enum JobCmd {
    /// Run an inline goal, local task, JSON brief or offline SWA label in the foreground.
    Start(run::Start),
    /// Defer low-priority briefs until a subscription reset and an idle machine.
    Queue {
        #[command(subcommand)]
        cmd: queue::Command,
    },
    /// List local jobs, or inspect one job by ID.
    Status { id: Option<String> },
    /// Read a job's combined output log (including earlier attempts).
    Logs { id: String },
    /// Show checks, scope, review and outcome for a job.
    Report { id: String },
    /// Continue a stopped job in the same checkout with its original brief.
    Resume {
        id: String,
        /// Require this provider (otherwise prefer the previous writer when affordable).
        #[arg(long, short = 'a', value_enum)]
        agent: Option<AgentId>,
        /// Snapshot inspected edits after a stopped writing attempt, retaining its original patch.
        #[arg(long)]
        adopt_changes: bool,
        /// Omit generated context on this and subsequent attempts.
        #[arg(long)]
        no_context: bool,
    },
    /// Request cancellation of a live attempt and wait for its supervisor.
    Cancel { id: String },
    /// Record a human outcome for an exact revision. Never creates a commit.
    Accept {
        id: String,
        /// Full commit SHA (defaults to the tip of the job branch).
        #[arg(long)]
        commit: Option<String>,
        /// Record rejection instead, including the reason.
        #[arg(long, requires = "reason")]
        reject: bool,
        /// Human explanation of the outcome.
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Brief {
    goal: String,
    #[serde(default)]
    allowed_paths: Vec<String>,
    #[serde(default)]
    non_goals: Vec<String>,
    #[serde(default)]
    acceptance: Vec<String>,
    verification: Option<String>,
    branch: Option<String>,
    swa: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Status {
    Running,
    #[serde(rename = "blocked: auth")]
    Auth,
    Limited,
    Failed,
    Interrupted,
    Cancelled,
    ReadyForReview,
    Accepted,
    Rejected,
}

#[derive(Serialize, Deserialize)]
struct Outcome {
    revision: String,
    accepted: bool,
    reason: String,
}

#[derive(Serialize, Deserialize)]
struct Check {
    command: String,
    exit_code: i32,
    duration_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct CallUsage {
    finished_at: Option<i64>,
    attempt: u32,
    agent: AgentId,
    model: Option<String>,
    role: String,
    tokens: crate::agent::usage::Tokens,
}

#[derive(Serialize, Deserialize)]
struct Job {
    #[serde(skip_serializing_if = "Option::is_none")]
    project_key: Option<String>,
    category: Option<crate::agent::classify::Task>,
    #[serde(default)]
    no_context: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<task::Link>,
    #[serde(default)]
    usage: Vec<CallUsage>,
    queue_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<queue::Skip>,
    id: String,
    brief: Brief,
    worktree: PathBuf,
    repository: PathBuf,
    #[serde(default)]
    project: PathBuf,
    #[serde(default)]
    local_state: Option<String>,
    #[serde(default)]
    limits: Option<crate::agent::config::Limits>,
    #[serde(default)]
    units: Vec<crate::agent::resources::Unit>,
    // Names reference the original units, whose labels and step numbers
    // must survive until ownership has been verified and cleanup succeeds.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cleanup_pending: Vec<String>,
    #[serde(default)]
    slice_active: bool,
    #[serde(default)]
    warnings: Vec<String>,
    contributors: Vec<AgentId>,
    branch: String,
    base_sha: String,
    policy_sha: String,
    agent: AgentId,
    #[serde(default)]
    answer: String,
    model: Option<String>,
    permission: Permission,
    attempt: u32,
    status: Status,
    reason: String,
    duration_ms: u64,
    result_tree: Option<String>,
    patch_sha256: Option<String>,
    #[serde(default)]
    patch_file: Option<String>,
    changed_paths: Vec<String>,
    scope_drift: Vec<String>,
    checks: Vec<Check>,
    // Present only between successful verification and independent approval.
    // result_tree covers file contents, but not staged-only changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_review_index: Option<String>,
    review: Option<String>,
    outcome: Option<Outcome>,
}

impl Job {
    fn next_steps(&self, store: &Store) -> String {
        use std::fmt::Write;
        let mut text = String::new();
        if matches!(
            self.status,
            Status::Running | Status::Accepted | Status::Rejected
        ) {
            return text;
        }
        let _ = write!(
            text,
            "\nWorktree · {}\nReport · midas job report {}",
            self.worktree.display(),
            self.id
        );
        if self.status == Status::ReadyForReview {
            if self.permission != Permission::ReadOnly {
                text.push_str("\nCommit the reviewed changes in the worktree before accepting.");
            }
            let _ = write!(text, "\nAccept · midas job accept {}", self.id);
        } else {
            let handoff = store.dir(self).join("handoff.md");
            if handoff.is_file() {
                let _ = write!(text, "\nHandoff · {}", handoff.display());
            }
            let _ = write!(text, "\nResume · midas job resume {}", self.id);
        }
        text
    }

    fn show_stop(&self, ctx: &Ctx, store: &Store, skipped: &[queue::Skip]) {
        let steps = self.next_steps(store);
        ctx.out
            .data(self, |_| queue::with_skips(self.line() + &steps, skipped));
        if ctx.out.is_json() && !steps.is_empty() {
            ctx.out.hint(steps.trim_start());
        }
    }

    fn ensure_cleaned_up(&self) -> CliResult {
        if !self.cleanup_pending.is_empty() {
            return Err(CliError::expected(format!(
                "job {} has scope cleanup pending for {}",
                self.id,
                self.cleanup_pending.join(", ")
            )));
        }
        Ok(())
    }

    fn identity(&self) -> String {
        let status = serde_json::to_value(self.status).unwrap();
        format!("{} · {}", self.id, status.as_str().unwrap())
    }

    fn line(&self) -> String {
        format!(
            "{} · {} · {} · {}",
            self.identity(),
            self.branch,
            self.agent,
            self.reason
        )
    }

    fn report(&self) -> String {
        use std::fmt::Write;
        let mut text = format!("# {}\n\n{}\n\nWorktree `{}`\n\nBase `{}` · policy `{}` · attempt {}\n\nChanged files: {}\n\nScope drift: {}\n",
            self.line(),self.brief.goal,self.worktree.display(),self.base_sha,self.policy_sha,self.attempt,self.changed_paths.join(", "),self.scope_drift.join(", "));
        if let Some(link) = &self.task {
            let _ = writeln!(text, "\nTask {} · generation {}", link.id, link.generation);
        }
        for call in &self.usage {
            let _ = writeln!(
                text,
                "\nAttempt {} · {} · {} · tokens {}",
                call.attempt,
                call.role,
                call.agent,
                serde_json::to_value(&call.tokens).unwrap()
            );
        }
        for warning in &self.warnings {
            let _ = writeln!(text, "\nWarning: {warning}");
        }
        if !self.answer.is_empty() {
            let _ = writeln!(text, "\n## Agent\n\n{}\n", self.answer);
        }
        for check in &self.checks {
            let _ = writeln!(
                text,
                "- `{}` exited {} ({} ms)",
                check.command, check.exit_code, check.duration_ms
            );
        }
        if let Some(review) = &self.review {
            let _ = writeln!(text, "\n## Review\n\n{review}");
        }
        if let Some(outcome) = &self.outcome {
            let _ = writeln!(
                text,
                "\nRevision `{}` — {}",
                outcome.revision, outcome.reason
            );
        }
        text
    }
}

fn expected(e: anyhow::Error) -> CliError {
    CliError::expected(format!("{e:#}"))
}

// Read the current state on refusal, including when another writer won the lock.
fn job_error(store: &mut Store, id: &str, error: CliError) -> CliError {
    let Ok(job) = store.load(id) else {
        return error;
    };
    let context = format!("{} · Worktree · {}", job.identity(), job.worktree.display());
    match error {
        CliError::Expected(message) => CliError::expected(format!("{message}\n{context}")),
        CliError::Usage(message) => CliError::usage(format!("{message}\n{context}")),
        CliError::Tool(error) => CliError::tool(error.context(context)),
        other => other,
    }
}

pub fn run(ctx: &Ctx, cmd: JobCmd) -> CliResult {
    let env = Env::from_process();
    let root = store::state_root(&env)?;
    if matches!(
        cmd,
        JobCmd::Queue { .. }
            | JobCmd::Start(_)
            | JobCmd::Resume { .. }
            | JobCmd::Cancel { .. }
            | JobCmd::Accept { .. }
    ) {
        crate::agent::exec::nested_guard(&env, false).map_err(CliError::expected)?;
    }
    if let JobCmd::Queue { cmd } = cmd {
        return queue::run(ctx, &env, root, cmd);
    }
    if let JobCmd::Start(args) = cmd {
        return run::start(ctx, &env, root, args);
    }
    let mut store = Store::open(root)?;
    if matches!(cmd, JobCmd::Accept { .. } | JobCmd::Resume { .. }) {
        store.maintain(ctx, &env);
    }
    match cmd {
        JobCmd::Start(_) | JobCmd::Queue { .. } => unreachable!(),
        JobCmd::Resume {
            id,
            agent,
            adopt_changes,
            no_context,
        } => {
            return run::resume(ctx, &env, &mut store, &id, agent, adopt_changes, no_context)
                .map_err(|error| job_error(&mut store, &id, error))
        }
        JobCmd::Cancel { id } => return cancel(ctx, &mut store, &id),
        JobCmd::Accept {
            id,
            commit,
            reject,
            reason,
        } => {
            return accept(ctx, &mut store, &id, commit, reject, reason)
                .map_err(|error| job_error(&mut store, &id, error))
        }
        JobCmd::Status { id: None } => {
            let jobs = store
                .ids()?
                .into_iter()
                .map(|id| store.inspect(&id))
                .collect::<anyhow::Result<Vec<_>>>()?;
            ctx.out.data(&jobs, |_| {
                if jobs.is_empty() {
                    "No local jobs.".into()
                } else {
                    jobs.iter().map(Job::line).collect::<Vec<_>>().join("\n")
                }
            });
        }
        JobCmd::Status { id: Some(id) } => {
            let job = store.inspect(&id).map_err(expected)?;
            ctx.out.data(&job, |_| job.line() + &job.next_steps(&store));
        }
        JobCmd::Logs { id } => {
            let job = store.load(&id).map_err(expected)?;
            let data = std::fs::read(store.dir(&job).join("output.log"))?;
            let log = String::from_utf8_lossy(&data);
            ctx.out
                .data(&serde_json::json!({"id":id,"log":log}), |_| log.to_string());
        }
        JobCmd::Report { id } => {
            let job = store.inspect(&id).map_err(expected)?;
            ctx.out.data(&job, |_| job.report());
        }
    }
    Ok(())
}

fn cancel(ctx: &Ctx, store: &mut Store, id: &str) -> CliResult {
    let job = store.inspect(id).map_err(expected)?;
    if job.status != Status::Running {
        return Err(CliError::expected("job is not running"));
    }
    let marker = store
        .dir(&job)
        .join(format!("attempt-{}/cancel", job.attempt));
    std::fs::write(marker, b"cancel\n")?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        std::thread::sleep(std::time::Duration::from_millis(75));
        let current = store.inspect(id).map_err(expected)?;
        if current.attempt != job.attempt || current.status != Status::Running {
            current.show_stop(ctx, store, &[]);
            return if current.status == Status::Cancelled && current.attempt == job.attempt {
                Ok(())
            } else {
                Err(CliError::expected("attempt finished before cancellation"))
            };
        }
        if std::time::Instant::now() >= deadline {
            return Err(CliError::expected(
                "cancellation requested; supervisor still finishing, check job status",
            ));
        }
    }
}

fn accept(
    ctx: &Ctx,
    store: &mut Store,
    id: &str,
    commit: Option<String>,
    reject: bool,
    reason: Option<String>,
) -> CliResult {
    let job = store.load(id).map_err(expected)?;
    let _owner = store::writer(&store.dir(&job), id).map_err(expected)?;
    let mut job = store.load(id).map_err(expected)?;
    if job.status != Status::ReadyForReview {
        return Err(CliError::expected(
            "only a job ready for review can receive an outcome",
        ));
    }
    if reason.as_ref().is_some_and(|r| r.trim().is_empty()) {
        return Err(CliError::usage("reason must be nonempty"));
    }
    let branch_ref = format!("refs/heads/{}", job.branch);
    let repo = &job.repository;
    let revision = workspace::git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{branch_ref}^{{commit}}"),
        ],
    )
    .or_else(|error| {
        // A discarded branch must not strand a task in review. Never infer acceptance.
        if reject && commit.is_none() {
            Ok("unknown".to_owned())
        } else {
            Err(expected(error))
        }
    })?;
    if commit.is_some_and(|c| c != revision) {
        return Err(CliError::expected(
            "expected the full commit SHA at the tip of the job branch",
        ));
    }
    if !reject {
        let tree = workspace::git(repo, &["rev-parse", &format!("{revision}^{{tree}}")])?;
        let parents = workspace::git(repo, &["show", "-s", "--format=%P", &revision])?;
        let original = revision == job.base_sha;
        let matches = job.result_tree.as_ref() == Some(&tree)
            && if job.permission == Permission::ReadOnly {
                original
            } else {
                parents == job.base_sha
            };
        if !matches {
            return Err(CliError::expected("commit does not match the verified tree and base; commit the reviewed changes yourself before accepting"));
        }
    }
    let reason = reason.unwrap_or_else(|| "accepted by user".to_owned());
    job.status = if reject {
        Status::Rejected
    } else {
        Status::Accepted
    };
    job.reason = reason.clone();
    job.outcome = Some(Outcome {
        revision,
        accepted: !reject,
        reason,
    });
    store
        .save(&mut job, if reject { "rejected" } else { "accepted" })
        .map_err(store::publication_error)?;
    ctx.out.data(&job, |_| job.line());
    Ok(())
}

/// An attached dev supervisor holds a shared lease until its own children have
/// been reaped. The job only closes admission and waits, never signals a PID.
pub(super) struct PreviewLink {
    dir: PathBuf,
    _lease: std::fs::File,
    owner: std::fs::File,
}

impl PreviewLink {
    pub(super) fn attach(
        root: &std::path::Path,
        id: &str,
        inherited: Option<u32>,
    ) -> anyhow::Result<Self> {
        let mut store = Store::open(store::state_root(&Env::from_process())?)?;
        let job = store.load(id)?;
        anyhow::ensure!(
            job.status == Status::Running && inherited.is_none_or(|n| job.attempt == n),
            "job attempt is not running"
        );
        anyhow::ensure!(
            crate::flow::instance::Repo::at(root)?.toplevel == job.worktree,
            "job belongs to another checkout"
        );
        let dir = store.dir(&job).join(format!("attempt-{}", job.attempt));
        let lease = preview_lease(&dir)?;
        lease.lock_shared()?;
        let owner = std::fs::File::open(store.dir(&job).join("owner.lock"))?;
        let link = Self {
            dir,
            _lease: lease,
            owner,
        };
        anyhow::ensure!(!link.finished(), "job attempt has finished");
        Ok(link)
    }

    pub(super) fn finished(&self) -> bool {
        if self.dir.join("stop-previews").exists() {
            return true;
        }
        match self.owner.try_lock_shared() {
            Ok(()) => {
                let _ = self.owner.unlock();
                true
            }
            Err(std::fs::TryLockError::WouldBlock) => false,
            Err(_) => true,
        }
    }
}

fn preview_lease(dir: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(dir.join("previews.lock"))
}

fn stop_previews(attempt: &std::path::Path, wait: bool) -> std::io::Result<()> {
    std::fs::write(attempt.join("stop-previews"), b"")?;
    let lease = preview_lease(attempt)?;
    let start = std::time::Instant::now();
    loop {
        match lease.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if wait && start.elapsed().as_secs() < 15 => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "preview still stopping",
                ))
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[test]
fn preview_probe_releases_the_job_owner_immediately() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_owned();
    let owner = store::owner(&dir).unwrap().unwrap();
    let link = PreviewLink {
        owner: std::fs::File::open(dir.join("owner.lock")).unwrap(),
        _lease: preview_lease(&dir).unwrap(),
        dir: dir.clone(),
    };
    assert!(!link.finished());
    drop(owner);
    assert!(link.finished());
    assert!(store::owner(&dir).unwrap().is_some());
}
