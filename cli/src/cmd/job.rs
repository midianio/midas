//! Durable local jobs. Reading results never requires the original checkout.
mod store;

use crate::agent::{config::Env, AgentId, Permission};
use crate::core::{exit::CliResult, CliError, Ctx};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use store::Store;

#[derive(Subcommand)]
pub enum JobCmd {
    /// List local jobs, or inspect one job by ID.
    Status { id: Option<String> },
    /// Read a job's combined output log (including earlier attempts).
    Logs { id: String },
    /// Show checks, scope, review and outcome for a job.
    Report { id: String },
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
struct Job {
    id: String,
    brief: Brief,
    worktree: PathBuf,
    branch: String,
    base_sha: String,
    policy_sha: String,
    agent: AgentId,
    model: Option<String>,
    permission: Permission,
    attempt: u32,
    status: Status,
    reason: String,
    duration_ms: u64,
    result_tree: Option<String>,
    patch_sha256: Option<String>,
    changed_paths: Vec<String>,
    scope_drift: Vec<String>,
    checks: Vec<Check>,
    review: Option<String>,
    outcome: Option<Outcome>,
}

impl Job {
    fn line(&self) -> String {
        let status = serde_json::to_value(self.status).unwrap();
        format!(
            "{} · {} · {} · {} · {}",
            self.id,
            status.as_str().unwrap(),
            self.branch,
            self.agent,
            self.reason
        )
    }

    fn report(&self) -> String {
        use std::fmt::Write;
        let mut text = format!("# {}\n\n{}\n\nWorktree `{}`\n\nBase `{}` · policy `{}` · attempt {}\n\nChanged files: {}\n\nScope drift: {}\n",
            self.line(),self.brief.goal,self.worktree.display(),self.base_sha,self.policy_sha,self.attempt,self.changed_paths.join(", "),self.scope_drift.join(", "));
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

pub fn run(ctx: &Ctx, cmd: JobCmd) -> CliResult {
    let env = Env::from_process();
    let root = store::state_root(&env)?;
    let mut store = Store::open(root)?;
    match cmd {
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
            ctx.out.data(&job, |_| job.line());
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
