//! `midas check` — the mechanical conformance gate. Deterministic only: it owns the blocking exit
//! code (2). Semantic/`review`-tier conventions are delegated to an external agent reviewer that
//! invokes this with `--json` and reads `standards/` (see `SPEC.md §8`); the binary does not run them.

use crate::checks::{Finding, Origin, Scanner};
use crate::core::exit::{CliError, CliResult};
use crate::core::Ctx;
use crate::flow::config::FlowConfig;
use crate::manifest::Manifest;
use crate::registry::{ArtifactRef, CheckSpec, Convention, Escape, Registry, Tier};
use serde::Serialize;
use serde_json::json;
use std::collections::HashSet;
use std::path::Path;

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// No violations.
    Pass,
    /// Blocking violation.
    Fail,
    /// Violation, but ledgered in `[deviations]` (allowed).
    Ledgered,
    /// Violation of an advisory-escape rule (non-blocking).
    Advisory,
    /// Not run: stack n/a, no mechanical spec, or a deferred check kind.
    Skipped,
    /// Drift inherited from the PR base (trunk debt) — reported, not gated.
    Inherited,
}

#[derive(Serialize)]
struct Result1 {
    id: String,
    title: String,
    tier: &'static str,
    escape: &'static str,
    outcome: Outcome,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    findings: Vec<Finding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    doc: Option<String>,
}

