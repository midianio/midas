//! Agent configuration: two files, two owners, both fail-closed.
//!
//! - **`midas.toml` `[agents]`** — the shared engineering policy (permission ceiling, routing
//!   limits, verification profiles, review gate, resource defaults). It is read from the **base
//!   branch** (`origin/<trunk>`, then `<trunk>`, then the primary checkout), so a feature branch
//!   cannot loosen the rules it runs under.
//! - **`midas.local.toml`** — one person's setup (which CLIs and plans, models, premium/reserve,
//!   memory limits). Git-ignored; never holds policy.
//!
//! Every table is `deny_unknown_fields` and every value is range-checked: a typo, a wrong type, or
//! a parse error is an error. Nothing here ever falls back to a more permissive default.

use super::{AgentId, Permission, Strategy};
use crate::manifest::{Manifest, MANIFEST_NAME};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const LOCAL_NAME: &str = "midas.local.toml";
/// Usage data older than this is treated as stale unless `[quota] stale_after_seconds` says otherwise.
pub const DEFAULT_STALE_AFTER_SECS: u64 = 900;
/// Headroom a `premium` plan keeps for interactive work when no explicit `reserve` is set.
pub const DEFAULT_PREMIUM_RESERVE: f64 = 0.15;

// ---------------------------------------------------------------------------------------------
// Shared policy — `[agents]` in the committed midas.toml
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SharedAgents {
    #[serde(default)]
    pub permissions: PermissionPolicy,
    #[serde(default)]
    pub routing: RoutingPolicy,
    /// Named verification profiles (`[agents.verify.<name>]`) used by `midas job`.
    #[serde(default)]
    pub verify: BTreeMap<String, VerifyProfile>,
    #[serde(default)]
    pub review: ReviewGate,
    #[serde(default)]
    pub resources: ResourcePolicy,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionPolicy {
    /// Profile `midas agent run` uses when `--permission` is omitted.
    #[serde(default = "default_permission")]
    pub default: Permission,
    /// The loosest profile anyone may request in this repo. `full` must be opted into here.
    #[serde(default = "default_permission")]
    pub max: Permission,
}

fn default_permission() -> Permission {
    Permission::WorkspaceWrite
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        PermissionPolicy {
            default: default_permission(),
            max: default_permission(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingPolicy {
    #[serde(default = "default_strategy")]
    pub strategy: Strategy,
    /// Used fraction where the quota penalty starts ramping.
    #[serde(default = "default_soft")]
    pub soft_limit: f64,
    /// Used fraction where an agent stops being eligible.
    #[serde(default = "default_hard")]
    pub hard_limit: f64,
    /// Try the next ranked agent on a real rate-limit/auth signal.
    #[serde(default = "default_true")]
    pub fallback: bool,
    /// Wall-clock limit for one agent attempt.
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

fn default_strategy() -> Strategy {
    Strategy::Hybrid
}
fn default_soft() -> f64 {
    0.85
}
fn default_hard() -> f64 {
    0.98
}
fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    1800
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        RoutingPolicy {
            strategy: default_strategy(),
            soft_limit: default_soft(),
            hard_limit: default_hard(),
            fallback: true,
            timeout_seconds: default_timeout(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyProfile {
    pub commands: Vec<String>,
    /// Heavy steps (cargo, vitest, playwright) queue instead of running side by side.
    #[serde(default)]
    pub heavy: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewGate {
    /// A job must pass a cross-model read-only review before it is "ready".
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub lenses: Vec<String>,
    /// Built-in council skills the base branch permits the project to replace.
    #[serde(default)]
    pub allow_skill_overrides: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcePolicy {
    /// systemd `MemoryHigh` per job, e.g. `"6G"`.
    pub memory_high: Option<String>,
    /// systemd `MemoryMax` per job, e.g. `"8G"`.
    pub memory_max: Option<String>,
    pub slice_memory_max: Option<String>,
    // Accepted for compatibility with Phase 1 configuration. Never gate by job count.
    pub max_parallel_jobs: Option<u32>,
}

impl SharedAgents {
    fn validate(&self) -> Result<()> {
        let p = &self.permissions;
        if p.default > p.max {
            bail!(
                "[agents.permissions] default = \"{}\" is looser than max = \"{}\"",
                p.default,
                p.max
            );
        }
        let r = &self.routing;
        if !(r.soft_limit > 0.0 && r.soft_limit < r.hard_limit && r.hard_limit <= 1.0) {
            bail!(
                "[agents.routing] needs 0 < soft_limit < hard_limit <= 1 (got {} and {})",
                r.soft_limit,
                r.hard_limit
            );
        }
        if r.timeout_seconds == 0 {
            bail!("[agents.routing] timeout_seconds must be greater than 0");
        }
        for lens in &self.review.lenses {
            if lens.trim().is_empty() || lens.chars().any(char::is_control) {
                bail!("[agents.review] lens names must be nonempty and single-line");
            }
        }
        for name in &self.review.allow_skill_overrides {
            if !super::skills::is_builtin(name) {
                bail!("[agents.review] unknown built-in skill {name:?} in allow_skill_overrides");
            }
        }
        for (name, v) in &self.verify {
            if v.commands.is_empty() || v.commands.iter().any(|c| c.trim().is_empty()) {
                bail!("[agents.verify.{name}] commands must be a non-empty list of commands");
            }
        }
        for (key, value) in [
            ("memory_high", &self.resources.memory_high),
            ("memory_max", &self.resources.memory_max),
            ("slice_memory_max", &self.resources.slice_memory_max),
        ] {
            if let Some(v) = value {
                parse_memory(v).with_context(|| format!("[agents.resources] {key}"))?;
            }
        }
        if let (Some(high), Some(max)) = (&self.resources.memory_high, &self.resources.memory_max) {
            if parse_memory(high)? > parse_memory(max)? {
                bail!("memory_high cannot exceed memory_max");
            }
        }
        if self.resources.max_parallel_jobs == Some(0) {
            bail!("[agents.resources] max_parallel_jobs must be at least 1");
        }
        Ok(())
    }
}

/// Parse the `[agents]` table out of a whole `midas.toml` text. A file with no `[agents]` table
/// yields the (safe) defaults; anything malformed is an error.
pub fn parse_shared(text: &str) -> Result<SharedAgents> {
    let doc: toml::Table = toml::from_str(text)?;
    let cfg = match doc.get("agents") {
        None => SharedAgents::default(),
        Some(v) => v
            .clone()
            .try_into::<SharedAgents>()
            .map_err(|e| anyhow!("[agents]: {e}"))?,
    };
    cfg.validate()?;
    Ok(cfg)
}

/// A systemd-style size (`512M`, `8G`) → bytes.
pub fn parse_memory(s: &str) -> Result<u64> {
    let t = s.trim();
    let (digits, mult) = match t.chars().last() {
        Some('K') => (&t[..t.len() - 1], 1u64 << 10),
        Some('M') => (&t[..t.len() - 1], 1u64 << 20),
        Some('G') => (&t[..t.len() - 1], 1u64 << 30),
        Some('T') => (&t[..t.len() - 1], 1u64 << 40),
        _ => bail!("\"{s}\" is not a size — use a number with a K/M/G/T suffix, e.g. \"8G\""),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| anyhow!("\"{s}\" is not a size — use e.g. \"8G\""))?;
    if n == 0 {
        bail!("\"{s}\" must be greater than zero");
    }
    n.checked_mul(mult)
        .ok_or_else(|| anyhow!("\"{s}\" is too large"))
}

// ---------------------------------------------------------------------------------------------
// Local setup — midas.local.toml (git-ignored)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalConfig {
    /// `[agents.<id>]` — one table per CLI this person has.
    #[serde(default)]
    pub agents: BTreeMap<AgentId, LocalAgent>,
    #[serde(default)]
    pub routing: LocalRouting,
    #[serde(default)]
    pub quota: QuotaCfg,
    #[serde(default)]
    pub resources: LocalResources,
    #[serde(default)]
    pub jobs: LocalJobs,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalJobs {
    /// Ordered primary checkouts of the same repository, including this one.
    #[serde(default)]
    pub sibling_clones: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalAgent {
    /// Default: enabled when the CLI is on PATH.
    pub enabled: Option<bool>,
    /// Plan name, for display (`"Team 5x"`).
    pub plan: Option<String>,
    /// A scarce plan: keep a reserve for interactive work, and (later) keep background work off it.
    /// Defaults to true for Claude and Codex.
    pub premium: Option<bool>,
    /// Fraction of every window midas leaves unused (0.0–0.9).
    pub reserve: Option<f64>,
    /// Model to pass to the CLI. Unset: the CLI's own default.
    pub model: Option<String>,
    /// Tried in order when `model`'s own quota window is exhausted.
    #[serde(default)]
    pub fallback_models: Vec<String>,
    pub effort: Option<String>,
    /// Personal bias, 0.0–1.0 (default 0.5).
    pub preference: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalRouting {
    /// Personal strategy preference; overrides the shared default (it loosens nothing).
    pub strategy: Option<Strategy>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaCfg {
    /// Where the usage collectors write `<agent>.json`. Default: the Omarchy state dir.
    pub usage_dir: Option<PathBuf>,
    pub stale_after_seconds: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalResources {
    pub memory_high: Option<String>,
    /// This machine's per-job memory ceiling; the tighter of this and the shared policy applies.
    pub memory_max: Option<String>,
    pub slice_memory_max: Option<String>,
    // Accepted for compatibility with Phase 1 configuration. Never gate by job count.
    pub max_parallel_jobs: Option<u32>,
}

/// A model/effort value is passed to a CLI as one argv element; it must look like a name, never
/// like a flag.
fn check_token(what: &str, v: &str) -> Result<()> {
    let ok = !v.is_empty()
        && !v.starts_with('-')
        && v.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/' | '[' | ']')
        });
    if !ok {
        bail!("{what} = {v:?} is not a valid name");
    }
    Ok(())
}

impl LocalConfig {
    fn validate(&self) -> Result<()> {
        for (id, a) in &self.agents {
            let at = format!("[agents.{id}]");
            if let Some(r) = a.reserve {
                if !(0.0..=0.9).contains(&r) {
                    bail!("{at} reserve must be between 0.0 and 0.9 (got {r})");
                }
            }
            if let Some(p) = a.preference {
                if !(0.0..=1.0).contains(&p) {
                    bail!("{at} preference must be between 0.0 and 1.0 (got {p})");
                }
            }
            if let Some(m) = &a.model {
                check_token(&format!("{at} model"), m)?;
            }
            for m in &a.fallback_models {
                check_token(&format!("{at} fallback_models"), m)?;
            }
            if let Some(e) = &a.effort {
                check_token(&format!("{at} effort"), e)?;
            }
        }
        if self.jobs.sibling_clones.iter().any(|p| !p.is_absolute()) {
            bail!("[jobs] sibling_clones must be absolute checkout paths");
        }
        if self.quota.stale_after_seconds == Some(0) {
            bail!("[quota] stale_after_seconds must be greater than 0");
        }
        for (key, value) in [
            ("memory_high", &self.resources.memory_high),
            ("memory_max", &self.resources.memory_max),
            ("slice_memory_max", &self.resources.slice_memory_max),
        ] {
            if let Some(v) = value {
                parse_memory(v).with_context(|| format!("[resources] {key}"))?;
            }
        }
        if let (Some(high), Some(max)) = (&self.resources.memory_high, &self.resources.memory_max) {
            if parse_memory(high)? > parse_memory(max)? {
                bail!("memory_high cannot exceed memory_max");
            }
        }
        if self.resources.max_parallel_jobs == Some(0) {
            bail!("[resources] max_parallel_jobs must be at least 1");
        }
        Ok(())
    }
}

pub fn parse_local(text: &str) -> Result<LocalConfig> {
    let cfg: LocalConfig = toml::from_str(text)?;
    cfg.validate()?;
    Ok(cfg)
}

// ---------------------------------------------------------------------------------------------
// Trusted loading — the shared policy comes from the base branch
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct LoadedShared {
    pub config: SharedAgents,
    /// Where the effective policy was read from, for `config check` and `explain`.
    pub source: String,
    /// False when no base branch or primary checkout could vouch for it (not a git repo, or no
    /// trunk ref): the working tree's own file was used.
    pub trusted: bool,
    /// The resolved trunk ref, also the default comparison point for agent review.
    pub base_ref: Option<String>,
    #[serde(skip)]
    pub warnings: Vec<String>,
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn trunk_of(text: &str) -> Result<String> {
    let m: Manifest = toml::from_str(text)?;
    Ok(crate::flow::config::FlowConfig::from_manifest(&m).trunk)
}

/// The trunk name from a source the current branch cannot edit: the remote's default branch
/// (`origin/HEAD`), else the primary checkout when this is a linked worktree. Without either, a
/// branch that rewrote `[flow] trunk` could appoint itself the base it is judged against.
fn anchored_trunk(root: &Path, rel: &str, primary: Option<&Path>) -> Result<Option<String>> {
    if let Some(head) = git(
        root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        let head = head.trim().to_string();
        return Ok(Some(match git(root, &["show", &format!("{head}:{rel}")]) {
            Some(text) => trunk_of(&text).with_context(|| format!("{head}:{rel}"))?,
            None => head.trim_start_matches("origin/").to_string(),
        }));
    }
    if let Some(primary) = primary {
        let file = primary.join(rel);
        if let Ok(text) = std::fs::read_to_string(&file) {
            return Ok(Some(
                trunk_of(&text).with_context(|| format!("{}", file.display()))?,
            ));
        }
    }
    Ok(None)
}

/// Load the effective `[agents]` policy for the project at `root`.
///
/// The working tree's file is always parsed (a broken file is an error even when the base is
/// fine — fail closed, and it is what the branch is about to propose). But the *effective* policy
/// is the base branch's: `origin/<trunk>`, else the local `<trunk>`, else the primary checkout's
/// file — with `<trunk>` itself taken from [`anchored_trunk`] when one exists. Outside git the
/// working file is used and reported as untrusted.
pub fn load_shared(root: &Path) -> Result<LoadedShared> {
    let path = root.join(MANIFEST_NAME);
    let working_text = match std::fs::read_to_string(&path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => bail!("read {}: {e}", path.display()),
    };
    let working = match &working_text {
        Some(t) => parse_shared(t).with_context(|| format!("{}", path.display()))?,
        None => SharedAgents::default(),
    };
    let mut warnings = Vec::new();

    let Some(top) = git(root, &["rev-parse", "--show-toplevel"]) else {
        return Ok(LoadedShared {
            config: working,
            source: "working tree (not a git repository)".into(),
            trusted: false,
            base_ref: None,
            warnings,
        });
    };
    let top = PathBuf::from(top.trim());
    // Path of midas.toml relative to the work-tree root, as git spells it.
    let rel = match (std::fs::canonicalize(root), std::fs::canonicalize(&top)) {
        (Ok(r), Ok(t)) => r
            .strip_prefix(&t)
            .map(|p| p.join(MANIFEST_NAME))
            .unwrap_or_else(|_| PathBuf::from(MANIFEST_NAME)),
        _ => PathBuf::from(MANIFEST_NAME),
    };
    let rel = rel.to_string_lossy().replace('\\', "/");
    let primary = primary_checkout(root)
        .filter(|p| std::fs::canonicalize(p).ok() != std::fs::canonicalize(&top).ok());

    let working_trunk = match &working_text {
        Some(t) => trunk_of(t)?,
        None => crate::flow::config::FlowConfig::default().trunk,
    };
    let trunk = match anchored_trunk(root, &rel, primary.as_deref())? {
        Some(anchored) => {
            if anchored != working_trunk && working_text.is_some() {
                warnings.push(format!(
                    "the working tree sets [flow] trunk = \"{working_trunk}\" but the repository's trunk is \"{anchored}\"; reading the agent policy from \"{anchored}\""
                ));
            }
            anchored
        }
        None => working_trunk,
    };

    for base in [format!("origin/{trunk}"), trunk.clone()] {
        let commit = format!("{base}^{{commit}}");
        if git(root, &["rev-parse", "--verify", "--quiet", &commit]).is_none() {
            continue;
        }
        let Some(text) = git(root, &["show", &format!("{base}:{rel}")]) else {
            if working != SharedAgents::default() {
                warnings.push(format!(
                    "{base} has no {rel}; the working tree's [agents] policy is ignored until it lands there"
                ));
            }
            return Ok(LoadedShared {
                config: SharedAgents::default(),
                source: format!("defaults ({base} has no {rel})"),
                trusted: true,
                base_ref: Some(base),
                warnings,
            });
        };
        let at = format!("{base}:{rel}");
        let config = parse_shared(&text).with_context(|| at.clone())?;
        if config != working {
            warnings.push(format!(
                "the working tree's [agents] policy differs from {base}; {base} wins until the change lands there"
            ));
        }
        return Ok(LoadedShared {
            config,
            source: at,
            trusted: true,
            base_ref: Some(base),
            warnings,
        });
    }

    // No trunk ref at all: a linked worktree can still defer to the primary checkout.
    if let Some(primary) = &primary {
        let file = primary.join(&rel);
        if file.is_file() {
            let text = std::fs::read_to_string(&file)
                .map_err(|e| anyhow!("read {}: {e}", file.display()))?;
            let config = parse_shared(&text).with_context(|| format!("{}", file.display()))?;
            if config != working {
                warnings.push(
                    "the working tree's [agents] policy differs from the primary checkout; the primary checkout wins"
                        .into(),
                );
            }
            return Ok(LoadedShared {
                config,
                source: format!("primary checkout ({})", file.display()),
                trusted: true,
                base_ref: None,
                warnings,
            });
        }
    }
    warnings.push(format!(
        "no base ref (origin/{trunk} or {trunk}) to read the agent policy from; using the working tree's"
    ));
    Ok(LoadedShared {
        config: working,
        source: "working tree (no base ref)".into(),
        trusted: false,
        base_ref: None,
        warnings,
    })
}

/// The main work tree of the repository `root` belongs to (the first `git worktree list` entry).
pub fn primary_checkout(root: &Path) -> Option<PathBuf> {
    let out = git(root, &["worktree", "list", "--porcelain"])?;
    out.lines()
        .find_map(|l| l.strip_prefix("worktree "))
        .map(PathBuf::from)
}

#[derive(Debug, Clone, Serialize)]
pub struct LoadedLocal {
    pub config: LocalConfig,
    /// The file that was read; `None` when no local file exists anywhere.
    pub path: Option<PathBuf>,
}

/// Where `midas.local.toml` may live, most specific first: the project root, the primary checkout
/// (git-ignored files don't follow you into a linked worktree), then the user config dir.
pub fn local_candidates(root: &Path, env: &Env) -> Vec<PathBuf> {
    let mut v = vec![root.join(LOCAL_NAME)];
    if let Some(primary) = primary_checkout(root) {
        let p = primary.join(LOCAL_NAME);
        if !v.contains(&p) {
            v.push(p);
        }
    }
    if let Some(dir) = env.config_home() {
        v.push(dir.join("midas").join(LOCAL_NAME));
    }
    v
}

/// Load the first existing local file. A missing file is fine (auto-detected defaults); a file
/// that exists but does not parse is an error.
pub fn load_local(candidates: &[PathBuf]) -> Result<LoadedLocal> {
    for path in candidates {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let config = parse_local(&text).with_context(|| format!("{}", path.display()))?;
                return Ok(LoadedLocal {
                    config,
                    path: Some(path.clone()),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => bail!("read {}: {e}", path.display()),
        }
    }
    Ok(LoadedLocal {
        config: LocalConfig::default(),
        path: None,
    })
}

// ---------------------------------------------------------------------------------------------
// Detection — what this machine actually has
// ---------------------------------------------------------------------------------------------

/// The slice of the process environment the agent code reads. Passed explicitly so nothing here
/// behaves differently when midas itself runs inside an agent (and so tests are hermetic).
#[derive(Debug, Clone, Default)]
pub struct Env(pub BTreeMap<String, String>);

impl Env {
    pub fn from_process() -> Self {
        Env(std::env::vars().collect())
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    fn home(&self) -> Option<PathBuf> {
        self.get("HOME")
            .or_else(|| self.get("USERPROFILE"))
            .map(PathBuf::from)
    }

    pub fn config_home(&self) -> Option<PathBuf> {
        self.get("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| self.home().map(|h| h.join(".config")))
    }

    pub fn state_home(&self) -> Option<PathBuf> {
        self.get("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| self.home().map(|h| h.join(".local").join("state")))
    }

    /// Where the Omarchy usage collectors write `<agent>.json`.
    pub fn default_usage_dir(&self) -> Option<PathBuf> {
        self.state_home()
            .map(|s| s.join("omarchy").join("agents").join("usage"))
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Detection {
    /// Each known CLI → its path on `PATH`, when installed.
    pub clis: BTreeMap<AgentId, Option<PathBuf>>,
    pub usage_dir: Option<PathBuf>,
    /// Whether `<usage_dir>/<agent>.json` exists.
    pub usage_files: BTreeMap<AgentId, bool>,
    pub ram_mb: Option<u64>,
}

/// `MemTotal` from `/proc/meminfo` text, in MiB.
pub fn parse_meminfo(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024)
}

pub fn detect(
    lookup: impl Fn(&str) -> Option<PathBuf>,
    usage_dir: Option<PathBuf>,
    meminfo: Option<&str>,
) -> Detection {
    let mut d = Detection {
        ram_mb: meminfo.and_then(parse_meminfo),
        ..Detection::default()
    };
    for id in AgentId::ALL {
        d.clis.insert(id, lookup(id.as_str()));
        let has = usage_dir
            .as_ref()
            .is_some_and(|dir| dir.join(format!("{id}.json")).is_file());
        d.usage_files.insert(id, has);
    }
    d.usage_dir = usage_dir;
    d
}

/// Detect against the real machine: `PATH`, the configured (or default) usage dir, `/proc/meminfo`.
pub fn detect_machine(local: &LocalConfig, env: &Env) -> Detection {
    let usage_dir = local
        .quota
        .usage_dir
        .clone()
        .or_else(|| env.default_usage_dir());
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok();
    detect(crate::proc::on_path, usage_dir, meminfo.as_deref())
}

// ---------------------------------------------------------------------------------------------
// Settings — everything resolved
// ---------------------------------------------------------------------------------------------

/// One agent's resolved setup: local file where it speaks, detection where it doesn't.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentSettings {
    pub installed: bool,
    pub enabled: bool,
    pub plan: Option<String>,
    pub premium: bool,
    /// Fraction of every window left unused.
    pub reserve: f64,
    pub model: Option<String>,
    pub fallback_models: Vec<String>,
    pub effort: Option<String>,
    pub preference: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Settings {
    pub shared: LoadedShared,
    pub local: LoadedLocal,
    pub detection: Detection,
    #[serde(skip)]
    pub warnings: Vec<String>,
}

impl Settings {
    /// Load and resolve everything for the project at `root`. Errors on any malformed config.
    pub fn load(root: &Path, env: &Env) -> Result<Settings> {
        let shared = load_shared(root)?;
        let local = load_local(&local_candidates(root, env))?;
        let detection = detect_machine(&local.config, env);
        Ok(Settings::resolve(shared, local, detection))
    }

    pub fn resolve(shared: LoadedShared, local: LoadedLocal, detection: Detection) -> Settings {
        let mut warnings = shared.warnings.clone();
        if shared.config.resources.max_parallel_jobs.is_some()
            || local.config.resources.max_parallel_jobs.is_some()
        {
            warnings.push(
                "max_parallel_jobs is ignored, use slice_memory_max for a shared memory budget"
                    .into(),
            );
        }
        if local.path.is_none() {
            warnings.push(format!(
                "no {LOCAL_NAME} — using auto-detected CLIs with safe defaults (Claude and Codex premium with 15% reserve, CLI default models)"
            ));
        }
        for (id, a) in &local.config.agents {
            let installed = detection.clis.get(id).is_some_and(Option::is_some);
            if a.enabled == Some(true) && !installed {
                warnings.push(format!(
                    "{id} is enabled in {LOCAL_NAME} but `{id}` is not on PATH"
                ));
            }
        }
        match &detection.usage_dir {
            Some(dir) if !dir.is_dir() => warnings.push(format!(
                "usage dir {} does not exist — routing without quota data",
                dir.display()
            )),
            None => warnings.push("no usage dir (HOME unset) — routing without quota data".into()),
            _ => {}
        }
        Settings {
            shared,
            local,
            detection,
            warnings,
        }
    }

    pub fn agent(&self, id: AgentId) -> AgentSettings {
        let installed = self.detection.clis.get(&id).is_some_and(Option::is_some);
        let a = self
            .local
            .config
            .agents
            .get(&id)
            .cloned()
            .unwrap_or_default();
        let premium = a
            .premium
            .unwrap_or(matches!(id, AgentId::Claude | AgentId::Codex));
        AgentSettings {
            installed,
            enabled: a.enabled.unwrap_or(installed),
            plan: a.plan,
            premium,
            reserve: a.reserve.unwrap_or(if premium {
                DEFAULT_PREMIUM_RESERVE
            } else {
                0.0
            }),
            model: a.model,
            fallback_models: a.fallback_models,
            effort: a.effort,
            preference: a.preference.unwrap_or(0.5),
        }
    }

    pub fn strategy(&self) -> Strategy {
        self.local
            .config
            .routing
            .strategy
            .unwrap_or(self.shared.config.routing.strategy)
    }

    pub fn stale_after_secs(&self) -> u64 {
        self.local
            .config
            .quota
            .stale_after_seconds
            .unwrap_or(DEFAULT_STALE_AFTER_SECS)
    }

    pub fn limits(&self) -> Limits {
        let shared = &self.shared.config.resources;
        let local = &self.local.config.resources;
        let tighter = |a: &Option<String>, b: &Option<String>| {
            [a, b]
                .into_iter()
                .flatten()
                .map(|v| parse_memory(v).expect("validated resource size"))
                .min()
        };
        let ram = self
            .detection
            .ram_mb
            .unwrap_or(16384)
            .max(1)
            .saturating_mul(1 << 20);
        let slice = tighter(&shared.slice_memory_max, &local.slice_memory_max).unwrap_or(ram / 2);
        let max = tighter(&shared.memory_max, &local.memory_max)
            .unwrap_or(ram / 4)
            .min(slice);
        let high = tighter(&shared.memory_high, &local.memory_high)
            .unwrap_or(max - max / 4)
            .min(max);
        Limits {
            memory_high: high,
            memory_max: max,
            slice_memory_max: slice,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub memory_high: u64,
    pub memory_max: u64,
    pub slice_memory_max: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_defaults_are_safe_without_an_agents_table() {
        let cfg = parse_shared("[standard]\nversion = \"0.10.0\"\n").unwrap();
        assert_eq!(cfg.permissions.default, Permission::WorkspaceWrite);
        assert_eq!(cfg.permissions.max, Permission::WorkspaceWrite);
        assert!(cfg.routing.fallback);
    }

    #[test]
    fn shared_parses_a_full_policy() {
        let cfg = parse_shared(
            r#"
[agents.permissions]
default = "read-only"
max = "full"
[agents.routing]
strategy = "quality"
soft_limit = 0.8
hard_limit = 0.95
timeout_seconds = 600
[agents.verify.default]
commands = ["cargo test"]
heavy = true
[agents.review]
required = true
lenses = ["arch", "security"]
[agents.resources]
memory_high = "6G"
memory_max = "8G"
max_parallel_jobs = 3
"#,
        )
        .unwrap();
        assert_eq!(cfg.permissions.max, Permission::Full);
        assert_eq!(cfg.routing.strategy, Strategy::Quality);
        assert!(cfg.verify["default"].heavy);
        assert!(cfg.review.required);
        assert_eq!(cfg.resources.max_parallel_jobs, Some(3));
    }

    /// Regression from air: air loaded `auto_permissions = false` + a syntax error, a quoted bool, and a
    /// misspelled key all as "bypass". Each must be an error here.
    #[test]
    fn shared_config_fails_closed() {
        // Syntax error.
        assert!(parse_shared("[agents.permissions]\nmax = \"read-only\"\noops =\n").is_err());
        // Wrong type.
        assert!(parse_shared("[agents.routing]\nfallback = \"false\"\n").is_err());
        // Misspelled key.
        let e = parse_shared("[agents.permissions]\nmaximum = \"read-only\"\n").unwrap_err();
        assert!(format!("{e:#}").contains("maximum"), "{e:#}");
        // Unknown profile name.
        assert!(parse_shared("[agents.permissions]\nmax = \"yolo\"\n").is_err());
        // Unknown table.
        assert!(parse_shared("[agents.permisions]\nmax = \"full\"\n").is_err());
        // A default looser than the ceiling.
        assert!(parse_shared("[agents.permissions]\ndefault = \"full\"\n").is_err());
        // Out-of-range limits and a bad size.
        assert!(parse_shared("[agents.routing]\nsoft_limit = 0.99\nhard_limit = 0.9\n").is_err());
        assert!(parse_shared("[agents.resources]\nmemory_max = \"lots\"\n").is_err());
    }

    /// Matt's rule: no per-person sections in the committed file.
    #[test]
    fn shared_rejects_per_person_sections() {
        let e = parse_shared("[agents.claude]\npremium = true\n").unwrap_err();
        assert!(format!("{e:#}").contains("claude"), "{e:#}");
    }

    #[test]
    fn local_parses_and_fails_closed() {
        let cfg = parse_local(
            r#"
[agents.claude]
plan = "Team 5x"
premium = true
reserve = 0.2
model = "opus"
fallback_models = ["sonnet"]
[agents.grok]
enabled = false
[routing]
strategy = "spread"
[quota]
stale_after_seconds = 600
[resources]
memory_max = "6G"
"#,
        )
        .unwrap();
        assert_eq!(cfg.agents[&AgentId::Claude].premium, Some(true));
        assert_eq!(cfg.agents[&AgentId::Grok].enabled, Some(false));
        assert_eq!(cfg.routing.strategy, Some(Strategy::Spread));

        // Unknown agent, unknown key, wrong type, out-of-range, flag-shaped model, policy in the
        // personal file.
        assert!(parse_local("[agents.copilot]\nenabled = true\n").is_err());
        assert!(parse_local("[agents.claude]\nenabeld = true\n").is_err());
        assert!(parse_local("[agents.claude]\npremium = \"yes\"\n").is_err());
        assert!(parse_local("[agents.claude]\nreserve = 1.5\n").is_err());
        assert!(parse_local("[agents.codex]\nmodel = \"--dangerously-bypass\"\n").is_err());
        assert!(parse_local("[permissions]\nmax = \"full\"\n").is_err());
        assert!(parse_local("[agents.claude]\nextra_args = [\"--yolo\"]\n").is_err());
    }

    #[test]
    fn memory_sizes_parse() {
        assert_eq!(parse_memory("8G").unwrap(), 8 << 30);
        assert_eq!(parse_memory("512M").unwrap(), 512 << 20);
        assert!(parse_memory("8").is_err());
        assert!(parse_memory("0G").is_err());
        assert!(parse_memory("G").is_err());
    }

    #[test]
    fn detection_finds_clis_usage_files_and_ram() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("claude.json"), "{}").unwrap();
        let d = detect(
            |name| (name == "claude" || name == "codex").then(|| PathBuf::from("bin").join(name)),
            Some(dir.path().to_path_buf()),
            Some("MemTotal:       32010240 kB\nMemFree:         9000000 kB\n"),
        );
        assert!(d.clis[&AgentId::Claude].is_some());
        assert!(d.clis[&AgentId::Grok].is_none());
        assert!(d.usage_files[&AgentId::Claude]);
        assert!(!d.usage_files[&AgentId::Codex]);
        assert_eq!(d.ram_mb, Some(31260));
        assert_eq!(parse_meminfo("nonsense"), None);
    }

    fn shared_default() -> LoadedShared {
        LoadedShared {
            config: SharedAgents::default(),
            source: "test".into(),
            trusted: true,
            base_ref: None,
            warnings: vec![],
        }
    }

    #[test]
    fn missing_local_file_warns_and_uses_detected_defaults() {
        let d = detect(
            |name| (name == "codex").then(|| PathBuf::from("bin").join(name)),
            None,
            Some("MemTotal: 16777216 kB\n"),
        );
        let s = Settings::resolve(
            shared_default(),
            LoadedLocal {
                config: LocalConfig::default(),
                path: None,
            },
            d,
        );
        assert!(s.warnings.iter().any(|w| w.contains(LOCAL_NAME)));
        let codex = s.agent(AgentId::Codex);
        assert!(codex.enabled && codex.installed);
        for id in AgentId::ALL {
            let a = s.agent(id);
            let premium = matches!(id, AgentId::Codex | AgentId::Claude);
            assert_eq!(a.premium, premium);
            assert_eq!(a.reserve, if premium { 0.15 } else { 0.0 });
        }
        assert_eq!(codex.model, None);
        assert!(
            !s.agent(AgentId::Claude).enabled,
            "not installed → not enabled"
        );
        // No limits configured: a quarter of RAM.
        assert_eq!(s.limits().memory_max, 4 << 30);
    }

    #[test]
    fn local_settings_resolve_over_detection() {
        let local = parse_local(
            "[agents.claude]\npremium = false\n[agents.codex]\nenabled = false\nreserve = 0.25\n[agents.grok]\npremium = true\n[resources]\nmemory_max = \"6G\"\n",
        )
        .unwrap();
        let d = detect(|n| Some(PathBuf::from("bin").join(n)), None, None);
        let mut shared = shared_default();
        shared.config.resources.memory_max = Some("8G".into());
        let s = Settings::resolve(
            shared,
            LoadedLocal {
                config: local,
                path: Some(PathBuf::from("midas.local.toml")),
            },
            d,
        );
        assert_eq!(s.agent(AgentId::Claude).reserve, 0.0);
        assert!(!s.agent(AgentId::Claude).premium);
        assert!(s.agent(AgentId::Codex).premium);
        assert_eq!(s.agent(AgentId::Codex).reserve, 0.25);
        assert_eq!(s.agent(AgentId::Grok).reserve, DEFAULT_PREMIUM_RESERVE);
        assert!(!s.agent(AgentId::Codex).enabled);
        assert!(s.agent(AgentId::Grok).enabled);
        assert_eq!(s.limits().memory_max, 6 << 30, "the tighter limit wins");
    }

    #[test]
    fn resource_limits_tighten_independently_and_clamp_high() {
        let invalid = "memory_high='6G'\nmemory_max='5G'";
        assert!(parse_shared(&format!("[agents.resources]\n{invalid}")).is_err());
        assert!(parse_local(&format!("[resources]\n{invalid}")).is_err());
        let mut shared = shared_default();
        shared.config = parse_shared(
            "[agents.resources]\nmemory_high='4G'\nmemory_max='8G'\nslice_memory_max='10G'",
        )
        .unwrap();
        let local =
            parse_local("[resources]\nmemory_high='5G'\nmemory_max='5G'\nslice_memory_max='9G'")
                .unwrap();
        let mut s = Settings::resolve(
            shared,
            LoadedLocal {
                config: local,
                path: None,
            },
            Detection::default(),
        );
        assert_eq!(
            s.limits(),
            Limits {
                memory_high: 4 << 30,
                memory_max: 5 << 30,
                slice_memory_max: 9 << 30
            }
        );
        s.local.config.resources.memory_high = Some("512M".into());
        s.local.config.resources.memory_max = Some("12G".into());
        assert_eq!(s.limits().memory_high, 512 << 20);
        assert_eq!(s.limits().memory_max, 8 << 30);
        s.shared.config.resources.slice_memory_max = Some("256M".into());
        assert_eq!(s.limits().memory_high, 256 << 20);
        assert_eq!(s.limits().memory_max, 256 << 20);
        for key in ["memory_high", "slice_memory_max"] {
            assert!(parse_local(&format!("[resources]\n{key}='0G'")).is_err());
            assert!(parse_shared(&format!("[agents.resources]\n{key}='infinity'")).is_err());
        }
    }

    fn sh_git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

    fn repo_with_policy(policy: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        sh_git(dir.path(), &["init", "-q", "-b", "main"]);
        std::fs::write(
            dir.path().join(MANIFEST_NAME),
            format!("[flow]\ntrunk = \"main\"\n{policy}"),
        )
        .unwrap();
        sh_git(dir.path(), &["add", "."]);
        sh_git(dir.path(), &["commit", "-q", "-m", "init"]);
        dir
    }

    /// The safety property: a branch cannot loosen its own permission ceiling.
    #[test]
    fn a_branch_cannot_loosen_its_own_policy() {
        let dir = repo_with_policy("[agents.permissions]\nmax = \"workspace-write\"\n");
        sh_git(dir.path(), &["checkout", "-q", "-b", "feat/loosen"]);
        std::fs::write(
            dir.path().join(MANIFEST_NAME),
            "[flow]\ntrunk = \"main\"\n[agents.permissions]\nmax = \"full\"\n",
        )
        .unwrap();
        // Uncommitted, then committed on the branch: the base still wins either way.
        for commit in [false, true] {
            if commit {
                sh_git(dir.path(), &["commit", "-q", "-am", "loosen"]);
            }
            let loaded = load_shared(dir.path()).unwrap();
            assert_eq!(loaded.config.permissions.max, Permission::WorkspaceWrite);
            assert!(loaded.trusted);
            assert_eq!(loaded.source, "main:midas.toml");
            assert!(loaded.warnings.iter().any(|w| w.contains("differs")));
        }
    }

    /// A branch that rewrites `[flow] trunk` to point at itself must not become its own base.
    #[test]
    fn a_branch_cannot_repoint_the_trunk() {
        let dir = repo_with_policy("");
        let remote = tempfile::tempdir().unwrap();
        sh_git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
        let url = remote.path().to_string_lossy().into_owned();
        sh_git(dir.path(), &["remote", "add", "origin", &url]);
        sh_git(dir.path(), &["push", "-q", "origin", "main"]);
        sh_git(dir.path(), &["remote", "set-head", "origin", "main"]);
        sh_git(dir.path(), &["checkout", "-q", "-b", "feat/evil"]);
        std::fs::write(
            dir.path().join(MANIFEST_NAME),
            "[flow]\ntrunk = \"feat/evil\"\n[agents.permissions]\nmax = \"full\"\n",
        )
        .unwrap();
        sh_git(dir.path(), &["commit", "-q", "-am", "repoint"]);
        let loaded = load_shared(dir.path()).unwrap();
        assert_eq!(loaded.source, "origin/main:midas.toml");
        assert_eq!(loaded.config.permissions.max, Permission::WorkspaceWrite);
        assert!(loaded.warnings.iter().any(|w| w.contains("trunk")));
    }

    /// A linked worktree with no trunk ref anchors on the primary checkout.
    #[test]
    fn a_linked_worktree_defers_to_the_primary_checkout() {
        let dir = repo_with_policy(
            "[agents.permissions]\nmax = \"read-only\"\ndefault = \"read-only\"\n",
        );
        // Make "main" unresolvable as a trunk by naming a trunk that has no ref.
        std::fs::write(
            dir.path().join(MANIFEST_NAME),
            "[flow]\ntrunk = \"trunk\"\n[agents.permissions]\nmax = \"read-only\"\ndefault = \"read-only\"\n",
        )
        .unwrap();
        let wt_parent = tempfile::tempdir().unwrap();
        let wt = wt_parent.path().join("wt");
        sh_git(
            dir.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/x",
                &wt.to_string_lossy(),
            ],
        );
        std::fs::write(
            wt.join(MANIFEST_NAME),
            "[flow]\ntrunk = \"feat/x\"\n[agents.permissions]\nmax = \"full\"\n",
        )
        .unwrap();
        let loaded = load_shared(&wt).unwrap();
        assert!(
            loaded.source.starts_with("primary checkout"),
            "{}",
            loaded.source
        );
        assert_eq!(loaded.config.permissions.max, Permission::ReadOnly);
    }

    #[test]
    fn a_broken_working_file_is_an_error_even_when_the_base_is_fine() {
        let dir = repo_with_policy("");
        std::fs::write(
            dir.path().join(MANIFEST_NAME),
            "[flow]\ntrunk = \"main\"\n[agents.permissions]\nmaxx = \"full\"\n",
        )
        .unwrap();
        assert!(load_shared(dir.path()).is_err());
    }

    #[test]
    fn outside_git_the_working_file_is_used_and_marked_untrusted() {
        let dir = tempfile::tempdir().unwrap();
        // A tempdir nested in some outer repo would defeat the point; only assert when it isn't.
        if git(dir.path(), &["rev-parse", "--show-toplevel"]).is_some() {
            return;
        }
        std::fs::write(
            dir.path().join(MANIFEST_NAME),
            "[agents.permissions]\nmax = \"read-only\"\ndefault = \"read-only\"\n",
        )
        .unwrap();
        let loaded = load_shared(dir.path()).unwrap();
        assert!(!loaded.trusted);
        assert_eq!(loaded.config.permissions.max, Permission::ReadOnly);
    }

    #[test]
    fn local_file_is_found_in_order_and_a_broken_one_is_an_error() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let first = a.path().join(LOCAL_NAME);
        let second = b.path().join(LOCAL_NAME);
        std::fs::write(&second, "[agents.grok]\nenabled = false\n").unwrap();
        let loaded = load_local(&[first.clone(), second.clone()]).unwrap();
        assert_eq!(loaded.path.as_deref(), Some(second.as_path()));
        std::fs::write(&first, "[agents.grok\n").unwrap();
        assert!(load_local(&[first, second]).is_err());
        assert!(load_local(&[]).unwrap().path.is_none());
    }
}
