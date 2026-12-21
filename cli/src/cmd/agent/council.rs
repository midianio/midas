//! Read-only commands share admission, planning, execution and reporting. There is no
//! permission argument, forced routing, exhausted-agent recovery, or fallback here.

use super::{candidates, config_error, exclusions, interrupt_flag};
use crate::agent::classify::{classify, Classification};
use crate::agent::config::{Env, Settings};
use crate::agent::council::{Member, Report, Review, Workspace, MAX_MEMBERS};
use crate::agent::exec::{self, Attempt};
use crate::agent::route::{self, Request, Score};
use crate::agent::{quota, skills, AgentId, Permission, Strategy};
use crate::core::exit::{CliError, CliResult};
use crate::core::Ctx;
use clap::Args;
use std::collections::BTreeMap;
use std::io::Read;

#[derive(Args)]
pub struct CouncilArgs {
    /// Question for the panel. Can be omitted with --stdin or --skill.
    question: Option<String>,
    /// Append a diff, logs or other context from stdin.
    #[arg(long)]
    stdin: bool,
    /// Comma-separated perspectives (arch, security, ux, simplicity, testing, perf, product, docs or custom).
    #[arg(long, value_delimiter = ',', conflicts_with = "skill")]
    lenses: Vec<String>,
    /// Use code-review, architecture-audit, design-critique, research or a project skill.
    #[arg(long)]
    skill: Option<String>,
    /// Merge successful reports with an eligible agent (claude, codex or grok).
    #[arg(long, value_enum, conflicts_with = "no_synthesis")]
    synthesizer: Option<AgentId>,
    /// Return individual reports without a synthesis call.
    #[arg(long)]
    no_synthesis: bool,
    #[command(flatten)]
    common: Common,
}

#[derive(Args)]
pub struct ReviewArgs {
    /// Compare this ref's merge base with HEAD (default is the policy trunk).
    #[arg(long)]
    base: Option<String>,
    /// Specific concern for the reviewer.
    #[arg(long)]
    focus: Option<String>,
    #[command(flatten)]
    common: Common,
}

#[derive(Args, Default)]
struct Common {
    /// Override the configured ranking strategy.
    #[arg(long, value_enum)]
    strategy: Option<Strategy>,
    /// Omit these agents from all calls, including synthesis.
    #[arg(long, value_delimiter = ',', value_enum)]
    exclude: Vec<AgentId>,
    /// Exclude the calling agent (automatic for review).
    #[arg(long)]
    second_opinion: bool,
    /// Per-process timeout in seconds, including synthesis.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    timeout: Option<u64>,
    /// Allow a nested run within the recursion limit.
    #[arg(long)]
    allow_nested: bool,
    /// Show assignments and exact commands without launching agents or saving files.
    #[arg(long)]
    dry_run: bool,
}

struct Input {
    prompt: String,
    classification: Classification,
    lenses: Vec<String>,
    skill: Option<String>,
    review: Option<Review>,
    synthesize: bool,
    synthesizer: Option<AgentId>,
}

pub fn council(ctx: &Ctx, args: CouncilArgs) -> CliResult {
    run(ctx, args.common, |workspace, settings| {
        let mut prompt = args.question.unwrap_or_default();
        let mut context = String::new();
        if args.stdin {
            std::io::stdin().read_to_string(&mut context)?;
        }
        let (lenses, skill) = if let Some(name) = args.skill {
            let skill = skills::load(&workspace.root, &settings.shared, &name)
                .map_err(|e| CliError::usage(format!("{e:#}")))?;
            if skill.ignored_override {
                ctx.out.warn(format!(
                    "ignoring project override of {name} without trusted policy permission"
                ));
            }
            prompt = format!("{}\n\n{prompt}", skill.instructions);
            (skill.lenses, Some(skill.source))
        } else if args.lenses.is_empty() {
            (vec!["arch".into(), "security".into(), "ux".into()], None)
        } else {
            (args.lenses, None)
        };
        let classification = classify(&prompt, &context);
        if !context.trim().is_empty() {
            prompt.push_str("\n\n--- Supplied context ---\n");
            prompt.push_str(&context);
        }
        if prompt.trim().is_empty() {
            return Err(CliError::usage("supply a question, --stdin or --skill"));
        }
        Ok(Input {
            prompt,
            classification,
            lenses,
            skill,
            review: None,
            synthesize: !args.no_synthesis,
            synthesizer: args.synthesizer,
        })
    })
}

pub fn review(ctx: &Ctx, args: ReviewArgs) -> CliResult {
    run(ctx, args.common, |workspace, settings| {
        let base = args
            .base
            .as_ref()
            .or(settings.shared.base_ref.as_ref())
            .ok_or_else(|| {
                CliError::usage("no local policy trunk found for review, specify --base <ref>")
            })?;
        let (review, diff) = Review::diff(&workspace.root, base)
            .map_err(|e| CliError::expected(format!("{e:#}")))?;
        if review.dirty {
            ctx.out.warn(
                "dirty worktree: the reviewer can see local edits outside the committed diff",
            );
        }
        let focus = args.focus.unwrap_or_default();
        let prompt = format!("Independent code review of {base}...HEAD. Review only defects introduced in this diff. Check correctness, conventions, compatibility and missing tests. Cite changed files and lines. State explicitly if there are no findings.\n{focus}\n\n--- Diff ---\n{diff}");
        Ok(review_input(settings, review, prompt))
    })
}