pub fn run(ctx: &Ctx, changed_only: bool, base: Option<String>) -> CliResult {
    let root = crate::manifest::resolve_root(&ctx.global)?;

    let (manifest, has_manifest) = match Manifest::find(&root)? {
        Some((m, _)) => (m, true),
        None => {
            ctx.out.warn(
                "no midas.toml found — using midian defaults (backend=rust, frontend=svelte)",
            );
            (Manifest::default(), false)
        }
    };

    let registry = Registry::embedded().map_err(CliError::tool)?;

    // Drift direction #1: the manifest pins a different standard version than this binary embeds.
    let pinned = manifest.standard.version.clone();
    if !pinned.is_empty() && pinned != registry.version {
        ctx.out.warn(format!(
            "midas.toml pins {pinned} but this binary embeds {} — `midas upgrade` (or re-pin)",
            registry.version
        ));
    }

    // AGT-0001 stamps/checks against the pin (falling back to embedded). Rules still come from the
    // embedded registry — the pin is only the managed-block version of record.
    let stamp = manifest.stamp_version(&registry.version).to_string();

    let mut scanner = Scanner::new(&root).map_err(CliError::tool)?;
    let flow = FlowConfig::from_manifest(&manifest);
    let spec = base.unwrap_or_else(|| format!("origin/{}", flow.trunk));
    // Attribution is for the full scan too — CI never passes `--changed`, and that's where
    // inherited trunk debt has to stop blocking unrelated PRs. No resolvable base, or being
    // on trunk itself, stays absolute.
    scanner.set_baseline(resolve_baseline(&root, &spec, &flow.trunk));
    if changed_only {
        let changed = changed_files(&root, &spec)?;
        scanner.retain(&changed);
        ctx.out.step(format!(
            "scanning {} ({} changed files; structure checks still run repo-wide)",
            root.display(),
            scanner.file_count()
        ));
    } else {
        ctx.out.step(format!(
            "scanning {} ({} files)",
            root.display(),
            scanner.file_count()
        ));
    }

    let mut results: Vec<Result1> = Vec::new();
    let mut review_count = 0usize;

    for conv in &registry.conventions {
        if conv.tier == Tier::Review {
            review_count += 1;
            continue;
        }
        results.push(evaluate(
            conv,
            &manifest,
            has_manifest,
            &mut scanner,
            &stamp,
        ));
    }

    // Validate the deviation ledger itself (SPEC §7): a `hard` rule can't be ledgered away — the
    // entry is an error even when the rule currently passes; an unknown id is probably a typo.
    let mut ledger_errors: Vec<String> = Vec::new();
    for id in manifest.deviations.keys() {
        match registry.by_id(id) {
            None => ctx.out.warn(format!(
                "[deviations] {id} — unknown convention id (typo, or from a newer standard)"
            )),
            Some(c) if c.escape == Escape::Hard => ledger_errors.push(format!(
                "[deviations] {id} — this rule is `hard`; a deviation entry is itself an error"
            )),
            Some(_) => {}
        }
    }

    let failed = results
        .iter()
        .filter(|r| r.outcome == Outcome::Fail)
        .count()
        + ledger_errors.len();
    let passed = results
        .iter()
        .filter(|r| r.outcome == Outcome::Pass)
        .count();
    let ledgered = results
        .iter()
        .filter(|r| r.outcome == Outcome::Ledgered)
        .count();
    let advisory = results
        .iter()
        .filter(|r| r.outcome == Outcome::Advisory)
        .count();
    let skipped = results
        .iter()
        .filter(|r| r.outcome == Outcome::Skipped)
        .count();
    let inherited = results
        .iter()
        .filter(|r| r.outcome == Outcome::Inherited)
        .count();

    let payload = json!({
        "version": registry.version,
        "root": root.display().to_string(),
        "mechanical": {
            "checked": results.len(),
            "passed": passed, "failed": failed, "ledgered": ledgered,
            "advisory": advisory, "inherited": inherited, "skipped": skipped,
            "ledger_errors": &ledger_errors,
            "results": &results,
        },
        "semantic": {
            "delegated": review_count,
            "semantic_strict": manifest.check.semantic_strict,
            "note": "review-tier conventions are delegated to an external agent reviewer (midas check is mechanical-only)"
        }
    });

    let verbose = ctx.global.verbose > 0;
    ctx.out.data(&payload, |s| {
        let mut o = String::new();
        o.push_str(&s.bold("MECHANICAL"));
        o.push_str(&s.dim("  (deterministic · gates CI)\n"));
        for r in &results {
            match r.outcome {
                Outcome::Pass if !verbose => continue,
                Outcome::Skipped if !verbose => continue,
                _ => {}
            }
            let marker = match r.outcome {
                Outcome::Pass => s.green("✓"),
                Outcome::Fail => s.red("✗"),
                Outcome::Ledgered => s.yellow("⚑"),
                Outcome::Advisory => s.yellow("⚠"),
                Outcome::Skipped => s.dim("·"),
                Outcome::Inherited => s.dim("≈"),
            };
            o.push_str(&format!("  {marker} {}  {}\n", s.dim(&r.id), r.title));
            if let Some(note) = &r.note {
                o.push_str(&format!("      {}\n", s.dim(note)));
            }
            if matches!(
                r.outcome,
                Outcome::Fail | Outcome::Ledgered | Outcome::Advisory | Outcome::Inherited
            ) {
                if let Some(doc) = &r.doc {
                    o.push_str(&format!("      {}\n", s.dim(&format!("standards/{doc}"))));
                }
            }
            for f in r.findings.iter().take(8) {
                let loc = if f.line > 0 {
                    format!("{}:{}", f.file, f.line)
                } else {
                    f.file.clone()
                };
                let loc = match f.origin {
                    Some(Origin::Trunk) => format!("≈ {loc}"),
                    Some(Origin::Branch) | None => loc,
                };
                o.push_str(&format!("      {}  {}\n", s.dim(&loc), f.text));
            }
            if r.findings.len() > 8 {
                o.push_str(&format!("      {}\n", s.dim(&format!("… +{} more", r.findings.len() - 8))));
            }
        }
        for e in &ledger_errors {
            o.push_str(&format!("  {} {}\n", s.red("✗"), e));
        }
        o.push_str(&format!(
            "\n  {} passed · {} failed · {} ledgered · {} advisory · {} inherited · {} skipped\n",
            s.green(&passed.to_string()),
            if failed > 0 { s.red(&failed.to_string()) } else { failed.to_string() },
            ledgered,
            advisory,
            inherited,
            skipped,
        ));
        o.push('\n');
        o.push_str(&s.bold("SEMANTIC"));
        o.push_str(&s.dim(&format!(
            "  (delegated — not run here)\n  {review_count} review-tier conventions — run your agent reviewer with standards/ as context\n"
        )));
        o
    });

    if failed > 0 {
        Err(CliError::expected(format!(
            "{failed} mechanical violation(s)"
        )))
    } else {
        Ok(())
    }
}

