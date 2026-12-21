//! Agent commands share config, quota, exclusions and process supervision.
//! Planning, status and config inspection never launch an agent.

mod council;
pub(super) use council::{plan_job_review, JobReview};

use crate::agent::adapter::{self, RunSpec};
use crate::agent::classify::classify;
use crate::agent::config::{self, Env, Settings, LOCAL_NAME};
use crate::agent::council::Workspace;
use crate::agent::exec::{self, Attempt, Plan, ProcessRunner};
use crate::agent::quota::{self, human_duration, Scope, Usage};
use crate::agent::route::{self, Candidate, Decision, Request};
use crate::agent::{AgentId, Permission, Strategy};
use crate::core::exit::{CliError, CliResult};
use crate::core::Ctx;
use clap::{Args, Subcommand};
use serde_json::json;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Subcommand)]
pub enum AgentCmd {
    /// Run a prompt headlessly on the best available agent, with safe fallback.
    Run(RunArgs),
    /// Show which agent a prompt would go to, and why. Launches nothing.
    Explain(RouteArgs),
    /// Run a read-only panel of specialists and synthesize their findings.
    Council(council::CouncilArgs),
    /// Request one independent read-only review of <base>...HEAD.
    Review(council::ReviewArgs),
    /// Installed agent CLIs, plans, and quota windows.
    Status {
        /// Explicitly run enabled Omarchy usage collectors before displaying status.
        #[arg(long)]
        refresh: bool,
    },
    /// Agent configuration (`midas.toml [agents]` + `midas.local.toml`).
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
}

#[derive(Subcommand)]
pub enum ConfigCmd {
    /// Validate both config files and show what is in effect (exit 2 on any error).
    Check,
}

#[derive(Args)]
pub struct RouteArgs {
    /// The prompt.
    #[arg(short = 'p', long)]
    pub prompt: String,
    /// Read extra context (a diff, a log) from stdin and append it to the prompt.
    #[arg(long)]
    pub stdin: bool,
    /// Use this agent instead of routing (it must be installed and enabled).
    #[arg(long, short = 'a', value_enum)]
    pub agent: Option<AgentId>,
    /// Model for `--agent` (never carried to another provider).
    #[arg(long, requires = "agent")]
    pub model: Option<String>,
    /// Reasoning effort to pass through (e.g. low | medium | high).
    #[arg(long)]
    pub effort: Option<String>,
    /// Routing strategy (default: midas.local.toml, else the repo's `[agents.routing]`).
    #[arg(long, value_enum)]
    pub strategy: Option<Strategy>,
    /// Agents to leave out (comma-separated).
    #[arg(long, value_enum, value_delimiter = ',')]
    pub exclude: Vec<AgentId>,
    /// Leave out the agent midas is being called from (an independent second opinion).
    #[arg(long)]
    pub second_opinion: bool,
    /// Permission profile (default and ceiling come from the base branch's `[agents.permissions]`).
    #[arg(long, value_enum)]
    pub permission: Option<Permission>,
}

#[derive(Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub route: RouteArgs,
    /// Never try another agent, whatever the failure.
    #[arg(long)]
    pub no_fallback: bool,
    /// Seconds before the agent's whole process group is killed (default: `[agents.routing]`).
    #[arg(long, value_name = "SECS")]
    pub timeout: Option<u64>,
    /// Allow a launch from inside an agent that midas itself started.
    #[arg(long)]
    pub allow_nested: bool,
}

pub fn run(ctx: &Ctx, cmd: AgentCmd) -> CliResult {
    match cmd {
        AgentCmd::Run(args) => run_agent(ctx, args),
        AgentCmd::Explain(args) => explain(ctx, args),
        AgentCmd::Council(args) => council::council(ctx, args),
        AgentCmd::Review(args) => council::review(ctx, args),
        AgentCmd::Status { refresh } => status(ctx, refresh),
        AgentCmd::Config {
            cmd: ConfigCmd::Check,
        } => config_check(ctx),
    }
}

fn config_error(e: anyhow::Error) -> CliError {
    CliError::usage(format!(
        "agent config is invalid — {e:#} (see `midas agent config check`)"
    ))
}