fn run(
    ctx: &Ctx,
    args: Common,
    input: impl FnOnce(&Workspace, &Settings) -> Result<Input, CliError>,
) -> CliResult {
    let env = Env::from_process();
    exec::nested_guard(&env, args.allow_nested).map_err(CliError::expected)?;
    let workspace = super::execution_workspace(ctx)?;
    let settings = Settings::load(&workspace.root, &env).map_err(config_error)?;
    let input = input(&workspace, &settings)?;
    let mut report = plan(ctx, &args, &env, &workspace, &settings, &input, None)?;
    for warning in settings.warnings {
        ctx.out.warn(warning);
    }
    if !args.dry_run {
        let dir = report.artifact_dir.as_deref().unwrap();
        ctx.out
            .step(format!("Saving {} to {}", report.kind, dir.display()));
        let parent = dir.parent().unwrap().to_owned();
        let interrupted = interrupt_flag();
        report.execute(
            &workspace,
            &env,
            &input.prompt,
            interrupted.clone(),
            None,
            super::track_calls(&env, &workspace),
        )?;
        if let Err(e) = crate::agent::council::prune(&parent) {
            ctx.out.warn(format!("council retention: {e}"));
        }
        if interrupted.load(std::sync::atomic::Ordering::SeqCst) {
            ctx.out.data(&report, |_| human(&report));
            return Err(CliError::Interrupted);
        }
    }
    ctx.out.data(&report, |_| human(&report));
    if report.read_only_violation {
        Err(CliError::expected("the working tree changed during the run (by a member or anything else) or could not be verified"))
    } else if !report.ok {
        Err(CliError::expected(format!(
            "{} incomplete — see {}",
            report.kind,
            report.artifact_dir.as_deref().unwrap().display()
        )))
    } else {
        Ok(())
    }
}

fn plan(
    ctx: &Ctx,
    args: &Common,
    env: &Env,
    workspace: &Workspace,
    settings: &Settings,
    input: &Input,
    job_dir: Option<std::path::PathBuf>,
) -> Result<Report, CliError> {
    for lens in &input.lenses {
        if lens.trim().is_empty() || lens.chars().any(char::is_control) {
            return Err(CliError::usage(
                "each lens needs a nonempty single-line name",
            ));
        }
    }
    let review = input.review.is_some();
    let kind = if review { "review" } else { "council" };
    let routing = &settings.shared.config.routing;
    let now = quota::now_epoch();
    let strategy = args.strategy.unwrap_or_else(|| settings.strategy());
    let second = args.second_opinion || (review && exec::caller_agent(env).is_some());
    let request = Request {
        permission: Permission::ReadOnly,
        classification: input.classification.clone(),
        // Human decisions rate the writing job. They are not reviewer evaluations.
        outcomes: BTreeMap::new(),
        strategy,
        soft_limit: routing.soft_limit,
        hard_limit: routing.hard_limit,
        forced: None,
        model_override: None,
        excluded: exclusions(ctx, env, &args.exclude, second, None, args.allow_nested),
        now,
    };
    let agents = candidates(settings, now);
    let ranking = route::rank(&agents, &request);
    let excluded: BTreeMap<_, _> = ranking
        .iter()
        .filter(|s| !s.eligible)
        .map(|s| (s.agent, s.warnings.join(", ")))
        .collect();
    let eligible = ranking.iter().filter(|s| s.eligible).collect::<Vec<_>>();
    let Some(first) = eligible.first() else {
        let reasons = excluded
            .iter()
            .map(|(id, reason)| format!("{id}: {reason}"))
            .collect::<Vec<_>>();
        return Err(CliError::expected(format!(
            "no eligible read-only agents ({})",
            reasons.join(" · ")
        )));
    };
    let job_review = job_dir.is_some();
    let artifact_dir = if job_review {
        job_dir
    } else if args.dry_run {
        None
    } else {
        Some(
            workspace
                .artifact_dir(env, kind)
                .map_err(|e| CliError::usage(e.to_string()))?,
        )
    };
    let plan = |score: &Score, lenses, synthesis| {
        let attempt = Attempt {
            agent: score.agent,
            model: score.model.clone(),
            effort: settings.agent(score.agent).effort,
        };
        Member::plan(
            workspace,
            artifact_dir
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new("<dry-run>")),
            attempt,
            lenses,
            synthesis,
        )
    };
    let mut members = Vec::new();
    if review {
        // Jobs choose one affordable reviewer under the admission lock.
        // Direct review always uses the first eligible agent.
        let count = if job_review { eligible.len() } else { 1 };
        let lenses = input
            .lenses
            .iter()
            .map(|lens| lens.trim().to_owned())
            .collect::<Vec<_>>();
        for score in eligible.iter().take(count) {
            members.push(plan(score, lenses.clone(), false)?);
        }
    } else {
        let count = eligible.len().min(MAX_MEMBERS).min(input.lenses.len());
        let mut groups = vec![Vec::new(); count];
        for (i, lens) in input.lenses.iter().enumerate() {
            groups[i % count].push(lens.trim().to_owned());
        }
        // Prefer specialists for each focus, without spending two calls on the same provider.
        for lenses in groups {
            let mut focus = request.clone();
            focus.classification.focus(&lenses);
            let score = route::rank(&agents, &focus)
                .into_iter()
                .find(|s| s.eligible && !members.iter().any(|m| m.agent == s.agent))
                .ok_or_else(|| CliError::expected("no distinct agent for this lens"))?;
            members.push(plan(&score, lenses, false)?);
        }
    }
    let synthesis = if input.synthesize {
        let score = match input.synthesizer {
            Some(id) => eligible.iter().find(|s| s.agent == id).ok_or_else(|| {
                CliError::expected(format!("--synthesizer {id}: {}", excluded[&id]))
            })?,
            None => first,
        };
        Some(plan(score, vec![], true)?)
    } else {
        None
    };

    Ok(Report {
        kind,
        dry_run: args.dry_run,
        permission: Permission::ReadOnly,
        strategy,
        policy_source: settings.shared.source.clone(),
        skill: input.skill.clone(),
        review: input.review.clone(),
        cwd: workspace.root.clone(),
        artifact_dir,
        timeout_seconds: args.timeout.unwrap_or(routing.timeout_seconds),
        excluded,
        members,
        synthesis,
        read_only_violation: false,
        ok: true,
    })
}