/// The evaluated state of one convention against a tree: the classified [`Outcome`] plus the
/// findings and an optional human note. Shared by `check` (which gates) and `drift` (which diffs
/// two registry versions), so both classify a convention identically — no checker/differ skew.
pub struct Eval {
    pub outcome: Outcome,
    pub findings: Vec<Finding>,
    pub note: Option<String>,
    pub skip_reason: Option<String>,
}

/// Classify a single convention against the tree, mirroring `check`'s logic: applicability →
/// mechanical spec → findings → escape/ledger classification. `drift` calls this once per registry
/// version to compute the before/after outcomes for the same working tree + ledger.
/// `standard_version` is the managed-block stamp to assert (the project's pin, or the registry
/// version when `drift` evaluates a historical snapshot).
pub fn outcome_of(
    conv: &Convention,
    manifest: &Manifest,
    has_manifest: bool,
    scanner: &mut Scanner,
    standard_version: &str,
) -> Eval {
    let eval = |outcome: Outcome, findings: Vec<Finding>, note: Option<String>| Eval {
        outcome,
        findings,
        note,
        skip_reason: None,
    };

    if !applicable(conv, manifest, has_manifest) {
        return eval(
            Outcome::Skipped,
            vec![],
            Some("stack not applicable".into()),
        );
    }

    let spec = match &conv.check {
        Some(s) => s,
        None => {
            return eval(
                Outcome::Skipped,
                vec![],
                Some("no mechanical check defined".into()),
            )
        }
    };

    // Registry globs/paths are layer-relative; `[layout]` maps them onto this repo's shape.
    let prefix = layer_prefix(manifest, &conv.layer);

    let (findings, mut note) = match spec {
        CheckSpec::BannedCall {
            pattern,
            allow_in,
            globs,
            message,
        } => {
            let globs = prefixed(&prefix, globs);
            // Per-project exceptions from `[check.allow]` are repo-relative, appended as-is.
            let mut allow = prefixed(&prefix, allow_in);
            if let Some(extra) = manifest.check.allow.get(&conv.id) {
                allow.extend(extra.iter().cloned());
            }
            match scanner.banned_call(pattern, &allow, &globs) {
                Ok((f, truncated)) => {
                    let mut n = message.clone();
                    if truncated {
                        n = Some(format!("{} (truncated)", n.unwrap_or_default()));
                    }
                    (f, n)
                }
                Err(e) => return eval(Outcome::Skipped, vec![], Some(format!("check error: {e}"))),
            }
        }
        CheckSpec::FileStructure {
            must_exist,
            must_not_exist,
        } => (
            scanner.file_structure(
                &prefixed(&prefix, must_exist),
                &prefixed(&prefix, must_not_exist),
            ),
            None,
        ),
        CheckSpec::BannedFile { globs, message } => {
            match scanner.banned_file(&prefixed(&prefix, globs), message.as_deref()) {
                Ok(f) => (f, None),
                Err(e) => return eval(Outcome::Skipped, vec![], Some(format!("check error: {e}"))),
            }
        }
        CheckSpec::ManagedBlock {} => (managed_block_findings(scanner, standard_version), None),
        CheckSpec::ArtifactHash { source, artifact } => {
            match artifact_hash_findings(conv, manifest, has_manifest, scanner, source, artifact) {
                Ok(f) => (f, None),
                Err(note) => return eval(Outcome::Skipped, vec![], Some(note)),
            }
        }
        CheckSpec::CanonContext {
            globs,
            exclude,
            canon_true_globs,
            capped_glob,
            max_lines,
        } => {
            let globs = prefixed(&prefix, globs);
            let exclude = prefixed(&prefix, exclude);
            let canon_true_globs = prefixed(&prefix, canon_true_globs);
            match scanner.canon_context(
                &globs,
                &exclude,
                &canon_true_globs,
                capped_glob.as_deref(),
                max_lines.unwrap_or(80),
            ) {
                Ok(f) => (f, None),
                Err(e) => return eval(Outcome::Skipped, vec![], Some(format!("check error: {e}"))),
            }
        }
        CheckSpec::SourceDrift {
            globs,
            exclude,
            require_sources,
            grace_days,
        } => match scanner.source_drift(
            &prefixed(&prefix, globs),
            &prefixed(&prefix, exclude),
            *require_sources,
            *grace_days,
        ) {
            Ok(f) => (f, None),
            Err(e) => return eval(Outcome::Skipped, vec![], Some(format!("check error: {e}"))),
        },
        // Registry newer than this binary — report, don't crash. See CheckSpec::Unknown.
        CheckSpec::Unknown => {
            return eval(
                Outcome::Skipped,
                vec![],
                Some("check kind unknown to this midas build — upgrade the CLI".into()),
            )
        }
        CheckSpec::DocLifecycle {
            rule,
            root,
            exclude,
            code_globs,
        } => {
            // Repo-relative by construction: the docs layer has no `[layout]` mapping, so the
            // corpus lives at `root` and only there.
            if manifest.docs.scopes.is_empty() {
                return eval(
                    Outcome::Skipped,
                    vec![],
                    Some("no `[docs] scopes` declared — repo has not opted into DOC".into()),
                );
            }
            match scanner.doc_lifecycle(rule, root, &manifest.docs.scopes, exclude, code_globs) {
                Ok(f) => (f, None),
                Err(e) => return eval(Outcome::Skipped, vec![], Some(format!("check error: {e}"))),
            }
        }
    };

    if findings.is_empty() {
        // Date-based DOC/AGT drift is uncomputable in a shallow clone. Structural
        // findings (missing `sources:`) still fail above; an empty run is skipped
        // with a machine-readable reason rather than a false pass.
        if let Some(reason) = scanner.drift_skip_reason() {
            let date_based = match spec {
                CheckSpec::SourceDrift { .. } => true,
                CheckSpec::DocLifecycle { rule, .. } => rule == "drift",
                _ => false,
            };
            if date_based {
                return Eval {
                    outcome: Outcome::Skipped,
                    findings: vec![],
                    note: Some(
                        "date-based DOC/AGT drift skipped — shallow clone has no history (CI: fetch-depth: 0)"
                            .into(),
                    ),
                    skip_reason: Some(reason.to_string()),
                };
            }
        }
        return eval(Outcome::Pass, vec![], None);
    }

    // Every finding is trunk-origin: the source moved on the PR base, not this branch.
    // Inherited bypasses `escape: hard` — the gate moved to the PR that moved the source.
    if findings.iter().all(|f| f.origin == Some(Origin::Trunk)) {
        let n = findings.len();
        let base = scanner.baseline().unwrap_or("the PR base");
        return eval(
            Outcome::Inherited,
            findings,
            Some(format!(
                "{n} inherited from {base} — trunk debt; the gate moved to the PR that moved the source"
            )),
        );
    }

    // Violations present — classify by escape policy + deviation ledger.
    let deviated = manifest.deviations.contains_key(&conv.id);
    match conv.escape {
        Escape::Advisory => eval(Outcome::Advisory, findings, note.take()),
        Escape::Ledgered if deviated => {
            let reason = manifest
                .deviations
                .get(&conv.id)
                .cloned()
                .unwrap_or_default();
            eval(
                Outcome::Ledgered,
                findings,
                Some(format!("ledgered: {reason}")),
            )
        }
        Escape::Hard if deviated => eval(
            Outcome::Fail,
            findings,
            Some("deviation ignored — this rule is `hard` (no escape allowed)".into()),
        ),
        _ => eval(Outcome::Fail, findings, note.take()),
    }
}