fn load_usage(settings: &Settings, now: i64) -> BTreeMap<AgentId, Usage> {
    let dir = settings.detection.usage_dir.as_deref();
    AgentId::ALL
        .into_iter()
        .map(|id| {
            (
                id,
                quota::read_usage(dir, id, now, settings.stale_after_secs()),
            )
        })
        .collect()
}

pub(super) fn exclusions(
    ctx: &Ctx,
    env: &Env,
    exclude: &[AgentId],
    second_opinion: bool,
    forced: Option<AgentId>,
    allow_nested: bool,
) -> BTreeMap<AgentId, String> {
    let mut excluded: BTreeMap<AgentId, String> = exclude
        .iter()
        .map(|id| (*id, "excluded via --exclude".to_string()))
        .collect();
    let caller = exec::caller_agent(env);
    if second_opinion {
        match caller {
            Some(c) if forced != Some(c) => {
                excluded.insert(c, format!("the calling agent ({c}), via --second-opinion"));
            }
            Some(_) => {}
            None => ctx
                .out
                .warn("--second-opinion: not running inside a known agent, nothing to exclude"),
        }
    }
    // Claude Code refuses to start inside another Claude Code session.
    if caller == Some(AgentId::Claude) && !allow_nested && forced != Some(AgentId::Claude) {
        excluded
            .entry(AgentId::Claude)
            .or_insert_with(|| "avoiding a nested claude session".into());
    }

    excluded
}

pub(super) fn candidates(settings: &Settings, now: i64) -> BTreeMap<AgentId, Candidate> {
    load_usage(settings, now)
        .into_iter()
        .map(|(id, usage)| {
            (
                id,
                Candidate {
                    settings: settings.agent(id),
                    usage,
                },
            )
        })
        .collect()
}

/// Everything `run` and `explain` share: resolved config, the full prompt, and a decision.
struct Routed {
    settings: Settings,
    env: Env,
    workspace: Workspace,
    prompt: String,
    permission: Permission,
    decision: Decision,
    outcome_project: Option<PathBuf>,
}

fn execution_workspace(ctx: &Ctx) -> Result<Workspace, CliError> {
    let root = crate::manifest::resolve_root(&ctx.global)?.canonicalize()?;
    Ok(Workspace::new(root)?)
}

fn route_prompt(ctx: &Ctx, args: &RouteArgs, allow_nested: bool) -> Result<Routed, CliError> {
    if let Some(agent) = args.agent.filter(|id| args.exclude.contains(id)) {
        return Err(CliError::expected(format!(
            "usage: --agent {agent} conflicts with --exclude {agent}"
        )));
    }
    let workspace = execution_workspace(ctx)?;
    let env = Env::from_process();
    let settings = Settings::load(&workspace.root, &env).map_err(config_error)?;
    let policy = &settings.shared.config;

    let mut context = String::new();
    if args.stdin {
        std::io::stdin().read_to_string(&mut context)?;
    }
    let prompt = args.prompt.trim();
    if prompt.is_empty() && context.trim().is_empty() {
        return Err(CliError::usage("the prompt is empty"));
    }
    let full_prompt = if context.trim().is_empty() {
        prompt.to_string()
    } else {
        format!("{prompt}\n\n---\n{context}")
    };

    let permission = args.permission.unwrap_or(policy.permissions.default);
    if permission > policy.permissions.max {
        return Err(CliError::usage(format!(
            "--permission {permission} is above this repo's ceiling ({}, from {})",
            policy.permissions.max, settings.shared.source
        )));
    }
    for (what, value) in [("--model", &args.model), ("--effort", &args.effort)] {
        if value
            .as_ref()
            .is_some_and(|v| v.is_empty() || v.starts_with('-'))
        {
            return Err(CliError::usage(format!("{what} needs a name, not a flag")));
        }
    }

    let excluded = exclusions(
        ctx,
        &env,
        &args.exclude,
        args.second_opinion,
        args.agent,
        allow_nested,
    );
    let now = quota::now_epoch();
    let candidates = candidates(&settings, now);
    let classification = classify(prompt, &context);
    let (outcome_project, outcomes) =
        crate::cmd::job::stats::prompt_learning(ctx, &env, &workspace.root, classification.task);
    let decision = route::route(
        &candidates,
        &Request {
            permission,
            outcomes,
            classification,
            strategy: args.strategy.unwrap_or_else(|| settings.strategy()),
            soft_limit: policy.routing.soft_limit,
            hard_limit: policy.routing.hard_limit,
            forced: args.agent,
            model_override: args.model.clone(),
            excluded,
            now,
        },
    )
    .map_err(CliError::expected)?;

    Ok(Routed {
        workspace,
        settings,
        env,
        prompt: full_prompt,
        permission,
        decision,
        outcome_project,
    })
}