fn human(report: &Report) -> String {
    let mut text = format!(
        "{} · read-only · {}s per call\n",
        report.kind, report.timeout_seconds
    );
    for (agent, reason) in &report.excluded {
        text.push_str(&format!("  excluded {agent}: {reason}\n"));
    }
    if let Some(skill) = &report.skill {
        text.push_str(&format!("  skill: {skill}\n"));
    }
    if let Some(review) = &report.review {
        text.push_str(&format!("  {}...HEAD ({})\n", review.base, review.head_sha));
    }
    for member in report.members.iter().chain(&report.synthesis) {
        let role = if member.lenses.is_empty() {
            "synthesis".into()
        } else {
            member.lenses.join(", ")
        };
        text.push_str(&format!(
            "\n{} · {role} · {}\n",
            member.agent, member.status
        ));
        if report.dry_run {
            text.push_str(&format!("  {:?}\n", member.command));
        } else if member.status == "ok" {
            text.push_str(member.output.trim_end());
            text.push('\n');
        } else if let Some(line) = member.stderr_tail.trim_end().lines().last() {
            text.push_str(&format!("  {line}\n"));
        }
    }
    if !report.dry_run {
        text.push_str(&format!(
            "\nSaved to {}",
            report.artifact_dir.as_deref().unwrap().display()
        ));
    }
    text.trim_end().into()
}

fn review_input(settings: &Settings, review: Review, prompt: String) -> Input {
    let mut lenses = settings.shared.config.review.lenses.clone();
    if lenses.is_empty() {
        lenses.push("arch".into());
    }
    Input {
        prompt,
        classification: classify("code review", ""),
        lenses,
        skill: None,
        review: Some(review),
        synthesize: false,
        synthesizer: None,
    }
}

/// A job has an uncommitted snapshot. Reuse the independent review planner,
/// permissions and execution with that exact patch and a job-owned artifact path.
pub(in crate::cmd) struct JobReview<'a> {
    pub workspace: &'a Workspace,
    pub dir: &'a std::path::Path,
    pub base: &'a str,
    pub contributors: &'a [AgentId],
    pub brief: String,
    pub answer: &'a str,
    pub patch: &'a [u8],
}

pub(in crate::cmd) fn plan_job_review(
    ctx: &Ctx,
    settings: &Settings,
    env: &Env,
    job: JobReview<'_>,
) -> anyhow::Result<(Report, String)> {
    let diff = String::from_utf8_lossy(job.patch);
    let prompt = format!("Independent code review of this job result against its brief. Check correctness, conventions, scope, tests and compatibility. Cite defects with evidence. End with the exact line MIDAS_REVIEW: PASS only if no blocking issues remain, otherwise MIDAS_REVIEW: FAIL.\n--- Brief ---\n{}\n--- Result ---\n{}\n--- Diff ---\n{diff}",
        job.brief,job.answer);
    let review = Review {
        base: job.base.to_owned(),
        base_sha: job.base.to_owned(),
        head_sha: job.base.to_owned(),
        dirty: !diff.is_empty(),
    };
    let input = review_input(settings, review, prompt);
    let args = Common {
        exclude: job.contributors.to_vec(),
        ..Default::default()
    };
    let report = plan(
        ctx,
        &args,
        env,
        job.workspace,
        settings,
        &input,
        Some(job.dir.join("review")),
    )?;
    Ok((report, input.prompt))
}