/// The default layer→dir mapping (the midian monorepo shape), overridable via `[layout]`.
fn layer_prefix(manifest: &Manifest, layer: &str) -> Option<String> {
    let default = match layer {
        "backend" => "app/api",
        "frontend" => "app/web",
        _ => return None, // stack-agnostic layers use repo-relative paths as written
    };
    let dir = manifest
        .layout
        .get(layer)
        .map(String::as_str)
        .unwrap_or(default)
        .trim_matches('/');
    if dir.is_empty() || dir == "." {
        None
    } else {
        Some(dir.to_string())
    }
}

fn prefixed(prefix: &Option<String>, paths: &[String]) -> Vec<String> {
    match prefix {
        Some(p) => paths.iter().map(|g| format!("{p}/{g}")).collect(),
        None => paths.to_vec(),
    }
}

/// AGT-0001: `AGENTS.md` must carry the managed block, stamped with the evaluated version.
fn managed_block_findings(scanner: &Scanner, version: &str) -> Vec<Finding> {
    use crate::cmd::sync::{status_of, BlockStatus, REQUIRED_TARGETS};
    let mut findings = Vec::new();
    for name in REQUIRED_TARGETS {
        let existing = std::fs::read_to_string(scanner.root().join(name)).ok();
        let text = match status_of(existing.as_deref(), version) {
            BlockStatus::Current => continue,
            BlockStatus::Stale => {
                format!("managed block is stale (want {version}) — run `midas sync`")
            }
            BlockStatus::Missing => "managed block missing — run `midas sync`".to_string(),
        };
        findings.push(Finding::at(name.to_string(), 0, text));
    }
    findings
}