/// The ordered attempts: the selected agent, then (when fallback is on) the other eligible ones,
/// each with its own model — a `--model` never follows the run to another provider.
fn attempts(r: &Routed, effort: Option<&str>, fallback: bool) -> Vec<Attempt> {
    let take = if fallback { usize::MAX } else { 1 };
    r.decision
        .fallback_order
        .iter()
        .take(take)
        .map(|id| Attempt {
            agent: *id,
            model: r.decision.score(*id).and_then(|s| s.model.clone()),
            effort: effort
                .map(str::to_string)
                .or_else(|| r.settings.agent(*id).effort),
        })
        .collect()
}

fn headline(r: &Routed) -> String {
    let d = &r.decision;
    let model = d
        .model
        .as_deref()
        .map(|m| format!(" ({m})"))
        .unwrap_or_default();
    let how = if d.forced {
        "forced"
    } else if d.recovery {
        "recovery: every usable agent is over its limit"
    } else {
        d.strategy.as_str()
    };
    format!(
        "{}{model} · {} · {} · {how}",
        d.selected,
        d.classification.task.as_str(),
        r.permission
    )
}

fn explain(ctx: &Ctx, args: RouteArgs) -> CliResult {
    let r = route_prompt(ctx, &args, false)?;
    let d = &r.decision;
    // The argv `run` would use, with the prompt elided (it may be large, or private).
    let attempt = attempts(&r, args.effort.as_deref(), false).remove(0);
    let inv = adapter::build(&RunSpec {
        private_prompt: false,
        agent: attempt.agent,
        permission: r.permission,
        model: attempt.model.as_deref(),
        effort: attempt.effort.as_deref(),
        prompt: "<prompt>",
        cwd: &r.workspace.root,
        scratch: Path::new("<scratch>"),
        in_git: r.workspace.in_git,
    })?;
    let prompt_via = if inv.stdin.is_some() { "stdin" } else { "argv" };

    let value = json!({
        "selected": d.selected,
        "model": d.model,
        "strategy": d.strategy,
        "forced": d.forced,
        "recovery": d.recovery,
        "fallback_order": d.fallback_order,
        "permission": r.permission,
        "policy_source": r.settings.shared.source,
        "policy_trusted": r.settings.shared.trusted,
        "classification": d.classification,
        "ranking": d.ranking,
        "outcome_project": r.outcome_project,
        "command": { "program": inv.program, "args": inv.args, "prompt_via": prompt_via },
        "warnings": r.settings.warnings,
    });
    ctx.out.data(&value, |s| {
        let mut o = format!("{}\n", s.bold(&headline(&r)));
        match &r.outcome_project {
            Some(path) => o.push_str(&format!("  Outcome project · {} (last 30 days)\n", path.display())),
            None => o.push_str("  No Git project for outcomes · static fit\n"),
        }
        o.push_str(&format!(
            "  signals: {}\n",
            d.classification.signals.join(", ")
        ));
        for sc in &d.ranking {
            let mark = if sc.agent == d.selected {
                s.green("→")
            } else if sc.eligible {
                s.dim("·")
            } else {
                s.red("✗")
            };
            o.push_str(&format!(
                "  {mark} {:<7} {:>6.1}  task {:.1} · quota {:.1} · pacing {:+.1} · pref {:.1} · penalty {:.1}\n",
                sc.agent.as_str(), sc.total, sc.task, sc.quota, sc.pacing, sc.preference, sc.penalty
            ));
            let fit = sc.affinity;
            let rate = |value: Option<f64>| value.map_or_else(|| "unknown".into(), |r| format!("{:.1}%", r * 100.0));
            o.push_str(&format!(
                "      prior {:.1}% · observed {} ({} decisions) · pooled {} · weight {:.1}% · fit {:.1}%\n",
                fit.prior * 100.0, rate(fit.observed), fit.samples, rate(fit.pooled),
                fit.weight * 100.0, fit.effective * 100.0
            ));
            for line in &sc.reasons {
                o.push_str(&format!("      {}\n", s.dim(line)));
            }
            for line in &sc.warnings {
                o.push_str(&format!("      {}\n", s.yellow(line)));
            }
        }
        let order: Vec<&str> = d.fallback_order.iter().map(|a| a.as_str()).collect();
        o.push_str(&format!("  fallback order: {}\n", order.join(" → ")));
        o.push_str(&format!(
            "  would run: {} {}  (prompt via {prompt_via})\n",
            inv.program,
            inv.args.join(" ")
        ));
        o.push_str(&format!("  policy: {}", r.settings.shared.source));
        for w in &r.settings.warnings {
            o.push_str(&format!("\n  {} {w}", s.yellow("⚠")));
        }
        o
    });
    Ok(())
}

