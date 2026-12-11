//! `midas migrate` — apply the forward-only `db/migrations/NNN_*.sql` against the local pscale
//! tunnel, or report status. The runner itself lives in [`crate::flow::migrate`]; this is the thin
//! command surface (arg parsing, runtime, exit-code mapping, human/JSON output).
//!
//! Dev/preview-only by construction (OPS-0004/OPS-0009): the runner refuses any non-local target —
//! schema reaches prod only through a reviewed PlanetScale deploy request, never `midas migrate`.

use crate::core::exit::{CliError, CliResult};
use crate::core::Ctx;
use crate::flow::config::{is_local_mysql_url, FlowConfig};
use crate::flow::migrate::{self, MigrateError, Report};
use crate::manifest::Manifest;
use clap::Subcommand;
use std::path::Path;

#[derive(Subcommand)]
pub enum MigrateCmd {
    /// Apply every pending migration in order (the default).
    Apply {
        /// Allow applying even when the current git branch has no paired pscale branch
        /// (targets shared parent — usually wrong under safe migrations).
        #[arg(long)]
        force: bool,
    },
    /// Show which migrations are applied vs pending (read-only).
    Status,
    /// Record migrations as applied without running them — for a branch a deploy request already
    /// migrated. No DDL, no isolation check; still loopback-only (OPS-0009).
    Stamp {
        /// Migration files to record (`NNN_slug.sql` or a `db/migrations/…` path).
        #[arg(required = true)]
        files: Vec<String>,
    },
}

pub fn run(ctx: &Ctx, cmd: MigrateCmd) -> CliResult {
    let start = crate::manifest::resolve_root(&ctx.global).map_err(CliError::tool)?;
    let (manifest, root) = match Manifest::find(&start).map_err(CliError::tool)? {
        Some((m, r)) => (m, r),
        None => {
            return Err(CliError::usage(
                "no midas.toml found — run from a midas project (or pass --root)",
            ))
        }
    };
    let cfg = FlowConfig::from_manifest(&manifest);
    let url = resolve_url(&cfg)?;
    match cmd {
        MigrateCmd::Apply { force } => {
            require_isolated(&cfg, force)?;
            let report = block_on(migrate::apply(&url, &root)).map_err(to_cli_err)?;
            print_apply(ctx, &report);
            Ok(())
        }
        MigrateCmd::Status => {
            let report = block_on(migrate::status(&url, &root)).map_err(to_cli_err)?;
            print_status(ctx, &report);
            Ok(())
        }
        MigrateCmd::Stamp { files } => {
            let report = block_on(migrate::stamp(&url, &root, &files)).map_err(to_cli_err)?;
            print_stamp(ctx, &report);
            Ok(())
        }
    }
}

/// Apply pending migrations as part of `midas dev` (after the tunnel is up, before the app starts).
/// Prints a concise line through `ctx.out`; callers decide whether to abort on failure.
/// `midas dev`'s pre-start migrate. A worktree instance passes its own tunnel URL, because the
/// shell's `MYSQL_DATABASE_URL` (if any) points at the main checkout's tunnel.
pub fn apply_pending(ctx: &Ctx, cfg: &FlowConfig, root: &Path, tunnel_only: bool) -> CliResult {
    let url = if tunnel_only {
        cfg.tunnel_url()
    } else {
        resolve_url(cfg)?
    };
    let report = block_on(migrate::apply(&url, root)).map_err(to_cli_err)?;
    print_adopted(ctx, &report);
    if report.newly_applied.is_empty() {
        ctx.out.step("migrations up to date");
    } else {
        ctx.out.success(format!(
            "applied {} migration(s)",
            report.newly_applied.len()
        ));
    }
    Ok(())
}

/// Refuse `migrate apply` against shared parent unless `--force`.
fn require_isolated(cfg: &FlowConfig, force: bool) -> Result<(), CliError> {
    if force {
        return Ok(());
    }
    let branch = crate::flow::git::current_branch().map_err(CliError::tool)?;
    if crate::flow::pscale::is_data_isolated(cfg, &branch) {
        return Ok(());
    }
    Err(CliError::expected(format!(
        "refusing to migrate on shared `{}` — run `midas flow isolate` first (or pass --force)",
        cfg.parent
    )))
}

/// Resolve the sqlx URL and enforce the local-only guard (OPS-0009).
fn resolve_url(cfg: &FlowConfig) -> Result<String, CliError> {
    let url = cfg.migrate_url();
    if !is_local_mysql_url(&url) {
        return Err(CliError::expected(
            "refusing to migrate a non-local database — schema reaches prod only via a \
             reviewed PlanetScale deploy request, never `midas migrate` (OPS-0009)",
        ));
    }
    Ok(url)
}

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime")
        .block_on(fut)
}

/// `Drift` is a clean "no" (exit 2); `Failed` is a tool error (exit 1). Both are printed by the
/// top-level `finish`.
fn to_cli_err(e: MigrateError) -> CliError {
    match e {
        MigrateError::Drift(msg) | MigrateError::Unknown(msg) | MigrateError::Partial(msg) => {
            CliError::expected(msg)
        }
        MigrateError::Failed(err) => CliError::tool(err),
    }
}

/// Say which files were recorded rather than run; the ledger changed without any SQL executing.
fn print_adopted(ctx: &Ctx, report: &Report) {
    for file in &report.adopted {
        ctx.out.info(format!(
            "adopted {file} — already in the schema, recorded only"
        ));
    }
}

fn print_apply(ctx: &Ctx, report: &Report) {
    print_adopted(ctx, report);
    for file in &report.newly_applied {
        ctx.out.success(format!("applied {file}"));
    }
    let applied = report.states.iter().filter(|s| s.applied).count();
    if report.newly_applied.is_empty() {
        ctx.out
            .success(format!("up to date — {applied} migration(s) applied"));
    } else {
        ctx.out.success(format!(
            "{} applied this run — {applied} total",
            report.newly_applied.len()
        ));
    }
    ctx.out.data(report, |_| human_summary(report));
}

fn print_stamp(ctx: &Ctx, report: &Report) {
    for file in &report.newly_applied {
        ctx.out.success(format!("stamped {file}"));
    }
    if report.newly_applied.is_empty() {
        ctx.out.success("already recorded — nothing stamped");
    }
    ctx.out.data(report, |_| human_summary(report));
}

fn print_status(ctx: &Ctx, report: &Report) {
    let pending = report.states.iter().filter(|s| !s.applied).count();
    for s in &report.states {
        let mark = if s.applied { "✓" } else { "·" };
        let tail = match (s.applied, report.adopted.contains(&s.version)) {
            (true, _) => "",
            (false, true) => " (pending — already in the schema, apply will record it)",
            (false, false) => " (pending)",
        };
        ctx.out.info(format!("{mark} {}{tail}", s.version));
    }
    ctx.out.step(format!(
        "{} applied · {pending} pending",
        report.states.len() - pending
    ));
    ctx.out.data(report, |_| human_summary(report));
}

fn human_summary(report: &Report) -> String {
    let pending = report.states.iter().filter(|s| !s.applied).count();
    format!(
        "{} migrations · {} applied · {} pending",
        report.states.len(),
        report.states.len() - pending,
        pending
    )
}