/// `artifact-hash`: both halves of the pair must be tracked (not gitignored) — see
/// [`crate::registry::CheckSpec::ArtifactHash`]. `Err` (a `Legacy` free-text side, from a frozen
/// pre-0.5.0 snapshot) means the whole check is `Skipped`, matching that snapshot's real behavior.
/// A side whose layer the project doesn't declare at all (e.g. a `frontend` glob on a backend-only
/// `service` profile) is vacuously satisfied — same "layer not applicable" rule `applicable()` uses
/// for a convention's own layer, applied per-side since a pair can span two layers.
fn artifact_hash_findings(
    conv: &Convention,
    manifest: &Manifest,
    has_manifest: bool,
    scanner: &Scanner,
    source: &ArtifactRef,
    artifact: &ArtifactRef,
) -> Result<Vec<Finding>, String> {
    let mut findings = Vec::new();
    for (label, r) in [("source", source), ("artifact", artifact)] {
        let ArtifactRef::Real { layer, glob } = r else {
            return Err("artifact-hash check deferred (frozen pre-0.5.0 registry)".into());
        };
        let layer = layer.as_deref().unwrap_or(conv.layer.as_str());
        if !layer_applies(manifest, has_manifest, layer) {
            continue;
        }
        let prefix = layer_prefix(manifest, layer);
        let full_glob = match &prefix {
            Some(p) => format!("{p}/{glob}"),
            None => glob.clone(),
        };
        match scanner.any_match(&full_glob) {
            Ok(true) => {}
            Ok(false) => findings.push(Finding::at(
                full_glob,
                0,
                format!(
                    "{label} is missing or gitignored — commit it so the pair can't silently drift"
                ),
            )),
            Err(e) => return Err(format!("check error: {e}")),
        }
    }
    Ok(findings)
}

/// Whether `layer` applies to this project at all (ignoring which *stack* it's pinned to — see
/// [`applicable`] for that half). Stack-agnostic layers always apply.
fn layer_applies(manifest: &Manifest, has_manifest: bool, layer: &str) -> bool {
    if !matches!(layer, "backend" | "frontend" | "cli") {
        return true;
    }
    match current_stack(manifest, layer) {
        Some(_) => true,
        None if has_manifest => false, // project declares no such layer → n/a
        None => matches!(layer, "backend" | "frontend"), // midian no-manifest defaults
    }
}

fn evaluate(
    conv: &Convention,
    manifest: &Manifest,
    has_manifest: bool,
    scanner: &mut Scanner,
    standard_version: &str,
) -> Result1 {
    let e = outcome_of(conv, manifest, has_manifest, scanner, standard_version);
    Result1 {
        id: conv.id.clone(),
        title: conv.title.clone(),
        tier: "check",
        escape: escape_str(conv.escape),
        outcome: e.outcome,
        findings: e.findings,
        note: e.note,
        skip_reason: e.skip_reason,
        doc: conv.doc.clone(),
    }
}

