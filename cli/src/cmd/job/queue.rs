//! Backfill is explicitly invoked and shares the foreground job supervisor.
//! Queue entries snapshot the brief, never permissions granted by a previous policy.
use super::{budget::Plan, expected, run as jobs, store, Brief, Store};
use crate::agent::{
    classify::classify,
    config::{Env, Settings},
    quota, route, AgentId, Permission,
};
use crate::cmd::agent;
use crate::core::{exit::CliResult, CliError, Ctx};
use crate::flow::instance::Repo;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(clap::Subcommand)]
pub enum Command {
    /// Save a brief for this project. Defaults to read-only. Full access is forbidden.
    Add {
        /// JSON brief path or offline SWA-123 label.
        source: String,
        #[command(flatten)]
        options: jobs::Options,
    },
    /// List pending briefs for this project.
    List,
    /// Remove one pending brief by its numeric ID.
    Remove { id: i64 },
    /// Run at most one eligible brief now, otherwise leave the queue untouched.
    RunDue,
}

#[derive(Serialize, Deserialize)]
struct Item {
    #[serde(default)]
    no_context: bool,
    brief: Brief,
    permission: Permission,
    agent: Option<AgentId>,
}

#[derive(Serialize)]
struct Entry {
    id: i64,
    #[serde(flatten)]
    item: Item,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Skip {
    id: i64,
    reason: String,
}

pub(super) struct Dispatch {
    pub id: i64,
    pub skipped: Vec<Skip>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Record {
    Pending(Entry),
    Invalid(Skip),
}

impl Record {
    fn decode((id, doc): (i64, String)) -> Self {
        match serde_json::from_str(&doc) {
            Ok(item) => Self::Pending(Entry { id, item }),
            Err(e) => Self::Invalid(Skip {
                id,
                reason: format!("invalid queue document: {e}"),
            }),
        }
    }