pub(super) fn interrupt_flag() -> Arc<AtomicBool> {
    let interrupted = Arc::new(AtomicBool::new(false));
    {
        let flag = Arc::clone(&interrupted);
        // Ctrl-C / SIGTERM: the runner tears the child's process group down, then we report.
        let _ = ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst));
    }
    interrupted
}

/// Direct commands publish usage for job admission, but never require a
/// writable store or an affordable plan. Keep state out of the observed tree.
fn track_calls(
    env: &Env,
    workspace: &Workspace,
) -> impl Fn(AgentId, Option<&str>) -> Option<super::job::store::DirectCall> {
    use super::job::store;
    let root = store::state_root(env)
        .ok()
        .filter(|root| !root.starts_with(&workspace.top));
    move |agent, model| store::DirectCall::start(root.clone()?, agent, model).ok()
}

fn run_agent(ctx: &Ctx, args: RunArgs) -> CliResult {
    let process_env = Env::from_process();
    exec::nested_guard(&process_env, args.allow_nested).map_err(CliError::expected)?;

    let r = route_prompt(ctx, &args.route, args.allow_nested)?;
    exec::nested_permission(&process_env, r.permission).map_err(CliError::expected)?;
    if r.permission == Permission::Full
        && !ctx.confirm(
            &format!(
                "Run {} with FULL permissions (no sandbox, no approvals)?",
                r.decision.selected
            ),
            false,
        )?
    {
        return Err(CliError::expected("aborted"));
    }

    for w in &r.settings.warnings {
        ctx.out.warn(w);
    }
    ctx.out.step(headline(&r));
    if let Some(score) = r.decision.score(r.decision.selected) {
        for w in &score.warnings {
            ctx.out.warn(format!("{}: {w}", score.agent));
        }
    }

    let routing = &r.settings.shared.config.routing;
    let fallback = routing.fallback && !args.no_fallback && !r.decision.forced;
    let attempts = attempts(&r, args.route.effort.as_deref(), fallback);
    let timeout = Duration::from_secs(args.timeout.unwrap_or(routing.timeout_seconds).max(1));

    // A private scratch dir for prompt/result files — outside the work tree, removed afterwards.
    let scratch = std::env::temp_dir().join(format!(
        "midas-agent-{}-{}",
        std::process::id(),
        quota::now_epoch()
    ));
    std::fs::create_dir_all(&scratch)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700))?;
    }

    let interrupted = interrupt_flag();
    let mut runner = ProcessRunner {
        interrupted,
        echo: Some(ctx.out),
    };
    let cwd = &r.workspace.root;
    let report = exec::run_with_fallback(
        &Plan {
            attempts: &attempts,
            permission: r.permission,
            prompt: &r.prompt,
            cwd,
            in_git: r.workspace.in_git,
            fallback,
            timeout,
            scratch: &scratch,
            env: &r.env,
        },
        &mut runner,
        &mut || exec::tree_state(cwd),
        &mut |line| ctx.out.warn(format!("falling back — {line}")),
        track_calls(&r.env, &r.workspace),
    );
    let _ = std::fs::remove_dir_all(&scratch);
    let report = report?;

    ctx.out
        .data(&report, |_| report.output.trim_end().to_string());

    if report.read_only_violation {
        return Err(CliError::expected(format!(
            "{} ran read-only but the working tree changed or could not be verified — inspect `git status` before trusting this run",
            report.agent
        )));
    }
    // A provider can exit successfully even when the supervisor lost Git.
    if report.exit_code == 0 {
        if let Some(failure) = report.attempts.last().and_then(|a| a.detail.as_deref()) {
            return Err(CliError::expected(failure));
        }
    } else {
        let why = report
            .attempts
            .last()
            .and_then(|a| a.detail.clone())
            .unwrap_or_else(|| "failed".into());
        return Err(CliError::expected(format!(
            "{} exited with {} — {why}",
            report.agent, report.exit_code
        )));
    }
    Ok(())
}