/// A convention applies unless it pins a `stack` that differs from the project's current stack for
/// its layer — [`layer_applies`] handles "does this layer exist here at all"; this adds "and does it
/// match the pinned stack". The midian defaults (backend=rust, frontend=svelte) are only assumed when
/// there's no manifest at all (the `check --root midian` convenience before midian adopts a
/// `midas.toml`).
pub(super) fn applicable(conv: &Convention, manifest: &Manifest, has_manifest: bool) -> bool {
    let Some(want) = &conv.stack else {
        return true;
    };
    let layer = conv.layer.as_str();
    if !layer_applies(manifest, has_manifest, layer) {
        return false;
    }
    let current = current_stack(manifest, layer).unwrap_or_else(|| default_stack(layer));
    &current == want
}

/// The no-manifest midian defaults for a stack-pinned layer; an app repo has no CLI layer.
fn default_stack(layer: &str) -> String {
    match layer {
        "backend" => "rust".into(),
        "frontend" => "svelte".into(),
        _ => String::new(),
    }
}

fn current_stack(manifest: &Manifest, layer: &str) -> Option<String> {
    manifest.stack.get(layer).and_then(|l| l.current.clone())
}

fn escape_str(e: Escape) -> &'static str {
    match e {
        Escape::Hard => "hard",
        Escape::Ledgered => "ledgered",
        Escape::Advisory => "advisory",
    }
}

/// Merge-base of `spec` and `HEAD`, or `None` if either ref is missing.
fn merge_base(root: &Path, spec: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["merge-base", spec, "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

/// Attribution base: the merge-base with `spec`, unless we're on trunk (no PR to bill, so
/// findings stay absolute and trunk can't accumulate silent debt).
///
/// "On trunk" is decided by branch name, not by SHA: a branch just started with
/// `midas flow start` sits at the trunk tip too, so merge-base == HEAD is also what the
/// pre-commit hook sees for the first commit on every feature branch — and that is exactly
/// where inherited drift must not block. Only a detached HEAD (CI on a trunk push) falls
/// back to the SHA test.
fn resolve_baseline(root: &Path, spec: &str, trunk: &str) -> Option<String> {
    let base = merge_base(root, spec)?;
    match current_branch(root) {
        Some(branch) => (branch != trunk).then_some(base),
        None => {
            let head = git_stdout(root, &["rev-parse", "HEAD"])?;
            (base != head).then_some(base)
        }
    }
}

/// The checked-out branch name, or `None` when HEAD is detached (or outside a repo).
fn current_branch(root: &Path) -> Option<String> {
    git_stdout(root, &["symbolic-ref", "--short", "-q", "HEAD"])
}

fn git_stdout(root: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The changed-file set for `--changed`: everything different from the merge-base with
/// `spec` (default `origin/<trunk>`) plus untracked files. Without a resolvable base it
/// degrades to working-tree changes vs HEAD. Paths come back toplevel-relative from git;
/// they're remapped to be relative to `root` so they match the scanner's file list.
fn changed_files(root: &Path, spec: &str) -> Result<HashSet<String>, CliError> {
    let git = |args: &[&str]| -> Result<String, CliError> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .map_err(CliError::tool)?;
        if !out.status.success() {
            return Err(CliError::usage(format!(
                "--changed requires a git repo: git {} failed",
                args.join(" ")
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };

    let toplevel =
        std::fs::canonicalize(git(&["rev-parse", "--show-toplevel"])?).map_err(CliError::tool)?;
    let base = merge_base(root, spec);

    let mut raw: Vec<String> = Vec::new();
    let diff_target = base.as_deref().unwrap_or("HEAD");
    if let Ok(out) = git(&["diff", "--name-only", diff_target]) {
        raw.extend(out.lines().map(str::to_string));
    }
    // --full-name: toplevel-relative like `diff --name-only`, regardless of the -C cwd.
    if let Ok(out) = git(&["ls-files", "--others", "--exclude-standard", "--full-name"]) {
        raw.extend(out.lines().map(str::to_string));
    }

    // Remap toplevel-relative → root-relative (they differ when --root points inside the repo).
    let root_abs = std::fs::canonicalize(root).map_err(CliError::tool)?;
    let mut set = HashSet::new();
    for p in raw.into_iter().filter(|p| !p.is_empty()) {
        let abs = toplevel.join(&p);
        if let Ok(rel) = abs.strip_prefix(&root_abs) {
            set.insert(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(set)
}
