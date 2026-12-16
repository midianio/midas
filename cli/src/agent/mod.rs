//! `midas agent` — route coding prompts across the agent CLIs a person subscribes to (claude,
//! codex, grok, agy), with quota-aware scoring, harness-enforced permission profiles, and a
//! fallback that never repeats side effects. The successor to the standalone `air` router.
//!
//! - [`config`] — the committed `[agents]` policy (read from the base branch) + the git-ignored
//!   `midas.local.toml` (each person's CLIs and plans). Both parse fail-closed.
//! - [`quota`] — usage windows from the Omarchy collectors' state files.
//! - [`classify`] / [`route`] — task classification and the scoring engine.
//! - [`adapter`] — each CLI's real flags for a permission profile.
//! - [`exec`] — process-group execution, timeout teardown, and the fallback decision.
//! - [`council`] / [`skills`] — read-only reviewers, parallel panels and saved reports.

pub mod adapter;
pub mod classify;
pub mod config;
pub mod council;
pub mod exec;
pub mod quota;
pub mod resources;
pub mod route;
pub mod skills;
pub mod usage;

use serde::{Deserialize, Serialize};

/// The agent CLIs midas knows how to drive. The variant order is the deterministic tie-break.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum AgentId {
    Claude,
    Codex,
    Grok,
    Agy,
}

impl AgentId {
    pub const ALL: [AgentId; 4] = [AgentId::Claude, AgentId::Codex, AgentId::Grok, AgentId::Agy];

    /// The id used in config keys, usage file names, and `--agent`; also the binary name.
    pub fn as_str(self) -> &'static str {
        match self {
            AgentId::Claude => "claude",
            AgentId::Codex => "codex",
            AgentId::Grok => "grok",
            AgentId::Agy => "agy",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            AgentId::Claude => "Claude",
            AgentId::Codex => "Codex",
            AgentId::Grok => "Grok",
            AgentId::Agy => "Gemini (agy)",
        }
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What an agent may touch. Ordered: a profile is "looser" than the ones before it, so a policy
/// ceiling is a plain comparison. Enforced by each CLI's own sandbox/permission flags
/// ([`adapter`]), never by prompt text.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum Permission {
    /// Read and inspect only. Reviews and councils always run here.
    ReadOnly,
    /// Edit files inside the working directory; no unsandboxed access.
    WorkspaceWrite,
    /// No sandbox, no approvals. Must be allowed by the base branch's policy and confirmed.
    Full,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Permission::ReadOnly => "read-only",
            Permission::WorkspaceWrite => "workspace-write",
            Permission::Full => "full",
        }
    }
}

impl std::fmt::Display for Permission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How task fit, quota headroom, and personal preference are weighted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Strategy {
    /// Balance task fit against quota headroom (default).
    Hybrid,
    /// Favor whichever plan has the most headroom.
    Quota,
    /// Favor the best model for the task.
    Quality,
    /// Spread load across plans, away from today's heaviest.
    Spread,
}

impl Strategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Strategy::Hybrid => "hybrid",
            Strategy::Quota => "quota",
            Strategy::Quality => "quality",
            Strategy::Spread => "spread",
        }
    }

    /// `(task, quota, preference)` maxima; they sum to 100.
    pub fn weights(self) -> (f64, f64, f64) {
        match self {
            Strategy::Hybrid => (45.0, 40.0, 15.0),
            Strategy::Quota => (12.0, 78.0, 10.0),
            Strategy::Quality => (74.0, 16.0, 10.0),
            Strategy::Spread => (20.0, 70.0, 10.0),
        }
    }
}