fn status(ctx: &Ctx, refresh: bool) -> CliResult {
    let root = crate::manifest::resolve_root(&ctx.global)?;
    let env = Env::from_process();
    let mut settings = Settings::load(&root, &env).map_err(config_error)?;
    let mut fresh = BTreeMap::new();
    if refresh {
        use exec::Runner;
        let mut runner = ProcessRunner {
            interrupted: interrupt_flag(),
            echo: None,
        };
        for id in AgentId::ALL {
            if !settings.agent(id).enabled {
                continue;
            }
            let program = format!("omarchy-agent-usage-{id}");
            let Some(path) = crate::proc::on_path(&program) else {
                settings
                    .warnings
                    .push(format!("{program} unavailable, using cached usage"));
                continue;
            };
            let out = runner.run(
                &adapter::Invocation {
                    program: path.to_string_lossy().into_owned(),
                    args: vec!["--force".into()],
                    stdin: None,
                    files: vec![],
                    result_file: None,
                    structured: false,
                },
                &root,
                &[],
                Duration::from_secs(6),
            );
            if out.interrupted {
                return Err(CliError::Interrupted);
            }
            let usage = quota::parse_usage(
                id,
                &out.stdout,
                quota::now_epoch(),
                settings.stale_after_secs(),
            );
            if out.code() == 0
                && usage.found
                && (!usage.windows.is_empty() || !usage.status_text.is_empty())
            {
                fresh.insert(id, usage);
            } else {
                settings
                    .warnings
                    .push(format!("{program} failed, using cached usage"));
            }
        }
    }
    let now = quota::now_epoch();
    let mut usage = load_usage(&settings, now);
    usage.extend(fresh);

    let agents: Vec<serde_json::Value> = AgentId::ALL
        .into_iter()
        .map(|id| {
            let s = settings.agent(id);
            let u = &usage[&id];
            let windows: Vec<serde_json::Value> = u
                .windows
                .iter()
                .map(|w| {
                    json!({
                        "label": w.label,
                        "used": w.used_at(now),
                        "resets_in_seconds": w.secs_until_reset(now),
                        "duration_seconds": w.duration_secs,
                        "scope": w.scope,
                    })
                })
                .collect();
            json!({
                "agent": id,
                "name": id.display_name(),
                "installed": s.installed,
                "path": settings.detection.clis.get(&id).cloned().flatten(),
                "enabled": s.enabled,
                "plan": s.plan.clone().or_else(|| (!u.plan.is_empty()).then(|| u.plan.clone())),
                "premium": s.premium,
                "reserve": s.reserve,
                "model": s.model,
                "fallback_models": s.fallback_models,
                "usage_found": u.found,
                "ready": u.ready,
                "stale": u.stale,
                "age_seconds": u.age_secs,
                "auth_issue": u.auth_issue(),
                "status_text": u.status_text,
                "today_tokens": u.today_tokens,
                "windows": windows,
            })
        })
        .collect();

    let value = json!({
        "agents": agents,
        "usage_dir": settings.detection.usage_dir,
        "ram_mb": settings.detection.ram_mb,
        "local_config": settings.local.path,
        "policy_source": settings.shared.source,
        "warnings": settings.warnings,
    });
    ctx.out.data(&value, |st| {
        let mut o = String::new();
        for id in AgentId::ALL {
            let s = settings.agent(id);
            let u = &usage[&id];
            let (mark, state) = if !s.installed {
                (st.dim("·"), "not installed")
            } else if !s.enabled {
                (st.dim("·"), "disabled")
            } else if u.auth_issue() {
                (st.red("✗"), "needs sign-in")
            } else {
                (st.green("✓"), "ready")
            };
            let plan = s.plan.clone().unwrap_or_else(|| u.plan.clone());
            let mut tags = vec![state.to_string()];
            if id == AgentId::Agy {
                tags.push("write-only (not used for read-only jobs, councils or reviews)".into());
            }
            if !plan.is_empty() {
                tags.push(plan);
            }
            if s.premium {
                tags.push(format!("premium, reserve {:.0}%", s.reserve * 100.0));
            }
            if let Some(m) = &s.model {
                tags.push(format!("model {m}"));
            }
            o.push_str(&format!(
                "  {mark} {:<13} {}\n",
                st.bold(id.as_str()),
                tags.join(" · ")
            ));
            if !s.installed {
                continue;
            }
            for w in &u.windows {
                let reset = w
                    .secs_until_reset(now)
                    .map(|r| format!("resets in {}", human_duration(r)))
                    .unwrap_or_else(|| "no reset time".into());
                let scope = match &w.scope {
                    Scope::Plan => String::new(),
                    Scope::Model(m) => format!(" [{m} only]"),
                };
                o.push_str(&format!(
                    "      {:<22} {:>4.0}%  {reset}{scope}\n",
                    w.label,
                    w.used_at(now) * 100.0
                ));
            }
            if u.windows.is_empty() {
                let why = u
                    .note
                    .clone()
                    .unwrap_or_else(|| "no limits reported".into());
                o.push_str(&format!("      {}\n", st.dim(&why)));
            }
            if u.stale {
                let age = u
                    .age_secs
                    .map(human_duration)
                    .unwrap_or_else(|| "unknown age".into());
                o.push_str(&format!(
                    "      {}\n",
                    st.yellow(&format!("stale ({age} old)"))
                ));
            }
            if !u.status_text.is_empty() {
                o.push_str(&format!("      {}\n", st.dim(&u.status_text)));
            }
        }
        for w in &settings.warnings {
            o.push_str(&format!("  {} {w}\n", st.yellow("⚠")));
        }
        o.trim_end().to_string()
    });
    Ok(())
}