    fn line(&self) -> String {
        match self {
            Self::Pending(entry) => entry.line(),
            Self::Invalid(skip) => format!("{} · {}", skip.id, skip.reason),
        }
    }
}

impl Entry {
    fn line(&self) -> String {
        format!(
            "{} · {} · {} · {} · {}",
            self.id,
            self.item.brief.branch.as_deref().unwrap_or("?"),
            self.item.permission,
            self.item
                .agent
                .map(|id| id.to_string())
                .unwrap_or_else(|| "auto".into()),
            self.item.brief.goal
        )
    }
}

pub(super) fn run(ctx: &Ctx, env: &Env, root: PathBuf, cmd: Command) -> CliResult {
    let cwd = crate::manifest::resolve_root(&ctx.global)?.canonicalize()?;
    let repo = Repo::at(&cwd).map_err(expected)?;
    if root.starts_with(&repo.main_worktree) || root.starts_with(&repo.toplevel) {
        return Err(CliError::usage("job state must be outside the worktree"));
    }
    let project = repo
        .main_worktree
        .join(cwd.strip_prefix(&repo.toplevel).map_err(CliError::tool)?);
    let key = project
        .to_str()
        .context("queue needs a UTF-8 project path")?;
    let mut store = Store::open(root)?;
    match cmd {
        Command::Add {
            source,
            options: args,
        } => {
            let permission = args.permission.unwrap_or(Permission::ReadOnly);
            if permission == Permission::Full {
                return Err(CliError::usage(
                    "queued work cannot request full permissions",
                ));
            }
            let brief = args
                .load(Some(&source))
                .map_err(|e| CliError::usage(format!("{e:#}")))?;
            let prepared = jobs::prepare(ctx, env, &store.root, brief, Some(permission))?;
            let item = Item {
                no_context: args.no_context,
                brief: prepared.brief,
                permission,
                agent: args.agent,
            };
            store.maintain(ctx, env);
            let id = store.enqueue(key, serde_json::to_string(&item).map_err(CliError::tool)?)?;
            let entry = Entry { id, item };
            ctx.out.data(&entry, |_| entry.line());
        }
        Command::Remove { id } => {
            if !store.remove(key, id)? {
                return Err(CliError::expected(format!("unknown queue item {id}")));
            }
            ctx.out.data(&serde_json::json!({"removed":id}), |_| {
                format!("Removed queue item {id}")
            });
        }
        Command::List | Command::RunDue => {
            let entries: Vec<_> = store.queued(key)?.into_iter().map(Record::decode).collect();
            if matches!(cmd, Command::List) {
                ctx.out.data(&entries, |_| {
                    if entries.is_empty() {
                        "Queue empty.".into()
                    } else {
                        entries
                            .iter()
                            .map(Record::line)
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                });
            } else {
                return run_due(ctx, env, &mut store, entries);
            }
        }
    }
    Ok(())
}

pub(super) fn with_skips(mut summary: String, skipped: &[Skip]) -> String {
    use std::fmt::Write;
    for skip in skipped {
        let _ = write!(
            summary,
            "\nSkipped queue item {} · {}",
            skip.id, skip.reason
        );
    }
    summary
}

fn deferred(ctx: &Ctx, reason: &str, skipped: &[Skip]) -> CliResult {
    ctx.out.data(
        &serde_json::json!({"ran":false,"reason":reason,"skipped":skipped}),
        |_| with_skips(format!("Deferred · {reason}"), skipped),
    );
    Ok(())
}

fn memory_ok(meminfo: &str) -> bool {
    let kb = |key: &str| {
        meminfo
            .lines()
            .find(|l| l.starts_with(key))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()
    };
    matches!((kb("MemAvailable:"),kb("MemTotal:")), (Some(free),Some(total)) if total>0 && free>= (2*1024*1024).max(total/5))
}

fn cpu_ok(loadavg: &str, cpus: usize) -> bool {
    loadavg
        .split_whitespace()
        .next()
        .and_then(|n| n.parse::<f64>().ok())
        .is_some_and(|load| load >= 0.0 && load < cpus as f64 * 0.75)
}

fn busy(store: &mut Store) -> Result<Option<&'static str>> {
    if store.active()? {
        return Ok(Some("another midas job is active"));
    }
    let mut proc = PathBuf::from("/proc");
    if cfg!(debug_assertions) {
        if let Some(root) = std::env::var_os("MIDAS_TEST_PROC_ROOT") {
            proc = root.into();
        }
    }
    if !std::fs::read_to_string(proc.join("meminfo")).is_ok_and(|s| memory_ok(&s)) {
        return Ok(Some("insufficient or unknown memory headroom"));
    }
    let cpus = std::thread::available_parallelism().map_or(0, usize::from);
    if !std::fs::read_to_string(proc.join("loadavg")).is_ok_and(|s| cpu_ok(&s, cpus)) {
        return Ok(Some("high or unknown CPU load"));
    }
    Ok(None)
}

pub(super) fn defer(
    store: &mut Store,
    settings: &Settings,
    agent: AgentId,
    model: Option<&str>,
) -> Result<Option<&'static str>> {
    if let Some(reason) = busy(store)? {
        return Ok(Some(reason));
    }
    let now = quota::now_epoch();
    Ok((!Plan::read(settings, agent, None, now)?.backfill(
        model,
        now,
        store.last_call(agent)?,
        true,
    ))
    .then_some("window no longer due"))
}

fn run_due(ctx: &Ctx, env: &Env, store: &mut Store, entries: Vec<Record>) -> CliResult {
    if entries.is_empty() {
        return deferred(ctx, "queue empty", &[]);
    }
    let dir = store.root.join("backfill");
    store::private_dir(&dir)?;
    let Some(_runner) = store::owner(&dir)? else {
        return deferred(ctx, "another queue runner is active", &[]);
    };
    {
        let _guard = store.admission()?;
        if let Some(reason) = busy(store)? {
            return deferred(ctx, reason, &[]);
        }
    }
    let mut skipped = vec![];
    for record in entries {
        let skip = match record {
            Record::Invalid(skip) => skip,
            Record::Pending(entry) => {
                let id = entry.id;
                match dispatch(ctx, env, store, entry, &skipped) {
                    Ok(()) => return Ok(()),
                    // The start transaction consumes the item. Even an export error
                    // after commit must stop this tick, never launch a second job.
                    Err(error) if store.pending(id)? => Skip {
                        id,
                        reason: error.to_string(),
                    },
                    Err(error) => return Err(error),
                }
            }
        };
        if ctx.out.is_json() {
            ctx.out
                .warn(format!("Skipping queue item {} · {}", skip.id, skip.reason));
        }
        skipped.push(skip);
    }
    deferred(ctx, "no runnable item with fresh spare allowance", &skipped)
}

fn dispatch(ctx: &Ctx, env: &Env, store: &mut Store, entry: Entry, skipped: &[Skip]) -> CliResult {
    let Entry { id, item } = entry;
    if item.permission == Permission::Full {
        return Err(CliError::usage(
            "queued work cannot request full permissions",
        ));
    }
    let mut prep = jobs::prepare(ctx, env, &store.root, item.brief, Some(item.permission))?;
    prep.no_context = item.no_context;
    let now = quota::now_epoch();
    let settings = &prep.settings;
    let routing = &settings.shared.config.routing;
    let classification = classify(&prep.brief.goal, "");
    let ranked = route::rank(
        &agent::candidates(settings, now),
        &route::Request {
            permission: item.permission,
            outcomes: super::stats::learning(ctx, env, &prep.scope, classification.task),
            classification,
            strategy: settings.strategy(),
            soft_limit: routing.soft_limit,
            hard_limit: routing.hard_limit,
            forced: item.agent,
            model_override: None,
            excluded: agent::exclusions(ctx, env, &[], false, item.agent, false),
            now,
        },
    );
    for score in ranked
        .into_iter()
        .filter(|s| s.eligible && item.agent.is_none_or(|a| a == s.agent))
    {
        if Plan::read(settings, score.agent, None, now)?.backfill(
            score.model.as_deref(),
            now,
            store.last_call(score.agent)?,
            true,
        ) {
            // Cheap precheck. Launch checks again under admission after checkout.
            {
                let _guard = store.admission()?;
                if let Some(reason) = defer(store, settings, score.agent, score.model.as_deref())? {
                    return Err(CliError::expected(reason));
                }
            }
            return jobs::begin(
                ctx,
                env,
                store,
                prep,
                vec![(score.agent, score.model)],
                Some(Dispatch {
                    id,
                    skipped: skipped.to_vec(),
                }),
            );
        }
    }
    Err(CliError::expected(
        "no eligible reset window with fresh spare allowance",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cpu_load_must_be_known_and_leave_headroom() {
        for load in ["", "NaN", "-1", "3.0", "12.0 0.0"] {
            assert!(!cpu_ok(load, 4));
        }
        assert!(cpu_ok("2.99 3.5 2.5", 4));
        assert!(!cpu_ok("0", 0));
    }

    #[test]
    fn idle_requires_both_absolute_and_relative_available_memory() {
        assert!(!memory_ok(""));
        assert!(!memory_ok("MemTotal: 10000000 kB\nMemFree: 5000000 kB"));
        assert!(!memory_ok("MemTotal: 4000000 kB\nMemAvailable: 2000000 kB"));
        assert!(!memory_ok(
            "MemTotal: 20000000 kB\nMemAvailable: 3000000 kB"
        ));
        assert!(memory_ok("MemTotal: 20000000 kB\nMemAvailable: 4000000 kB"));
    }
}
