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
    Add(jobs::Start),
    /// List pending briefs for this project.
    List,
    /// Remove one pending brief by its numeric ID.
    Remove { id: i64 },
    /// Run at most one eligible brief now, otherwise leave the queue untouched.
    RunDue,
}

#[derive(Serialize, Deserialize)]
struct Item {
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
        Command::Add(args) => {
            let permission = args.permission.unwrap_or(Permission::ReadOnly);
            if permission == Permission::Full {
                return Err(CliError::usage(
                    "queued work cannot request full permissions",
                ));
            }
            let brief = args.load().map_err(|e| CliError::usage(format!("{e:#}")))?;
            let prepared = jobs::prepare(ctx, env, &store.root, brief, Some(permission))?;
            let item = Item {
                brief: prepared.brief,
                permission,
                agent: args.agent,
            };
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
            let entries = store
                .queued(key)?
                .into_iter()
                .map(|(id, doc)| {
                    Ok(Entry {
                        id,
                        item: serde_json::from_str(&doc)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            if matches!(cmd, Command::List) {
                ctx.out.data(&entries, |_| {
                    if entries.is_empty() {
                        "Queue empty.".into()
                    } else {
                        entries
                            .iter()
                            .map(Entry::line)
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

pub(super) fn skipped(ctx: &Ctx, reason: &str) -> CliResult {
    ctx.out
        .data(&serde_json::json!({"ran":false,"reason":reason}), |_| {
            format!("Deferred · {reason}")
        });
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

fn busy(store: &mut Store) -> Result<Option<&'static str>> {
    if store.active()? {
        return Ok(Some("another midas job is active"));
    }
    if !std::fs::read_to_string("/proc/meminfo").is_ok_and(|s| memory_ok(&s)) {
        return Ok(Some("insufficient or unknown memory headroom"));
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

pub(super) fn review_fits(
    store: &mut Store,
    settings: &Settings,
    agent: AgentId,
    model: Option<&str>,
) -> Result<bool> {
    let now = quota::now_epoch();
    Ok(Plan::read(settings, agent, Some(store), now)?.backfill(
        model,
        now,
        store.last_call(agent)?,
        false,
    ))
}

fn run_due(ctx: &Ctx, env: &Env, store: &mut Store, entries: Vec<Entry>) -> CliResult {
    if entries.is_empty() {
        return skipped(ctx, "queue empty");
    }
    let dir = store.root.join("backfill");
    store::private_dir(&dir)?;
    let Some(_runner) = store::owner(&dir)? else {
        return skipped(ctx, "another queue runner is active");
    };
    {
        let _guard = store.admission()?;
        if let Some(reason) = busy(store)? {
            return skipped(ctx, reason);
        }
    }
    for Entry { id, item } in entries {
        if item.permission == Permission::Full {
            return Err(CliError::usage(
                "queued work cannot request full permissions",
            ));
        }
        let prep = jobs::prepare(ctx, env, &store.root, item.brief, Some(item.permission))?;
        let now = quota::now_epoch();
        let settings = &prep.settings;
        let routing = &settings.shared.config.routing;
        let ranked = route::rank(
            &agent::candidates(settings, now),
            &route::Request {
                permission: item.permission,
                classification: classify(&prep.brief.goal, ""),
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
                return jobs::begin(
                    ctx,
                    env,
                    store,
                    prep,
                    (score.agent, score.model, None),
                    Some(id),
                );
            }
        }
    }
    skipped(ctx, "no eligible reset window with fresh spare allowance")
}

#[cfg(test)]
mod tests {
    use super::*;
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