/// `git check-ignore` / `ls-files` verdicts for the local file at `root`.
fn local_file_hygiene(root: &Path, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
    if !root.join(LOCAL_NAME).is_file() {
        return;
    }
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .ok()
            .map(|o| o.status.success())
    };
    if git(&["rev-parse", "--git-dir"]) != Some(true) {
        return;
    }
    if git(&["ls-files", "--error-unmatch", LOCAL_NAME]) == Some(true) {
        errors.push(format!(
            "{LOCAL_NAME} is tracked by git — it is personal and must never be committed (`git rm --cached {LOCAL_NAME}`)"
        ));
    } else if git(&["check-ignore", "-q", LOCAL_NAME]) != Some(true) {
        warnings.push(format!(
            "{LOCAL_NAME} is not git-ignored — run `midas sync` to add it to .gitignore"
        ));
    }
}

fn config_check(ctx: &Ctx) -> CliResult {
    let root = crate::manifest::resolve_root(&ctx.global)?;
    let env = Env::from_process();
    let mut errors: Vec<String> = Vec::new();
    let mut warnings = vec![format!("agy: {}", adapter::AGY_READ_ONLY)];

    let shared = config::load_shared(&root)
        .map_err(|e| errors.push(format!("midas.toml: {e:#}")))
        .ok();
    let local = config::load_local(&config::local_candidates(&root, &env))
        .map_err(|e| errors.push(format!("{e:#}")))
        .ok();
    local_file_hygiene(&root, &mut errors, &mut warnings);

    let settings = match (shared, local) {
        (Some(shared), Some(local)) => {
            let detection = config::detect_machine(&local.config, &env);
            Some(Settings::resolve(shared, local, detection))
        }
        _ => None,
    };
    if let Some(s) = &settings {
        warnings.extend(s.warnings.iter().cloned());
        if !AgentId::ALL.into_iter().any(|id| s.agent(id).enabled) {
            warnings.push(
                "no agent CLI is installed and enabled — `midas agent run` has nothing to route to"
                    .into(),
            );
        }
    }

    let agents: BTreeMap<AgentId, config::AgentSettings> = settings
        .iter()
        .flat_map(|s| AgentId::ALL.into_iter().map(|id| (id, s.agent(id))))
        .collect();
    let value = json!({
        "ok": errors.is_empty(),
        "errors": errors,
        "warnings": warnings,
        "shared": settings.as_ref().map(|s| &s.shared),
        "local": settings.as_ref().map(|s| &s.local),
        "detection": settings.as_ref().map(|s| &s.detection),
        "agents": agents,
        "effective": settings.as_ref().map(|s| json!({
            "strategy": s.strategy(),
            "stale_after_seconds": s.stale_after_secs(),
            "memory_max_bytes": s.limits().memory_max,
            "memory_high_bytes": s.limits().memory_high,
            "slice_memory_max_bytes": s.limits().slice_memory_max,
        })),
    });
    ctx.out.data(&value, |st| {
        let mut o = String::new();
        for e in &errors {
            o.push_str(&format!("  {} {e}\n", st.red("✗")));
        }
        if let Some(s) = &settings {
            let p = &s.shared.config;
            let trust = if s.shared.trusted {
                ""
            } else {
                " — untrusted"
            };
            o.push_str(&format!(
                "  {} policy from {}{trust}\n",
                st.green("✓"),
                s.shared.source
            ));
            o.push_str(&format!(
                "      permissions: default {}, max {}\n",
                p.permissions.default, p.permissions.max
            ));
            o.push_str(&format!(
                "      routing: {} · soft {:.0}% · hard {:.0}% · fallback {} · timeout {}s\n",
                s.strategy().as_str(),
                p.routing.soft_limit * 100.0,
                p.routing.hard_limit * 100.0,
                if p.routing.fallback { "on" } else { "off" },
                p.routing.timeout_seconds
            ));
            if !p.verify.is_empty() {
                let names: Vec<&str> = p.verify.keys().map(String::as_str).collect();
                o.push_str(&format!("      verify profiles: {}\n", names.join(", ")));
            }
            if let Some(path) = &s.local.path {
                o.push_str(&format!(
                    "  {} local setup from {}\n",
                    st.green("✓"),
                    path.display()
                ));
            }
            for (id, a) in &agents {
                let path = s.detection.clis.get(id).cloned().flatten();
                let mut tags = vec![match (a.installed, a.enabled) {
                    (false, _) => "not installed".to_string(),
                    (true, false) => "disabled".to_string(),
                    (true, true) => "enabled".to_string(),
                }];
                if let Some(p) = &a.plan {
                    tags.push(p.clone());
                }
                if a.premium {
                    tags.push(format!("premium, reserve {:.0}%", a.reserve * 100.0));
                }
                if let Some(m) = &a.model {
                    tags.push(format!("model {m}"));
                }
                if s.detection.usage_files.get(id) != Some(&true) && a.installed {
                    tags.push("no usage file".into());
                }
                if let Some(p) = path {
                    tags.push(p.display().to_string());
                }
                o.push_str(&format!("      {:<7} {}\n", id.as_str(), tags.join(" · ")));
            }
            let ram = s
                .detection
                .ram_mb
                .map(|mb| format!("{mb} MiB RAM"))
                .unwrap_or_else(|| "RAM unknown".into());
            let limits = s.limits();
            let gib = |bytes| bytes as f64 / (1u64 << 30) as f64;
            let mem = format!(
                "{:.2}G high / {:.2}G max per job, {:.2}G slice",
                gib(limits.memory_high),
                gib(limits.memory_max),
                gib(limits.slice_memory_max)
            );
            o.push_str(&format!("      machine: {ram} · {mem}\n"));
        }
        for w in &warnings {
            o.push_str(&format!("  {} {w}\n", st.yellow("⚠")));
        }
        o.push_str(&if errors.is_empty() {
            st.green("agent config ok")
        } else {
            st.red(&format!("{} error(s)", errors.len()))
        });
        o
    });

    if errors.is_empty() {
        Ok(())
    } else {
        Err(CliError::expected(format!(
            "agent config has {} error(s)",
            errors.len()
        )))
    }
}
