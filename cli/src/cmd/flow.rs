//! `midas flow` — the release/branch lifecycle: start · open · isolate · rebase · ship · tag · end ·
//! status · clean. Active state is derived from the current git branch (the paired pscale branch is
//! `pscale_branch_from_git`), so there is no state file to keep in sync.
//!
//! The daily loop is `start → ship → end`: `start` cuts the branch, `ship` is the opinionated "send
//! it" (rebase on trunk, push, open-or-update the PR in one shot), and `end` cleans up. `rebase` is
//! the lower-level rebase-only catch-up for mid-work; `ship` already does it as its first step.
//! `isolate` attaches a seeded paired pscale branch mid-work when you opted out at start.
//! `clean` is the janitor: it prunes local feature branches whose PR merged, plus their paired
//! pscale branches.
//!
//! `start --worktree` cuts the branch into its own git worktree instead of switching this checkout,
//! and registers it as a parallel `midas dev` instance (`flow::instance`). `open <branch>` does the
//! same for a branch that already exists, locally or on origin. `instances` lists them, `env pull`
//! fills a checkout's env from Vercel Development, and `end <name>` removes one.

use crate::core::exit::{CliError, CliResult};
use crate::core::{prompt_line, Ctx};
use crate::flow::config::{
    pscale_branch_from_git, slugify, valid_branch_type, validate_slug, BRANCH_TYPES,
};
use crate::flow::docs::{date_only_conflict, is_canon_ref_path, ResolvedDocDate};
use crate::flow::instance::{self, Instance, Repo};
use crate::flow::pr::{
    classify_overlap, intended_base, retarget_decision, should_warn_overlap, Overlap,
    RetargetDecision,
};
use crate::flow::{env, gh, git, pscale, release, FlowConfig};
use crate::manifest::Manifest;
use clap::Subcommand;
use serde_json::json;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum FlowCmd {
    /// Create a feature branch off the trunk (schema isolation is opt-in).
    Start {
        /// Branch type: feat | fix | chore | docs | spike
        branch_type: Option<String>,
        /// Short slug for the branch name
        slug: Option<String>,
        /// Force a seeded paired pscale branch
        #[arg(long)]
        with_data: bool,
        /// Force git-only (no paired pscale branch)
        #[arg(long)]
        no_data: bool,
        /// Create the branch in a new git worktree (a parallel `midas dev` instance) instead of
        /// switching this checkout. Default path: `../<project>-<slug>`.
        #[arg(long)]
        worktree: bool,
        /// Where to put the worktree (with --worktree).
        #[arg(long, requires = "worktree")]
        path: Option<PathBuf>,
    },
    /// Open an existing branch (local, or only on origin) in a new git worktree instance.
    Open {
        /// Branch to open, e.g. `feat/maps` or `origin/feat/maps`
        branch: String,
        /// Instance name, which becomes the host (default: the branch's last path segment).
        #[arg(long)]
        name: Option<String>,
        /// Where to put the worktree. Default path: `../<project>-<name>`.
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Attach a seeded paired pscale branch to the current git branch (mid-work schema escape hatch).
    Isolate,
    /// Rebase the current branch on origin/<trunk> and push (mid-work catch-up).
    #[command(alias = "sync")]
    Rebase {
        /// Auto-resolve `last_reviewed`-only conflicts in canon refs by keeping the trunk document.
        /// Opt-in until real-repo evidence shows no false resolutions.
        #[arg(long)]
        resolve_doc_dates: bool,
    },
    /// Send it: rebase on trunk, push, then open or update the PR (the daily "I'm ready" button).
    #[command(visible_alias = "pr")]
    Ship {
        #[arg(long, short = 'd')]
        draft: bool,
        /// PR title (defaults to the last commit subject)
        #[arg(long)]
        title: Option<String>,
        /// PR body markdown (defaults to the what/why/test-plan template)
        #[arg(long)]
        body: Option<String>,
        /// Enable auto-merge (squash) on the PR — it merges itself once checks pass.
        #[arg(long)]
        auto_merge: bool,
        /// Explicit PR base. Must be the trunk or a `[flow].promotion_bases` entry.
        #[arg(long)]
        base: Option<String>,
        /// Target the first `[flow].promotion_bases` entry instead of trunk (explicit promotion).
        #[arg(long)]
        promote: bool,
        /// Auto-resolve `last_reviewed`-only conflicts while rebasing (same as `flow rebase`).
        #[arg(long)]
        resolve_doc_dates: bool,
    },
    /// Cut an annotated release tag from the trunk.
    Tag {
        /// Version, e.g. v0.4.0
        version: Option<String>,
        /// Tag message (defaults to "release <version>")
        #[arg(long)]
        message: Option<String>,
    },
    /// Switch back to the trunk, or — in a worktree instance, or given its name — remove that
    /// worktree (the git branch is kept). Optionally delete the paired pscale branch.
    End {
        /// Worktree instance to remove (default: the one you are in, if any).
        name: Option<String>,
        /// Also delete the paired pscale branch (destructive — its data is gone).
        #[arg(long, alias = "force")]
        delete_data: bool,
    },
    /// List this repo's dev instances: the main checkout plus each worktree, with ports and URL.
    #[command(visible_alias = "ls")]
    Instances,
    /// Local env files.
    Env {
        #[command(subcommand)]
        cmd: EnvCmd,
    },
    /// Print the active branch / paired pscale-branch state (--json for scripting).
    Status,
    /// Prune local feature branches whose PR merged, plus their paired pscale branches.
    Clean {
        /// Report what would be deleted without deleting anything.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum EnvCmd {
    /// Pull the Vercel Development env into `[flow] env_file` (default `.env.local`) for this
    /// checkout. Development only; links a worktree to the main checkout's Vercel project.
    Pull,
}

const PR_TEMPLATE: &str = "## What\n- %s\n\n## Why\n-\n\n## Test plan\n- [ ] ran locally\n- [ ] tested on mobile viewport (if UI)\n- [ ] type-check + lint pass\n";

pub fn run(ctx: &Ctx, manifest: &Manifest, cmd: FlowCmd) -> CliResult {
    let cfg = FlowConfig::from_manifest(manifest);
    match cmd {
        FlowCmd::Start {
            branch_type,
            slug,
            with_data,
            no_data,
            worktree,
            path,
        } => start(
            ctx,
            &cfg,
            StartOpts {
                branch_type,
                slug,
                with_data,
                no_data,
                worktree,
                path,
            },
        ),
        FlowCmd::Open { branch, name, path } => open(ctx, &cfg, &branch, name, path),
        FlowCmd::Isolate => isolate(ctx, &cfg),
        FlowCmd::Rebase { resolve_doc_dates } => rebase(ctx, &cfg, resolve_doc_dates),
        FlowCmd::Ship {
            draft,
            title,
            body,
            auto_merge,
            base,
            promote,
            resolve_doc_dates,
        } => ship(
            ctx,
            &cfg,
            ShipOpts {
                draft,
                title,
                body,
                auto_merge,
                base,
                promote,
                resolve_doc_dates,
            },
        ),
        FlowCmd::Tag { version, message } => tag(ctx, &cfg, version, message),
        FlowCmd::End { name, delete_data } => end(ctx, &cfg, name, delete_data),
        FlowCmd::Instances => instances(ctx, &cfg, manifest),
        FlowCmd::Env { cmd: EnvCmd::Pull } => env_pull(ctx, &cfg),
        FlowCmd::Status => status(ctx, &cfg),
        FlowCmd::Clean { dry_run } => clean(ctx, &cfg, dry_run),
    }
}

/// Resolve whether this start should create a seeded paired pscale branch.
/// Flags win; otherwise interactive prompt (default no); `-y` / no-TTY without a flag → no.
fn resolve_data_isolation(ctx: &Ctx, with_data: bool, no_data: bool) -> Result<bool, CliError> {
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    match crate::flow::config::isolation_decision(with_data, no_data, ctx.global.yes, interactive)?
    {
        Some(v) => Ok(v),
        None => ctx.confirm("Schema changes on this branch?", false),
    }
}

struct StartOpts {
    branch_type: Option<String>,
    slug: Option<String>,
    with_data: bool,
    no_data: bool,
    worktree: bool,
    path: Option<PathBuf>,
}

fn start(ctx: &Ctx, cfg: &FlowConfig, opts: StartOpts) -> CliResult {
    let StartOpts {
        branch_type,
        slug,
        with_data,
        no_data,
        worktree,
        path,
    } = opts;
    git::ensure_repo()?;
    // A new worktree leaves this checkout untouched, so its state doesn't matter.
    if !worktree && !git::is_clean()? {
        return Err(CliError::expected(
            "worktree is dirty — commit or stash before starting a new branch",
        ));
    }

    let isolated = resolve_data_isolation(ctx, with_data, no_data)?;
    if isolated {
        pscale::ensure_auth()?;
    }

    // Resolve branch type.
    let branch_type = match branch_type {
        Some(t) => t,
        None => prompt_line(
            &ctx.out,
            &ctx.global,
            &format!("Branch type [{}]", BRANCH_TYPES.join("/")),
            None,
        )?,
    };
    if !valid_branch_type(&branch_type) {
        return Err(CliError::usage(format!(
            "invalid branch type {branch_type:?} (must be one of: {})",
            BRANCH_TYPES.join(", ")
        )));
    }

    // Resolve slug.
    let raw_slug = match slug {
        Some(s) => s,
        None => prompt_line(&ctx.out, &ctx.global, "Branch slug", None)?,
    };
    let slug = slugify(&raw_slug);
    validate_slug(&slug).map_err(CliError::tool)?;

    let git_branch = format!("{branch_type}/{slug}");
    if git::branch_exists(&git_branch) {
        return Err(CliError::expected(format!(
            "branch {git_branch:?} already exists locally"
        )));
    }

    let pscale_branch = if isolated {
        pscale_branch_from_git(&git_branch)
    } else {
        cfg.parent.clone()
    };

    // Resolve the worktree before touching pscale, so a bad name or path costs nothing.
    let target = if worktree {
        Some(plan_worktree(&slug, path)?)
    } else {
        None
    };

    ctx.out.banner(format!("Starting {git_branch}"));

    if isolated {
        ensure_seeded_branch(ctx, cfg, &pscale_branch, false)?;
    } else {
        ctx.out.info(format!(
            "git-only flow — local tunnel will hit shared `{}` branch",
            cfg.parent
        ));
        ctx.out
            .hint("pass --with-data (or answer yes to schema changes) for a seeded paired branch");
        ctx.out
            .hint("mid-work: `midas flow isolate` attaches one later");
    }

    // Branches come off the trunk; `parent` names the pscale branch, which can differ.
    ctx.out.step(format!("git fetch origin {}", cfg.trunk));
    git::fetch_branch(&cfg.trunk)?;
    let base = format!("origin/{}", cfg.trunk);

    if let Some((repo, path)) = target {
        return start_worktree(
            ctx,
            cfg,
            &repo,
            &path,
            &slug,
            &git_branch,
            &base,
            &pscale_branch,
            isolated,
        );
    }

    ctx.out.step(format!("git checkout -b {git_branch} {base}"));
    git::checkout_new_from(&git_branch, &base)?;

    env::write_api_env_local(cfg)?;

    ctx.out.success(format!("on branch {git_branch}"));
    ctx.out.info("start tunnel + dev: midas dev");

    ctx.out.data(
        &json!({ "gitBranch": &git_branch, "pscaleBranch": &pscale_branch, "dataIsolated": isolated }),
        |_| git_branch.clone(),
    );
    Ok(())
}

/// Where `start --worktree` / `open` will put the new checkout, refusing a taken name or an existing path.
fn plan_worktree(slug: &str, path: Option<PathBuf>) -> Result<(Repo, PathBuf), CliError> {
    let cwd = std::env::current_dir().map_err(CliError::tool)?;
    let repo = Repo::at(&cwd).map_err(CliError::tool)?;
    let mut reg = repo.load().map_err(CliError::tool)?;
    if !reg.prune_missing().is_empty() {
        repo.save(&reg).map_err(CliError::tool)?;
    }
    if reg.find(slug).is_some() {
        return Err(CliError::expected(format!(
            "an instance named {slug:?} already exists — `midas flow instances` lists them"
        )));
    }
    let path = match path {
        Some(p) if p.is_absolute() => p,
        Some(p) => cwd.join(p),
        None => repo
            .main_worktree
            .parent()
            .unwrap_or(&repo.main_worktree)
            .join(format!("{}-{slug}", repo.project())),
    };
    if path.exists() {
        return Err(CliError::expected(format!(
            "{} already exists — pass --path to put the worktree elsewhere",
            path.display()
        )));
    }
    Ok((repo, path))
}

/// `flow open`: check an existing branch out into its own worktree instance. A branch that exists
/// only on origin gets a local tracking branch. Never creates a pscale branch; a paired one that
/// already exists is what `midas dev` tunnels to there.
fn open(
    ctx: &Ctx,
    cfg: &FlowConfig,
    branch: &str,
    name: Option<String>,
    path: Option<PathBuf>,
) -> CliResult {
    git::ensure_repo()?;
    let branch = branch.strip_prefix("origin/").unwrap_or(branch);
    let name = match name {
        Some(n) => slugify(&n).replace('_', "-"),
        None => instance::default_name("", Path::new(branch), branch),
    };
    validate_slug(&name).map_err(CliError::tool)?;

    let (repo, path) = plan_worktree(&name, path)?;
    if let Some(at) = git::worktree_of_branch(&repo.main_worktree, branch) {
        let hint = if !at.exists() {
            "that directory is gone, so run `git worktree prune` first"
        } else if instance::canon(&at) == repo.main_worktree {
            "it is the main checkout"
        } else {
            "`midas flow instances` lists them"
        };
        return Err(CliError::expected(format!(
            "branch {branch:?} is already checked out at {} — {hint}",
            at.display()
        )));
    }

    let local = git::branch_exists(branch);
    if !local && !git::remote_branch_exists(branch) {
        return Err(CliError::expected(format!(
            "no branch {branch:?} locally or on origin — `midas flow start --worktree` cuts a new one"
        )));
    }

    ctx.out.banner(format!("Opening {branch}"));
    if local {
        ctx.out
            .step(format!("git worktree add {} {branch}", path.display()));
        git::worktree_add_existing(&repo.main_worktree, &path, branch, None)?;
    } else {
        ctx.out.step(format!("git fetch origin {branch}"));
        git::fetch_remote_branch(branch)?;
        let upstream = format!("origin/{branch}");
        ctx.out.step(format!(
            "git worktree add --track -b {branch} {} {upstream}",
            path.display()
        ));
        git::worktree_add_existing(&repo.main_worktree, &path, branch, Some(&upstream))?;
    }

    let isolated = pscale::ensure_auth().is_ok() && pscale::is_data_isolated(cfg, branch);
    let pscale_branch = if isolated {
        pscale_branch_from_git(branch)
    } else {
        cfg.parent.clone()
    };
    if isolated {
        ctx.out
            .info(format!("paired pscale branch {pscale_branch} found"));
    } else {
        ctx.out.info(format!(
            "no paired pscale branch — local tunnel will hit shared `{}` branch",
            cfg.parent
        ));
        ctx.out
            .hint("`midas flow isolate` in the worktree attaches a seeded one");
    }

    register_worktree(
        ctx,
        cfg,
        &repo,
        &path,
        &name,
        branch,
        &pscale_branch,
        isolated,
    )
}

#[allow(clippy::too_many_arguments)]
fn start_worktree(
    ctx: &Ctx,
    cfg: &FlowConfig,
    repo: &Repo,
    path: &Path,
    slug: &str,
    git_branch: &str,
    base: &str,
    pscale_branch: &str,
    isolated: bool,
) -> CliResult {
    ctx.out.step(format!(
        "git worktree add -b {git_branch} {} {base}",
        path.display()
    ));
    git::worktree_add(&repo.main_worktree, path, git_branch, base)?;
    register_worktree(
        ctx,
        cfg,
        repo,
        path,
        slug,
        git_branch,
        pscale_branch,
        isolated,
    )
}

/// Give a freshly added worktree its slot, DB env block and Vercel env, then report it.
#[allow(clippy::too_many_arguments)]
fn register_worktree(
    ctx: &Ctx,
    cfg: &FlowConfig,
    repo: &Repo,
    path: &Path,
    slug: &str,
    git_branch: &str,
    pscale_branch: &str,
    isolated: bool,
) -> CliResult {
    let mut reg = repo.load().map_err(CliError::tool)?;
    let inst = reg
        .add(slug, path, git_branch)
        .map_err(|e| CliError::expected(e.to_string()))?;
    repo.save(&reg).map_err(CliError::tool)?;

    drop(reg);
    let mut wcfg = cfg.clone();
    wcfg.port = inst.port(cfg.port);
    env::write_api_env_in(&wcfg, &inst.path)?;

    // Best effort: a missing CLI or login shouldn't strand a worktree that already exists.
    let env_pulled = match env::vercel_pull(&wcfg, &inst.path, &repo.main_worktree) {
        Ok(file) => {
            ctx.out.step(format!(
                "pulled Vercel Development env → {}",
                file.display()
            ));
            true
        }
        Err(e) => {
            ctx.out.warn(format!("env not pulled: {e}"));
            ctx.out.hint(format!(
                "then run `midas flow env pull` in {}",
                inst.path.display()
            ));
            false
        }
    };

    let host = inst.host(&repo.project());
    ctx.out.success(format!(
        "worktree {} ready — instance {:?}, slot {}",
        inst.path.display(),
        inst.name,
        inst.slot
    ));
    ctx.out.info(format!(
        "cd {} && midas dev   # serves http://{host}",
        inst.path.display()
    ));
    ctx.out.data(
        &json!({
            "gitBranch": git_branch,
            "pscaleBranch": pscale_branch,
            "dataIsolated": isolated,
            "worktree": {
                "name": inst.name,
                "slot": inst.slot,
                "path": inst.path,
                "host": host,
                "envPulled": env_pulled,
            },
        }),
        |_| inst.path.display().to_string(),
    );
    Ok(())
}

/// Create or reuse a seeded paired pscale branch for `name`.
/// When `confirm_create` is true (e.g. `flow isolate`), prompt before paying for Data Branching.
fn ensure_seeded_branch(
    ctx: &Ctx,
    cfg: &FlowConfig,
    name: &str,
    confirm_create: bool,
) -> CliResult {
    ctx.out.step(format!(
        "pscale branch create {} {} --from {} --seed-data",
        cfg.db, name, cfg.parent
    ));
    if pscale::branch_exists(cfg, name) {
        ctx.out
            .info(format!("pscale branch {name} already exists — reusing"));
        return Ok(());
    }
    if confirm_create
        && !ctx.confirm(
            &format!(
                "Create seeded PlanetScale branch {name:?} from {}? (costs money; can take a few minutes)",
                cfg.parent
            ),
            true,
        )?
    {
        return Err(CliError::expected("aborted — no pscale branch created"));
    }
    ctx.out.info(format!(
        "seeding from {} — this can take a few minutes",
        cfg.parent
    ));
    pscale::create_branch(cfg, name, true)?;
    Ok(())
}

fn isolate(ctx: &Ctx, cfg: &FlowConfig) -> CliResult {
    git::ensure_repo()?;
    pscale::ensure_auth()?;
    let git_branch = git::current_branch()?;
    if git_branch == cfg.trunk || git_branch == "main" {
        return Err(CliError::usage(format!(
            "refusing to isolate {git_branch:?} — switch to a feature branch first"
        )));
    }
    let paired = pscale_branch_from_git(&git_branch);
    ctx.out.banner(format!("Isolating {git_branch}"));
    ensure_seeded_branch(ctx, cfg, &paired, true)?;
    env::write_api_env_local(cfg)?;
    ctx.out
        .success(format!("paired pscale branch {paired} ready"));
    ctx.out.hint(
        "restart `midas dev` so the tunnel picks up the branch, then migrations will auto-apply",
    );
    ctx.out.data(
        &json!({ "gitBranch": git_branch, "pscaleBranch": paired, "dataIsolated": true }),
        |_| paired.clone(),
    );
    Ok(())
}

fn rebase(ctx: &Ctx, cfg: &FlowConfig, resolve_doc_dates: bool) -> CliResult {
    git::ensure_repo()?;
    if !git::is_clean()? {
        return Err(CliError::expected(
            "worktree is dirty — commit or stash before rebasing",
        ));
    }
    let branch = git::current_branch()?;
    if branch == cfg.trunk {
        return Err(CliError::usage(format!(
            "on {} — rebase is for feature branches; run `git pull` instead",
            cfg.trunk
        )));
    }

    ctx.out
        .banner(format!("Rebasing {branch} on origin/{}", cfg.trunk));
    ctx.out.step("git fetch origin --prune");
    git::fetch()?;

    let (ahead, behind) = git::ahead_behind(&cfg.trunk)?;
    if behind == 0 {
        let superseded = is_superseded(&cfg.trunk, ahead);
        report_superseded(ctx, &cfg.trunk, superseded);
        ctx.out
            .success(format!("already up to date (ahead {ahead}, behind 0)"));
        ctx.out.data(
            &json!({
                "rebased": false,
                "ahead": ahead,
                "behind": 0,
                "superseded": superseded,
                "noUniqueDiff": superseded,
                "resolvedDocDates": [],
            }),
            |_| "up to date".into(),
        );
        return Ok(());
    }

    ctx.out
        .info(format!("ahead {ahead}, behind {behind} — rebasing"));
    ctx.out.step(format!("git rebase origin/{}", cfg.trunk));
    let resolved = rebase_onto_trunk(ctx, cfg, resolve_doc_dates)?;
    explain_resolved_dates(ctx, &resolved);

    let (ahead, _) = git::ahead_behind(&cfg.trunk).unwrap_or((ahead, 0));
    let superseded = is_superseded(&cfg.trunk, ahead);
    report_superseded(ctx, &cfg.trunk, superseded);

    if !git::has_upstream() {
        ctx.out.info("branch has no upstream yet — pushing");
        git::push()?;
        ctx.out.success(format!("pushed {branch}"));
        ctx.out.data(
            &json!({
                "rebased": true,
                "pushed": true,
                "superseded": superseded,
                "noUniqueDiff": superseded,
                "resolvedDocDates": resolved,
            }),
            |_| "rebased and pushed".into(),
        );
        return Ok(());
    }

    if cfg.is_protected(&branch) {
        return Err(CliError::expected(format!(
            "refusing to force-push protected branch {branch:?}"
        )));
    }
    if ctx.confirm("Rebase clean. Push --force-with-lease?", true)? {
        ctx.out.step("git push --force-with-lease");
        git::push_force_with_lease()?;
        ctx.out.success(format!("rebased and pushed {branch}"));
        ctx.out.data(
            &json!({
                "rebased": true,
                "pushed": true,
                "superseded": superseded,
                "noUniqueDiff": superseded,
                "resolvedDocDates": resolved,
            }),
            |_| "rebased and pushed".into(),
        );
    } else {
        ctx.out
            .info("skipped push — local and origin will diverge until you push");
        ctx.out.data(
            &json!({
                "rebased": true,
                "pushed": false,
                "superseded": superseded,
                "noUniqueDiff": superseded,
                "resolvedDocDates": resolved,
            }),
            |_| "rebased".into(),
        );
    }
    Ok(())
}

/// Run `git rebase origin/<trunk>` and turn a conflict into a friendly, recoverable error listing
/// the conflicted files. With `--resolve-doc-dates`, a `last_reviewed`-only conflict on a canon
/// ref keeps the trunk document. Shared by `rebase` and `ship`.
fn rebase_onto_trunk(
    ctx: &Ctx,
    cfg: &FlowConfig,
    resolve_doc_dates: bool,
) -> Result<Vec<ResolvedDocDate>, CliError> {
    let mut resolved = Vec::new();
    if git::rebase_onto(&cfg.trunk).is_ok() {
        return Ok(resolved);
    }
    finish_rebase_conflicts(ctx, resolve_doc_dates, &mut resolved)?;
    Ok(resolved)
}

fn finish_rebase_conflicts(
    ctx: &Ctx,
    resolve_doc_dates: bool,
    resolved: &mut Vec<ResolvedDocDate>,
) -> CliResult {
    let mut continue_attempts = 0u8;
    loop {
        let conflicts = git::conflicted_files();
        if conflicts.is_empty() {
            if git::rebase_in_progress() {
                continue_attempts = continue_attempts.saturating_add(1);
                if continue_attempts > 8 {
                    return Err(CliError::expected(
                        "rebase still in progress after resolving conflicts — `git rebase --continue` or `--abort`",
                    ));
                }
                if git::rebase_continue().is_err() {
                    continue;
                }
            }
            return Ok(());
        }
        continue_attempts = 0;
        if resolve_doc_dates {
            let newly = resolve_doc_date_conflicts(&conflicts)?;
            if !newly.is_empty() {
                for r in &newly {
                    ctx.out.info(format!(
                        "resolved last_reviewed-only conflict in {} (kept trunk)",
                        r.path
                    ));
                }
                resolved.extend(newly);
                let left = git::conflicted_files();
                if left.is_empty() {
                    match git::rebase_continue() {
                        Ok(()) => return Ok(()),
                        Err(_) => continue,
                    }
                }
                return rebase_conflict_err(&left);
            }
        }
        return rebase_conflict_err(&conflicts);
    }
}

fn resolve_doc_date_conflicts(conflicts: &[String]) -> Result<Vec<ResolvedDocDate>, CliError> {
    let mut out = Vec::new();
    for path in conflicts {
        if !is_canon_ref_path(path) {
            continue;
        }
        let ours = match git::show_stage(2, path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let theirs = match git::show_stage(3, path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if !date_only_conflict(&ours, &theirs) {
            continue;
        }
        git::checkout_ours(path).map_err(CliError::tool)?;
        git::add(path).map_err(CliError::tool)?;
        out.push(ResolvedDocDate {
            path: path.clone(),
            kept: "trunk",
        });
    }
    Ok(out)
}

fn rebase_conflict_err(conflicts: &[String]) -> CliResult {
    let mut msg = String::from("rebase produced conflicts");
    if !conflicts.is_empty() {
        msg.push_str(":\n");
        for c in conflicts {
            msg.push_str(&format!("    - {c}\n"));
        }
    }
    msg.push_str(
        "\nresolve them, then `git add` + `git rebase --continue`, or `git rebase --abort`.",
    );
    Err(CliError::expected(msg))
}

fn is_superseded(trunk: &str, ahead: u32) -> bool {
    if ahead == 0 {
        return true;
    }
    git::diff_names_vs(trunk)
        .map(|paths| paths.is_empty())
        .unwrap_or(false)
}

fn report_superseded(ctx: &Ctx, trunk: &str, superseded: bool) {
    if superseded {
        ctx.out.warn(format!(
            "Branch has no unique changes after rebasing on `{trunk}`; consider closing the existing PR as superseded."
        ));
    }
}

fn explain_resolved_dates(ctx: &Ctx, resolved: &[ResolvedDocDate]) {
    if resolved.is_empty() {
        return;
    }
    ctx.out.info(format!(
        "auto-resolved {} last_reviewed-only conflict(s) (kept trunk)",
        resolved.len()
    ));
}

/// The opinionated daily "send it" button: rebase the feature branch on trunk, push it, then open a
/// PR (or no-op if one is already open — the push has already updated it). Folds what used to be a
/// separate `rebase` + `pr` into one step; `rebase` remains for a rebase-only catch-up. With
/// `--auto-merge` the PR is armed to squash-merge itself once its checks pass.
struct ShipOpts {
    draft: bool,
    title: Option<String>,
    body: Option<String>,
    auto_merge: bool,
    base: Option<String>,
    promote: bool,
    resolve_doc_dates: bool,
}

fn ship(ctx: &Ctx, cfg: &FlowConfig, opts: ShipOpts) -> CliResult {
    let ShipOpts {
        draft,
        title,
        body,
        auto_merge,
        base,
        promote,
        resolve_doc_dates,
    } = opts;
    git::ensure_repo()?;
    gh::ensure_installed()?;
    gh::ensure_authed()?;

    let intended = intended_base(&cfg.trunk, &cfg.promotion_bases, base.as_deref(), promote)
        .map_err(CliError::usage)?;

    let branch = git::current_branch()?;
    if branch == cfg.trunk || cfg.is_protected(&branch) {
        return Err(CliError::usage(format!(
            "on {branch} — switch to a feature branch first (try `midas flow start`)"
        )));
    }
    if !git::is_clean()? {
        return Err(CliError::expected(
            "worktree is dirty — commit before shipping",
        ));
    }

    ctx.out.banner(format!("Shipping {branch}"));

    // 1. Rebase on trunk (skip when already up to date).
    ctx.out.step("git fetch origin --prune");
    git::fetch()?;
    let (ahead, behind) = git::ahead_behind(&cfg.trunk)?;
    let mut resolved = Vec::new();
    if behind > 0 {
        ctx.out.info(format!(
            "behind {behind} — rebasing on origin/{}",
            cfg.trunk
        ));
        ctx.out.step(format!("git rebase origin/{}", cfg.trunk));
        resolved = rebase_onto_trunk(ctx, cfg, resolve_doc_dates)?;
        explain_resolved_dates(ctx, &resolved);
    } else {
        ctx.out.info(format!(
            "up to date with origin/{} (ahead {ahead})",
            cfg.trunk
        ));
    }

    let (ahead, _) = git::ahead_behind(&cfg.trunk).unwrap_or((ahead, 0));
    let superseded = is_superseded(&cfg.trunk, ahead);
    report_superseded(ctx, &cfg.trunk, superseded);

    let our_files = git::diff_names_vs(&cfg.trunk).unwrap_or_default();
    let overlap = warn_open_pr_overlap(ctx, cfg, &branch, &our_files);

    // 2. Push (force-with-lease after a possible rebase; plain push to set upstream the first time).
    if git::has_upstream() {
        ctx.out.step("git push --force-with-lease");
        git::push_force_with_lease()?;
    } else {
        ctx.out.info("branch has no upstream yet — pushing");
        git::push()?;
    }

    // 3. Open the PR, or update / retarget an existing one.
    match gh::existing_pr_info(&branch) {
        Ok(Some(pr)) => {
            let (retargeted, final_base) =
                apply_retarget(ctx, &pr, &intended, &cfg.promotion_bases)?;
            if auto_merge {
                arm_auto_merge(ctx, &branch)?;
            }
            ctx.out.success(format!("PR updated: {}", pr.url));
            ctx.out.data(
                &json!({
                    "url": pr.url,
                    "created": false,
                    "autoMerge": auto_merge,
                    "discoveredBase": pr.base,
                    "intendedBase": intended,
                    "finalBase": final_base,
                    "retargeted": retargeted,
                    "superseded": superseded,
                    "noUniqueDiff": superseded,
                    "resolvedDocDates": resolved,
                    "overlap": overlap,
                }),
                |_| pr.url.clone(),
            );
            return Ok(());
        }
        Ok(None) => {}
        Err(e) => {
            return Err(CliError::expected(format!(
                "could not inspect the existing PR: {e}"
            )));
        }
    }

    let default_title = git::last_commit_subject().unwrap_or_default();
    let slug = branch.split_once('/').map(|(_, s)| s).unwrap_or(&branch);
    let default_body = PR_TEMPLATE.replacen("%s", slug, 1);

    let title = match title {
        Some(t) => t,
        None => prompt_line(&ctx.out, &ctx.global, "PR title", Some(&default_title))?,
    };
    let body = body.unwrap_or(default_body);

    ctx.out.step(format!(
        "gh pr create --base {intended}{}",
        if draft { " --draft" } else { "" }
    ));
    let url = gh::create_pr(&title, &body, &intended, draft)
        .map_err(|e| CliError::expected(format!("gh pr create failed: {e}")))?;
    ctx.out.success(format!("PR opened: {url}"));
    if auto_merge {
        arm_auto_merge(ctx, &branch)?;
    }
    ctx.out.data(
        &json!({
            "url": url,
            "created": true,
            "draft": draft,
            "autoMerge": auto_merge,
            "discoveredBase": serde_json::Value::Null,
            "intendedBase": intended,
            "finalBase": intended,
            "retargeted": false,
            "superseded": superseded,
            "noUniqueDiff": superseded,
            "resolvedDocDates": resolved,
            "overlap": overlap,
        }),
        |_| url.clone(),
    );
    Ok(())
}

fn apply_retarget(
    ctx: &Ctx,
    pr: &crate::flow::pr::PrInfo,
    intended: &str,
    promotion_bases: &[String],
) -> Result<(bool, String), CliError> {
    match retarget_decision(&pr.base, intended, promotion_bases) {
        RetargetDecision::Same => Ok((false, pr.base.clone())),
        RetargetDecision::Promotion { current } => {
            ctx.out.info(format!(
                "PR #{} targets {current} (promotion) — leaving the base alone",
                pr.number
            ));
            Ok((false, current))
        }
        RetargetDecision::Retarget { from, to } => {
            ctx.out.info(format!(
                "PR #{} is based on {from}; configured trunk/base is {to}",
                pr.number
            ));
            if !ctx.confirm(
                &format!("Retarget PR #{} from {from} to {to}?", pr.number),
                true,
            )? {
                return Ok((false, from));
            }
            ctx.out
                .step(format!("gh pr edit {} --base {to}", pr.number));
            gh::set_pr_base(pr.number, &to).map_err(|e| {
                CliError::expected(format!("could not retarget PR #{} to {to}: {e}", pr.number))
            })?;
            ctx.out
                .success(format!("retargeted PR #{} to {to}", pr.number));
            Ok((true, to))
        }
    }
}

/// Advisory overlap with other open PRs targeting the same trunk. Network failure is a
/// warning, never a failed local rebase/ship.
fn warn_open_pr_overlap(
    ctx: &Ctx,
    cfg: &FlowConfig,
    branch: &str,
    ours: &[String],
) -> Vec<Overlap> {
    if ours.is_empty() {
        return Vec::new();
    }
    let prs = match gh::open_prs_for_base(&cfg.trunk) {
        Ok(p) => p,
        Err(e) => {
            ctx.out.warn(format!(
                "could not list open PRs for overlap ({e}) — continuing offline"
            ));
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for pr in prs {
        if pr.head == branch {
            continue;
        }
        if pr.draft && !cfg.overlap_drafts {
            continue;
        }
        if pr.base != cfg.trunk {
            continue;
        }
        let theirs = match gh::pr_changed_files(pr.number) {
            Ok(f) => f,
            Err(e) => {
                ctx.out.warn(format!(
                    "could not read files for PR #{} ({e}) — skipping",
                    pr.number
                ));
                continue;
            }
        };
        let (exact, nearby) = classify_overlap(ours, &theirs);
        if !should_warn_overlap(&exact, &nearby) {
            continue;
        }
        ctx.out.warn(format!(
            "open PR #{} ({}) overlaps this branch — rebase or land serially; a path match is not a semantic conflict",
            pr.number, pr.url
        ));
        if !exact.is_empty() {
            ctx.out.hint(format!("exact: {}", exact.join(", ")));
        }
        if !nearby.is_empty() {
            ctx.out.hint(format!("nearby: {}", nearby.join(", ")));
        }
        out.push(Overlap {
            number: pr.number,
            url: pr.url,
            exact,
            nearby,
        });
    }
    out
}

/// `gh pr merge --auto --squash` on the branch's PR — it merges itself once checks pass.
fn arm_auto_merge(ctx: &Ctx, branch: &str) -> CliResult {
    ctx.out
        .step(format!("gh pr merge {branch} --auto --squash"));
    gh::enable_auto_merge(branch)?;
    ctx.out
        .success("auto-merge armed (squash, once checks pass)");
    Ok(())
}

fn tag(ctx: &Ctx, cfg: &FlowConfig, version: Option<String>, message: Option<String>) -> CliResult {
    git::ensure_repo()?;
    let branch = git::current_branch()?;
    if branch != cfg.trunk {
        return Err(CliError::usage(format!(
            "on {branch} — tags are cut from {} only",
            cfg.trunk
        )));
    }

    let version = match version {
        Some(v) => v,
        None => prompt_line(&ctx.out, &ctx.global, "Version (e.g. v0.4.0)", None)?,
    };
    validate_version(&version)?;

    let root = git::repo_root().map_err(CliError::tool)?;
    let target = release::semver_from_tag(&version).to_string();
    let midas_repo = release::is_midas_repo(&root);

    if midas_repo {
        heal_release_state(ctx, &root, &version, &target)?;
    } else if !git::is_clean()? {
        return Err(CliError::expected(
            "worktree is dirty — release tags must be from a clean trunk",
        ));
    }

    if !git::is_clean()? {
        return Err(CliError::expected(
            "worktree is dirty — commit or stash before tagging",
        ));
    }

    let latest = git::latest_tag();
    ctx.out.banner("Tag release");
    if latest.is_empty() {
        ctx.out.info("no existing tags");
    } else {
        ctx.out.info(format!("latest tag: {latest}"));
    }

    if midas_repo {
        let state = release::read_state(&root)?;
        if !state.matches(&target) {
            return Err(CliError::expected(format!(
                "versions still out of sync for {version} — {}",
                state.drift_summary(&target)
            )));
        }
        ctx.out.info(format!(
            "lockstep versions at {target} (cli, registry, midas.toml)"
        ));
    }

    let default_msg = format!("release {version}");
    let message = match message {
        Some(m) => m,
        None => prompt_line(&ctx.out, &ctx.global, "Tag message", Some(&default_msg))?,
    };

    let heal_note = if midas_repo && (git::tag_exists(&version) || git::remote_tag_exists(&version))
    {
        " (replacing a broken tag)"
    } else {
        ""
    };
    if !ctx.confirm(
        &format!("Create tag {version} and push to origin?{heal_note}"),
        true,
    )? {
        ctx.out.info("aborted");
        return Err(CliError::expected("aborted"));
    }

    if git::tag_exists(&version) {
        ctx.out.step(format!("git tag -d {version}"));
        git::delete_local_tag(&version).map_err(CliError::tool)?;
    }

    ctx.out.step(format!("git tag -a {version} -m {message:?}"));
    git::tag_annotated(&version, &message)?;
    ctx.out.step(format!("git push origin {version}"));
    git::push_tag(&version)?;
    ctx.out.success(format!("tagged and pushed {version}"));
    ctx.out
        .data(&json!({ "version": version }), |_| version.clone());
    Ok(())
}

/// Self-heal a midas release: bump lockstep versions when they lag the tag, commit, and remove a
/// broken local/remote tag so `cargo-dist` can succeed on re-push.
fn heal_release_state(ctx: &Ctx, root: &Path, version: &str, target: &str) -> CliResult {
    let state = release::read_state(root)?;
    let version_mismatch = !state.matches(target);
    let local_tag = git::tag_exists(version);
    let remote_tag = git::remote_tag_exists(version);

    if !version_mismatch && !local_tag && !remote_tag {
        if !git::is_clean()? {
            return Err(CliError::expected(
                "worktree is dirty — commit or stash before tagging",
            ));
        }
        return Ok(());
    }

    if !git::is_clean()? {
        return Err(CliError::expected(
            "worktree is dirty — commit or stash before release heal/tag",
        ));
    }

    if version_mismatch {
        ctx.out.info(format!(
            "self-healing: bumping lockstep versions to {target} for {version}"
        ));
        let paths = release::bump(root, target, &ctx.out)?;
        if !paths.is_empty() {
            let msg = format!("chore(release): bump versions to {version}");
            ctx.out
                .step(format!("git commit (release bump to {target})"));
            git::commit_paths(&msg, &paths).map_err(CliError::tool)?;
        }
    }

    if local_tag {
        ctx.out.step(format!("git tag -d {version} (broken tag)"));
        git::delete_local_tag(version).map_err(CliError::tool)?;
    }
    if remote_tag {
        ctx.out.step(format!(
            "git push origin :refs/tags/{version} (broken remote tag)"
        ));
        git::delete_remote_tag(version).map_err(CliError::tool)?;
    }

    Ok(())
}

fn validate_version(v: &str) -> Result<(), CliError> {
    let re = regex::Regex::new(r"^v\d+\.\d+\.\d+$").unwrap();
    if re.is_match(v) {
        Ok(())
    } else {
        Err(CliError::usage(
            "version must look like v1.2.3 (leading v, semver)",
        ))
    }
}

/// Print the active flow state, derived from the current git branch. On a feature branch
/// (`<type>/<slug>`) the paired pscale branch is `pscale_branch_from_git`; whether it physically
/// exists (best-effort live check) is reported as `dataIsolated`. Otherwise we're on the parent.
fn status(ctx: &Ctx, cfg: &FlowConfig) -> CliResult {
    git::ensure_repo()?;
    let git_branch = git::current_branch()?;
    if !is_feature_branch(&git_branch) {
        ctx.out.info(format!(
            "no active feature branch — running on parent ({})",
            cfg.parent
        ));
        ctx.out
            .data(&json!({ "active": false, "parent": cfg.parent }), |_| {
                format!("on parent ({})", cfg.parent)
            });
        return Ok(());
    }
    let pscale_branch = pscale_branch_from_git(&git_branch);
    let isolated = pscale::ensure_auth().is_ok() && pscale::branch_exists(cfg, &pscale_branch);
    ctx.out.data(
        &json!({
            "active": true,
            "gitBranch": git_branch,
            "pscaleBranch": pscale_branch,
            "dataIsolated": isolated,
            "parent": cfg.parent,
        }),
        |_| format!("{git_branch} → {pscale_branch} (isolated: {isolated})"),
    );
    Ok(())
}

/// Switch back to the parent branch and strip the managed `.env.local` block. With `--delete-data`,
/// also delete the paired pscale branch derived from the current git branch (if it exists). The
/// branch name is derived from git, and `pscale::delete_branch` refuses `main`/`dev`/parent, so a
/// stray `--delete-data` on a non-feature branch can't delete a shared branch.
fn end(ctx: &Ctx, cfg: &FlowConfig, name: Option<String>, delete_data: bool) -> CliResult {
    git::ensure_repo()?;
    let repo =
        Repo::at(&std::env::current_dir().map_err(CliError::tool)?).map_err(CliError::tool)?;
    let reg = repo.load().map_err(CliError::tool)?;
    let target = match &name {
        Some(n) => Some(reg.find(n).cloned().ok_or_else(|| {
            CliError::expected(format!(
                "no worktree instance named {n:?} — `midas flow instances` lists them"
            ))
        })?),
        None if !repo.is_main() => Some(
            reg.instances
                .iter()
                .find(|i| i.path == repo.toplevel)
                .cloned()
                .unwrap_or_else(|| Instance {
                    name: String::new(),
                    slot: 0,
                    path: repo.toplevel.clone(),
                    branch: git::current_branch().unwrap_or_default(),
                }),
        ),
        None => None,
    };
    drop(reg);
    if let Some(inst) = target {
        return end_worktree(ctx, cfg, &repo, inst, delete_data);
    }

    let git_branch = git::current_branch()?;
    if !is_feature_branch(&git_branch) {
        ctx.out.info("no active feature branch");
        return Ok(());
    }
    let pscale_branch = pscale_branch_from_git(&git_branch);

    ctx.out.step(format!("git checkout {}", cfg.trunk));
    git::checkout(&cfg.trunk)?;

    if delete_data {
        pscale::ensure_auth()?;
        if pscale::branch_exists(cfg, &pscale_branch) {
            ctx.out
                .step(format!("pscale branch delete {} {}", cfg.db, pscale_branch));
            pscale::delete_branch(cfg, &pscale_branch)?;
        } else {
            ctx.out
                .info(format!("no paired pscale branch {pscale_branch} to delete"));
        }
    } else if pscale::ensure_auth().is_ok() && pscale::branch_exists(cfg, &pscale_branch) {
        ctx.out.info(format!(
            "leaving pscale branch {pscale_branch} alive — pass --delete-data to delete"
        ));
    }

    env::clear_api_env_local(cfg)?;
    ctx.out.success("done");
    Ok(())
}

/// Remove a worktree instance: refuse while it has uncommitted work or a running `midas dev`, then
/// `git worktree remove` and free its slot. The git branch stays for `flow ship` / `flow clean`.
fn end_worktree(
    ctx: &Ctx,
    cfg: &FlowConfig,
    repo: &Repo,
    inst: Instance,
    delete_data: bool,
) -> CliResult {
    let shown = inst.path.display().to_string();
    if inst.path.exists() && !git::is_clean_at(&inst.path)? {
        return Err(CliError::expected(format!(
            "{shown} has uncommitted changes — commit, stash or discard them first"
        )));
    }
    if crate::cmd::proxy::routes()
        .iter()
        .any(|r| instance::canon(&r.root) == inst.path)
    {
        return Err(CliError::expected(format!(
            "`midas dev` is still running in {shown} — stop it first"
        )));
    }
    ctx.out.banner(format!("Removing worktree {shown}"));

    let pscale_branch = pscale_branch_from_git(&inst.branch);
    let has_branch =
        crate::flow::config::valid_branch_type(inst.branch.split('/').next().unwrap_or_default());
    if delete_data && has_branch {
        pscale::ensure_auth()?;
        if pscale::branch_exists(cfg, &pscale_branch) {
            ctx.out
                .step(format!("pscale branch delete {} {}", cfg.db, pscale_branch));
            pscale::delete_branch(cfg, &pscale_branch)?;
        }
    }

    if inst.path.exists() {
        ctx.out.step(format!("git worktree remove {shown}"));
        git::worktree_remove(&repo.main_worktree, &inst.path)?;
    }
    let mut reg = repo.load().map_err(CliError::tool)?;
    reg.instances.retain(|i| i.path != inst.path);
    repo.save(&reg).map_err(CliError::tool)?;

    ctx.out.success(format!("removed {shown}"));
    if !inst.branch.is_empty() {
        ctx.out.hint(format!(
            "branch {} is kept — `midas flow clean` prunes it once merged",
            inst.branch
        ));
    }
    if repo.toplevel == inst.path {
        ctx.out.hint(format!("cd {}", repo.main_worktree.display()));
    }
    ctx.out.data(
        &json!({ "removed": inst.path, "name": inst.name, "branch": inst.branch }),
        |_| format!("removed {shown}"),
    );
    Ok(())
}

/// The main checkout plus every registered worktree, with each one's shifted ports and, when its
/// `midas dev` has a proxy route, its URL.
fn instances(ctx: &Ctx, cfg: &FlowConfig, manifest: &Manifest) -> CliResult {
    git::ensure_repo()?;
    let repo =
        Repo::at(&std::env::current_dir().map_err(CliError::tool)?).map_err(CliError::tool)?;
    let mut reg = repo.load().map_err(CliError::tool)?;
    if !reg.prune_missing().is_empty() {
        repo.save(&reg).map_err(CliError::tool)?;
    }
    let project = repo.project();
    let routes = crate::cmd::proxy::routes();
    let proxy_port = crate::cmd::proxy::proxy_port();

    let mut all = vec![repo.main_instance()];
    all[0].branch = crate::proc::capture(
        "git",
        &[
            "-C",
            &repo.main_worktree.to_string_lossy(),
            "branch",
            "--show-current",
        ],
    )
    .unwrap_or_default();
    all.extend(reg.instances.iter().cloned());

    let rows: Vec<serde_json::Value> = all
        .iter()
        .map(|i| {
            let mut ports = serde_json::Map::new();
            if manifest.dev.tunnel {
                ports.insert("db".into(), json!(i.port(cfg.port)));
            }
            for p in &manifest.dev.processes {
                if let Some(port) = p.port {
                    ports.insert(p.name.clone(), json!(i.port(port)));
                }
            }
            let host = i.host(&project);
            let running = routes.iter().any(|r| r.host == host);
            json!({
                "name": i.name,
                "slot": i.slot,
                "path": i.path,
                "branch": i.branch,
                "host": host,
                "url": running.then(|| crate::cmd::proxy::url_for(&host, proxy_port)),
                "running": running,
                "ports": ports,
            })
        })
        .collect();

    ctx.out.data(&json!(rows), |_| {
        rows.iter()
            .map(|r| {
                let ports = r["ports"]
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .map(|(k, v)| format!("{k}:{v}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                format!(
                    "{:>2}  {:<20} {:<32} {}  {}",
                    r["slot"],
                    r["name"].as_str().unwrap_or_default(),
                    r["url"].as_str().unwrap_or("(not running)"),
                    ports,
                    r["path"].as_str().unwrap_or_default(),
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    });
    Ok(())
}

/// `flow env pull` for the checkout you're in. A worktree's managed DB block gets its own port.
fn env_pull(ctx: &Ctx, cfg: &FlowConfig) -> CliResult {
    git::ensure_repo()?;
    let repo =
        Repo::at(&std::env::current_dir().map_err(CliError::tool)?).map_err(CliError::tool)?;
    let branch = git::current_branch().unwrap_or_default();
    let (inst, _) = repo.current(&branch).map_err(CliError::tool)?;
    let mut wcfg = cfg.clone();
    wcfg.port = inst.port(cfg.port);
    let file = env::vercel_pull(&wcfg, &repo.toplevel, &repo.main_worktree)
        .map_err(|e| CliError::expected(e.to_string()))?;
    ctx.out
        .success(format!("Vercel Development env → {}", file.display()));
    ctx.out.data(
        &json!({ "file": file, "environment": "development" }),
        |_| file.display().to_string(),
    );
    Ok(())
}

/// The janitor: delete local feature branches whose work is merged into origin/<trunk>, plus their
/// paired pscale branches. "Merged" is git's `--merged` *or* a merged PR with that head (squash
/// merges leave no ancestry, so `--merged` alone misses the common case). The current branch and
/// trunk/parent are never candidates, and `pscale::delete_branch` refuses shared branches.
fn clean(ctx: &Ctx, cfg: &FlowConfig, dry_run: bool) -> CliResult {
    git::ensure_repo()?;
    gh::ensure_installed()?;
    gh::ensure_authed()?;

    ctx.out.banner("Cleaning merged feature branches");
    ctx.out.step("git fetch origin --prune");
    git::fetch()?;

    let current = git::current_branch()?;
    let merged_by_git = git::merged_branches(&cfg.trunk);
    let candidates: Vec<String> = git::local_branches()?
        .into_iter()
        .filter(|b| is_feature_branch(b) && *b != current)
        .filter(|b| merged_by_git.contains(b) || gh::merged_pr_exists(b))
        .collect();

    if candidates.is_empty() {
        ctx.out
            .info("nothing to clean — no merged feature branches");
        ctx.out
            .data(&json!({ "deleted": [], "dryRun": dry_run }), |_| {
                "nothing to clean".into()
            });
        return Ok(());
    }

    for b in &candidates {
        ctx.out.info(format!("merged: {b}"));
    }
    if dry_run {
        ctx.out
            .data(&json!({ "deleted": &candidates, "dryRun": true }), |_| {
                format!("{} branch(es) would be deleted", candidates.len())
            });
        return Ok(());
    }
    if !ctx.confirm(
        &format!(
            "Delete {} merged branch(es) (+ paired pscale branches)?",
            candidates.len()
        ),
        true,
    )? {
        return Err(CliError::expected("aborted"));
    }

    let pscale_ok = pscale::ensure_auth().is_ok();
    let mut deleted: Vec<String> = Vec::new();
    for branch in &candidates {
        // -D, not -d: a squash-merged branch isn't an ancestor of trunk, so -d would refuse.
        ctx.out.step(format!("git branch -D {branch}"));
        git::delete_local_branch(branch)?;
        let paired = pscale_branch_from_git(branch);
        if pscale_ok && pscale::branch_exists(cfg, &paired) {
            ctx.out
                .step(format!("pscale branch delete {} {}", cfg.db, paired));
            pscale::delete_branch(cfg, &paired)?;
        }
        deleted.push(branch.clone());
    }

    ctx.out
        .success(format!("cleaned {} branch(es)", deleted.len()));
    ctx.out
        .data(&json!({ "deleted": &deleted, "dryRun": false }), |_| {
            format!("cleaned {}", deleted.join(", "))
        });
    Ok(())
}

/// True when `branch` is a `<type>/<slug>` feature branch (non-empty slug after a known type prefix).
fn is_feature_branch(branch: &str) -> bool {
    BRANCH_TYPES.iter().any(|t| {
        let prefix = format!("{t}/");
        branch.starts_with(&prefix) && branch.len() > prefix.len()
    })
}
