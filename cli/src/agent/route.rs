//! The scoring engine: task fit + quota headroom + pacing + preference, per agent, fully
//! explained. Pure — it takes settings, usage and a clock, and decides; it launches nothing.
//!
//! Ported from `air`. Differences that matter:
//!
//! - An agent that is disabled, not installed, or excluded is **never** selected — including by
//!   the all-exhausted recovery path, which only chooses among agents that were otherwise usable.
//! - A model-scoped quota window blocks that model (and midas moves to the next configured
//!   model), not the whole CLI.
//! - Stale usage data is penalized and earns no "use it before it resets" bonus.
//! - A plan's `reserve` lowers its cutoff, so a premium plan keeps headroom for interactive work.

use super::classify::Classification;
use super::config::AgentSettings;
use super::quota::{human_duration, Usage, Window};
use super::{AgentId, Permission, Strategy};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone)]
pub struct Candidate {
    pub settings: AgentSettings,
    pub usage: Usage,
}

#[derive(Debug, Clone)]
pub struct Request {
    pub permission: Permission,
    pub classification: Classification,
    /// Explicit human decisions for this category only.
    pub outcomes: BTreeMap<AgentId, Outcomes>,
    pub strategy: Strategy,
    pub soft_limit: f64,
    pub hard_limit: f64,
    /// `--agent`: skip scoring and use this one (it must still be installed and enabled).
    pub forced: Option<AgentId>,
    /// `--model`: only meaningful with `forced`; never carried to another provider.
    pub model_override: Option<String>,
    /// Agent → why it is excluded from this run.
    pub excluded: BTreeMap<AgentId, String>,
    /// Unix seconds.
    pub now: i64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Outcomes {
    pub accepted: u64,
    pub decided: u64,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Affinity {
    pub prior: f64,
    pub observed: Option<f64>,
    pub pooled: Option<f64>,
    pub samples: u64,
    pub weight: f64,
    pub effective: f64,
}

impl Outcomes {
    fn rate(self) -> Option<f64> {
        (self.decided > 0).then(|| self.accepted as f64 / self.decided as f64)
    }

    fn blend(self, prior: f64, pooled: Option<f64>) -> Affinity {
        let observed = self.rate();
        // Compare like with like. A sole sampled writer is exactly at the pool rate.
        // Ten decisions give half the maximum influence, with no threshold jump.
        let n = self.decided as f64;
        let weight = 0.25 * n / (n + 10.0);
        let delta = observed.zip(pooled).map_or(0.0, |(rate, pool)| rate - pool);
        Affinity {
            prior,
            observed,
            pooled,
            samples: self.decided,
            weight,
            effective: (prior + weight * delta).clamp(0.0, 1.0),
        }
    }
}

/// Why an agent cannot be picked at all. `Exhausted` is the only state recovery may override.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Blocked {
    UnsupportedPermission,
    Excluded,
    Disabled,
    NotInstalled,
    Exhausted,
}

#[derive(Debug, Clone, Serialize)]
pub struct Score {
    pub affinity: Affinity,
    pub agent: AgentId,
    pub eligible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<Blocked>,
    /// The model this agent would run (None: the CLI's default).
    pub model: Option<String>,
    pub total: f64,
    pub task: f64,
    pub quota: f64,
    pub pacing: f64,
    pub preference: f64,
    pub penalty: f64,
    pub reasons: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Decision {
    pub selected: AgentId,
    pub model: Option<String>,
    pub strategy: Strategy,
    pub forced: bool,
    /// Every usable agent was over its limit; this is the least-bad one, not a healthy pick.
    pub recovery: bool,
    /// The selected agent, then the other eligible agents by rank.
    pub fallback_order: Vec<AgentId>,
    pub classification: Classification,
    pub ranking: Vec<Score>,
}

impl Decision {
    pub fn score(&self, agent: AgentId) -> Option<&Score> {
        self.ranking.iter().find(|s| s.agent == agent)
    }
}

fn pct(x: f64) -> i64 {
    (x * 100.0).round() as i64
}

/// Burn-rate pacing over windows with a known length and reset, paced against the plan's
/// effective ceiling (hard_limit.min(1.0 - reserve)) rather than 100%: positive when behind
/// the target curve toward ceiling, negative when burning ahead of pace or already at/past the
/// reserve ceiling.
fn pacing_delta(windows: &[&Window], now: i64, ceiling: f64) -> (f64, Vec<String>) {
    let cap = ceiling.max(0.01);
    let mut deltas = Vec::new();
    let mut notes = Vec::new();
    for w in windows {
        let (Some(dur), Some(rem)) = (w.duration_secs, w.secs_until_reset(now)) else {
            continue;
        };
        if rem == 0 || dur == 0 {
            continue;
        }
        let (dur, rem) = (dur as f64, rem as f64);
        let elapsed = (1.0 - rem / dur).clamp(0.05, 1.0);
        let used = w.used_at(now);
        let target = elapsed * cap;
        let usable_left = (cap - used).max(0.0);
        let mut weight = 1.0;
        if dur >= 5.0 * 86_400.0 && rem < 86_400.0 && used < cap * 0.75 {
            weight = 1.35;
            notes.push(format!(
                "{} resets in {} with {}% usable left",
                w.label,
                human_duration(rem as i64),
                pct(usable_left)
            ));
        } else if used >= cap * 0.75 && rem > 0.5 * dur {
            notes.push(format!(
                "{} burning fast ({}% used of {}% ceiling)",
                w.label,
                pct(used),
                pct(cap)
            ));
        }
        deltas.push((((target - used) / cap) * weight).clamp(-1.0, 1.0));
    }
    if deltas.is_empty() {
        (0.0, notes)
    } else {
        (deltas.iter().sum::<f64>() / deltas.len() as f64, notes)
    }
}

fn blocked_score(affinity: Affinity, agent: AgentId, blocked: Blocked, why: String) -> Score {
    Score {
        affinity,
        agent,
        eligible: false,
        blocked: Some(blocked),
        model: None,
        total: -100.0,
        task: 0.0,
        quota: 0.0,
        pacing: 0.0,
        preference: 0.0,
        penalty: 100.0,
        reasons: Vec::new(),
        warnings: vec![why],
    }
}

fn score_agent(
    agent: AgentId,
    c: &Candidate,
    req: &Request,
    max_today_tokens: u64,
    pooled: Option<f64>,
) -> Score {
    let prior = req
        .classification
        .affinities
        .get(&agent)
        .copied()
        .unwrap_or(0.7);
    let affinity = req
        .outcomes
        .get(&agent)
        .copied()
        .unwrap_or_default()
        .blend(prior, pooled);
    if agent == AgentId::Agy && req.permission == Permission::ReadOnly {
        return blocked_score(
            affinity,
            agent,
            Blocked::UnsupportedPermission,
            super::adapter::AGY_READ_ONLY.into(),
        );
    }
    if let Some(why) = req.excluded.get(&agent) {
        return blocked_score(affinity, agent, Blocked::Excluded, why.clone());
    }
    if !c.settings.installed {
        return blocked_score(
            affinity,
            agent,
            Blocked::NotInstalled,
            format!("`{agent}` is not on PATH"),
        );
    }
    if !c.settings.enabled {
        return blocked_score(
            affinity,
            agent,
            Blocked::Disabled,
            "disabled in midas.local.toml".into(),
        );
    }

    let (task_max, quota_max, pref_max) = req.strategy.weights();
    let now = req.now;
    let usage = &c.usage;
    let mut reasons = Vec::new();
    let mut warnings = Vec::new();
    let mut penalty = 0.0;

    // The reserve lowers this plan's cutoff; the soft ramp always ends at the cutoff.
    let hard = req.hard_limit.min(1.0 - c.settings.reserve);
    let soft = req.soft_limit.min(hard - 0.05).max(0.0);

    // --- which model: the first configured one whose own window is not exhausted ---
    let mut models: Vec<String> = match (&req.model_override, req.forced == Some(agent)) {
        (Some(m), true) => vec![m.clone()],
        _ => c
            .settings
            .model
            .iter()
            .chain(&c.settings.fallback_models)
            .cloned()
            .collect(),
    };
    models.dedup();
    let model_blocked = |m: &str| {
        usage
            .windows
            .iter()
            .filter(|w| w.scope != super::quota::Scope::Plan && w.applies_to(Some(m)))
            .find(|w| w.used_at(now) >= hard)
    };
    let mut exhausted = false;
    let model: Option<String> = if models.is_empty() {
        for w in &usage.windows {
            if w.scope != super::quota::Scope::Plan && w.used_at(now) >= hard {
                warnings.push(format!(
                    "{} is at {}% — a run on that model may be refused; set `model` in midas.local.toml",
                    w.label,
                    pct(w.used_at(now))
                ));
            }
        }
        None
    } else {
        match models.iter().find(|m| model_blocked(m).is_none()) {
            Some(m) => {
                if m != &models[0] {
                    let w = model_blocked(&models[0]).map(|w| w.label.clone());
                    reasons.push(format!(
                        "using {m}: {} is exhausted",
                        w.unwrap_or_else(|| models[0].clone())
                    ));
                }
                Some(m.clone())
            }
            None => {
                exhausted = true;
                penalty += 60.0;
                warnings.push(format!(
                    "every configured model is over its limit ({})",
                    models.join(", ")
                ));
                Some(models[0].clone())
            }
        }
    };

    // --- task fit ---
    let task = affinity.effective * task_max;
    reasons.push(format!(
        "task fit {}% ({})",
        pct(affinity.effective),
        req.classification.task.as_str()
    ));

    // --- quota headroom + pacing ---
    let windows: Vec<&Window> = usage
        .windows
        .iter()
        .filter(|w| w.applies_to(model.as_deref()))
        .collect();
    let token_share =
        (max_today_tokens > 0).then(|| usage.today_tokens as f64 / max_today_tokens as f64);
    let spread = req.strategy == Strategy::Spread;
    let mut pacing = 0.0;
    let quota = if windows.is_empty() {
        reasons.push(match &usage.note {
            Some(n) => format!("limits unknown ({n})"),
            None => "limits unknown".into(),
        });
        let mut base = quota_max * 0.62;
        if let Some(share) = token_share.filter(|_| usage.today_tokens > 0) {
            base += (0.5 - share) * quota_max * if spread { 0.28 } else { 0.12 };
        }
        base.clamp(0.0, quota_max)
    } else {
        let used: Vec<f64> = windows.iter().map(|w| w.used_at(now)).collect();
        let peak = used.iter().copied().fold(0.0, f64::max);
        let mean = used.iter().sum::<f64>() / used.len() as f64;
        // The bottleneck window dominates, measured against this plan's usable ceiling (1 - reserve).
        let cap = hard.max(0.01);
        let weighted_used = 0.70 * peak + 0.30 * mean;
        let headroom = ((cap - weighted_used) / cap).clamp(0.0, 1.0);
        if c.settings.reserve > 0.0 {
            reasons.push(format!(
                "headroom {}% usable (peak {}%, {}% reserve)",
                pct((cap - peak).max(0.0)),
                pct(peak),
                pct(c.settings.reserve)
            ));
        } else {
            reasons.push(format!(
                "headroom {}% (peak {}%)",
                pct(1.0 - peak),
                pct(peak)
            ));
        }

        if usage.stale {
            // Old numbers can only cost points; they never earn a use-it-or-lose-it bonus.
            penalty += 6.0;
            warnings.push(match usage.age_secs {
                Some(age) => format!("usage data is stale ({} old)", human_duration(age)),
                None => "usage data is stale".into(),
            });
        } else {
            let (delta, notes) = pacing_delta(&windows, now, hard);
            pacing = delta * quota_max * if spread { 0.28 } else { 0.22 };
            reasons.extend(notes);
        }
        if let Some(share) = token_share.filter(|_| spread) {
            pacing += (0.5 - share) * 8.0;
        }

        if peak >= hard {
            if !exhausted {
                penalty += 60.0;
            }
            exhausted = true;
            warnings.push(if c.settings.reserve > 0.0 && peak < req.hard_limit {
                format!(
                    "inside the {}% reserve ({}% used)",
                    pct(c.settings.reserve),
                    pct(peak)
                )
            } else {
                format!("at/over limit ({}%)", pct(peak))
            });
        } else if peak >= soft {
            let span = (hard - soft).max(0.01);
            penalty += 10.0 + 28.0 * ((peak - soft) / span);
            warnings.push(format!("near limit ({}%)", pct(peak)));
        }
        headroom * quota_max
    };

    if usage.retry_advised {
        penalty += 3.0;
        warnings.push("collector advised retry".into());
    }
    if usage.auth_issue() {
        penalty += 32.0;
        warnings.push(if usage.status_text.is_empty() {
            "needs authentication".into()
        } else {
            usage.status_text.clone()
        });
    } else if usage.found && !usage.ready && usage.windows.is_empty() {
        penalty += 15.0;
        warnings.push("no active session or usage history".into());
    }

    let preference = c.settings.preference * pref_max;
    if c.settings.premium {
        reasons.push("premium plan".into());
    }

    Score {
        affinity,
        agent,
        eligible: !exhausted,
        blocked: exhausted.then_some(Blocked::Exhausted),
        model,
        total: task + quota + pacing + preference - penalty,
        task,
        quota,
        pacing,
        preference,
        penalty,
        reasons,
        warnings,
    }
}

/// Councils use this ranking directly. They may never force or recover a blocked agent.
pub fn rank(candidates: &BTreeMap<AgentId, Candidate>, req: &Request) -> Vec<Score> {
    let max_today_tokens = candidates
        .values()
        .map(|c| c.usage.today_tokens)
        .max()
        .unwrap_or(0);
    let mut pool = Outcomes::default();
    for sample in req.outcomes.values() {
        pool.accepted += sample.accepted;
        pool.decided += sample.decided;
    }
    let pooled = pool.rate();
    let mut ranking: Vec<Score> = candidates
        .iter()
        .map(|(id, c)| score_agent(*id, c, req, max_today_tokens, pooled))
        .collect();
    // Eligible first, then best score; the id order breaks ties deterministically.
    ranking.sort_by(|a, b| {
        b.eligible
            .cmp(&a.eligible)
            .then(b.total.total_cmp(&a.total))
            .then(a.agent.cmp(&b.agent))
    });

    ranking
}

/// Score every candidate and pick one. `Err` carries a message for the user (no usable agent, or
/// a forced agent that cannot run).
pub fn route(candidates: &BTreeMap<AgentId, Candidate>, req: &Request) -> Result<Decision, String> {
    let ranking = rank(candidates, req);
    let decision = |selected: &Score, forced, recovery, fallback_order| Decision {
        selected: selected.agent,
        model: selected.model.clone(),
        strategy: req.strategy,
        forced,
        recovery,
        fallback_order,
        classification: req.classification.clone(),
        ranking: ranking.clone(),
    };

    if let Some(forced) = req.forced {
        let score = ranking
            .iter()
            .find(|s| s.agent == forced)
            .ok_or_else(|| format!("agent {forced} is not available"))?;
        return match score.blocked {
            Some(Blocked::UnsupportedPermission | Blocked::Excluded) => {
                Err(format!("--agent {forced}: {}", score.warnings.join("; ")))
            }
            Some(Blocked::NotInstalled) => {
                Err(format!("--agent {forced}: `{forced}` is not on PATH"))
            }
            Some(Blocked::Disabled) => Err(format!(
                "--agent {forced}: it is disabled in midas.local.toml"
            )),
            None | Some(Blocked::Exhausted) => Ok(decision(score, true, false, vec![forced])),
        };
    }

    if let Some(first) = ranking.iter().find(|s| s.eligible) {
        let order = ranking
            .iter()
            .filter(|s| s.eligible)
            .map(|s| s.agent)
            .collect();
        return Ok(decision(first, false, false, order));
    }

    // Recovery: everything usable is over its limit. Choose among those only — never an agent
    // that is disabled, uninstalled or excluded — the one with the lowest peak, then the soonest
    // reset. No fallback chain: cascading through exhausted plans helps nobody.
    let key = |s: &Score| {
        let u = &candidates[&s.agent].usage;
        let peak = u.peak(s.model.as_deref(), req.now).unwrap_or(1.0);
        let soonest = u
            .windows
            .iter()
            .filter_map(|w| w.secs_until_reset(req.now))
            .min()
            .unwrap_or(i64::MAX);
        (peak, soonest)
    };
    let pick = ranking
        .iter()
        .filter(|s| s.blocked == Some(Blocked::Exhausted))
        .min_by(|a, b| {
            let (ka, kb) = (key(a), key(b));
            ka.0.total_cmp(&kb.0)
                .then(ka.1.cmp(&kb.1))
                .then(a.agent.cmp(&b.agent))
        })
        .ok_or_else(|| {
            let why: Vec<String> = ranking
                .iter()
                .map(|s| format!("{}: {}", s.agent, s.warnings.join("; ")))
                .collect();
            format!("no usable agent ({})", why.join(" · "))
        })?;
    Ok(decision(pick, false, true, vec![pick.agent]))
}

#[cfg(test)]
mod tests {
    use super::super::classify::classify;
    use super::super::quota::{window_duration_secs, window_scope};
    use super::*;

    const NOW: i64 = 1_797_375_400;
    const DAY: i64 = 86_400;

    fn settings() -> AgentSettings {
        AgentSettings {
            installed: true,
            enabled: true,
            plan: None,
            premium: false,
            reserve: 0.0,
            model: None,
            fallback_models: vec![],
            effort: None,
            preference: 0.5,
        }
    }

    fn window(label: &str, used: f64, resets_in: i64) -> Window {
        Window {
            label: label.into(),
            used,
            resets_at: Some(NOW + resets_in),
            duration_secs: window_duration_secs(label),
            scope: window_scope(label),
        }
    }

    fn usage(agent: AgentId, windows: Vec<Window>) -> Usage {
        Usage {
            agent,
            found: true,
            ready: true,
            plan: String::new(),
            status_text: String::new(),
            windows,
            age_secs: Some(30),
            stale: false,
            retry_advised: false,
            complete_limits: true,
            today_tokens: 0,
            note: None,
        }
    }

    fn weekly(agent: AgentId, used: f64) -> Candidate {
        Candidate {
            settings: settings(),
            usage: usage(agent, vec![window("Weekly (7-day)", used, 4 * DAY)]),
        }
    }

    fn request(prompt: &str) -> Request {
        Request {
            permission: Permission::WorkspaceWrite,
            classification: classify(prompt, ""),
            outcomes: BTreeMap::new(),
            strategy: Strategy::Hybrid,
            soft_limit: 0.85,
            hard_limit: 0.98,
            forced: None,
            model_override: None,
            excluded: BTreeMap::new(),
            now: NOW,
        }
    }

    fn all(used: [f64; 4]) -> BTreeMap<AgentId, Candidate> {
        AgentId::ALL
            .into_iter()
            .zip(used)
            .map(|(id, u)| (id, weekly(id, u)))
            .collect()
    }

    #[test]
    fn task_fit_decides_when_quota_is_even() {
        let c = all([0.1, 0.1, 0.1, 0.1]);
        let d = route(
            &c,
            &request("refactor the parser module and debug the deadlock"),
        )
        .unwrap();
        assert_eq!(d.selected, AgentId::Claude);
        assert_eq!(d.fallback_order.len(), 4);
        assert_eq!(d.fallback_order[0], AgentId::Claude);
        assert!(!d.recovery && !d.forced);
    }

    #[test]
    fn strategies_trade_fit_against_headroom() {
        // Claude fits best but has used the most; grok fits worst but is empty.
        let c = all([0.60, 0.50, 0.0, 0.50]);
        let mut req = request("refactor the parser module and debug the deadlock");
        req.strategy = Strategy::Quality;
        assert_eq!(route(&c, &req).unwrap().selected, AgentId::Claude);
        req.strategy = Strategy::Quota;
        assert_eq!(route(&c, &req).unwrap().selected, AgentId::Grok);
    }

    /// Regression from air: Session 2%, Weekly 0%, "Fable Weekly" 99% made the whole Claude CLI
    /// ineligible.
    #[test]
    fn a_model_window_blocks_the_model_not_the_cli() {
        let claude_windows = || {
            vec![
                window("Session (5-hour)", 0.02, 3 * 3600),
                window("Weekly (7-day)", 0.0, 6 * DAY),
                window("Fable Weekly", 0.99, 6 * DAY),
            ]
        };
        let build = |model: Option<&str>, fallbacks: &[&str]| {
            let mut s = settings();
            s.model = model.map(str::to_string);
            s.fallback_models = fallbacks.iter().map(|m| m.to_string()).collect();
            BTreeMap::from([(
                AgentId::Claude,
                Candidate {
                    settings: s,
                    usage: usage(AgentId::Claude, claude_windows()),
                },
            )])
        };
        let req = request("refactor the parser");

        // No model configured: the CLI stays eligible, with a warning about the model window.
        let d = route(&build(None, &[]), &req).unwrap();
        assert!(!d.recovery);
        let s = d.score(AgentId::Claude).unwrap();
        assert!(s.eligible);
        assert!(s.warnings.iter().any(|w| w.contains("Fable Weekly")));
        assert!(
            s.reasons.iter().any(|r| r.contains("peak 2%")),
            "{:?}",
            s.reasons
        );

        // Another model: unaffected.
        let d = route(&build(Some("opus"), &[]), &req).unwrap();
        assert!(d.score(AgentId::Claude).unwrap().eligible);
        assert_eq!(d.model.as_deref(), Some("opus"));

        // The exhausted model with a fallback: midas moves to the fallback model.
        let d = route(&build(Some("fable"), &["opus"]), &req).unwrap();
        assert!(!d.recovery);
        assert_eq!(d.model.as_deref(), Some("opus"));

        // Only the exhausted model: that is a real block.
        let d = route(&build(Some("fable"), &[]), &req).unwrap();
        assert!(d.recovery);
        assert_eq!(
            d.score(AgentId::Claude).unwrap().blocked,
            Some(Blocked::Exhausted)
        );
    }

    /// Regression from air: claude/codex/agy at 100% and grok *disabled* at 20% selected grok.
    #[test]
    fn recovery_never_selects_a_disabled_agent() {
        let mut c = all([1.0, 1.0, 0.20, 1.0]);
        c.get_mut(&AgentId::Grok).unwrap().settings.enabled = false;
        c.get_mut(&AgentId::Codex).unwrap().usage.windows[0].used = 0.99;
        let d = route(&c, &request("hello")).unwrap();
        assert!(d.recovery);
        assert_ne!(d.selected, AgentId::Grok);
        assert_eq!(
            d.selected,
            AgentId::Codex,
            "lowest peak among the usable ones"
        );
        assert_eq!(
            d.fallback_order,
            vec![AgentId::Codex],
            "no cascade in recovery"
        );
    }

    #[test]
    fn recovery_skips_uninstalled_and_excluded_agents_too() {
        let mut c = all([1.0, 0.1, 0.1, 1.0]);
        c.get_mut(&AgentId::Codex).unwrap().settings.installed = false;
        let mut req = request("hello");
        req.excluded
            .insert(AgentId::Grok, "excluded via --exclude".into());
        let d = route(&c, &req).unwrap();
        assert!(d.recovery);
        assert!(matches!(d.selected, AgentId::Claude | AgentId::Agy));
    }

    #[test]
    fn nothing_usable_is_an_error_not_a_guess() {
        let mut c = all([0.1, 0.1, 0.1, 0.1]);
        for cand in c.values_mut() {
            cand.settings.enabled = false;
        }
        let e = route(&c, &request("hello")).unwrap_err();
        assert!(e.contains("no usable agent"), "{e}");
    }

    #[test]
    fn a_forced_agent_must_be_installed_and_enabled() {
        let mut c = all([0.1, 0.1, 0.1, 0.1]);
        c.get_mut(&AgentId::Grok).unwrap().settings.enabled = false;
        c.get_mut(&AgentId::Agy).unwrap().settings.installed = false;
        let mut req = request("hello");
        req.forced = Some(AgentId::Grok);
        assert!(route(&c, &req).unwrap_err().contains("disabled"));
        req.forced = Some(AgentId::Agy);
        assert!(route(&c, &req).unwrap_err().contains("PATH"));
        // Forcing an exhausted agent is allowed, and never falls back to another provider.
        c.get_mut(&AgentId::Codex).unwrap().usage.windows[0].used = 1.0;
        req.forced = Some(AgentId::Codex);
        req.model_override = Some("gpt-6.3-astra".into());
        let d = route(&c, &req).unwrap();
        assert!(d.forced);
        assert_eq!(d.fallback_order, vec![AgentId::Codex]);
        assert_eq!(d.model.as_deref(), Some("gpt-6.3-astra"));
        // The override belongs to the forced agent only.
        assert_eq!(d.score(AgentId::Claude).unwrap().model, None);
        req.excluded.insert(AgentId::Codex, "excluded".into());
        assert!(route(&c, &req).unwrap_err().contains("excluded"));
    }

    /// Regression from air: stale data must cost, and must not earn a pacing bonus.
    #[test]
    fn stale_usage_is_penalized_and_earns_no_pacing_bonus() {
        // A weekly window about to reset with most of it unused: a strong bonus when fresh.
        let cand = |stale: bool| {
            let mut u = usage(AgentId::Claude, vec![window("Weekly (7-day)", 0.10, 3600)]);
            u.stale = stale;
            u.age_secs = Some(if stale { 7200 } else { 30 });
            BTreeMap::from([(
                AgentId::Claude,
                Candidate {
                    settings: settings(),
                    usage: u,
                },
            )])
        };
        let req = request("hello");
        let fresh = route(&cand(false), &req).unwrap();
        let stale = route(&cand(true), &req).unwrap();
        let (f, s) = (
            fresh.score(AgentId::Claude).unwrap(),
            stale.score(AgentId::Claude).unwrap(),
        );
        assert!(f.pacing > 0.0);
        assert!(f.reasons.iter().any(|r| r.contains("resets in")));
        assert_eq!(s.pacing, 0.0);
        assert!(s.penalty >= 6.0);
        assert!(s.warnings.iter().any(|w| w.contains("stale")));
        assert!(s.total < f.total);
    }

    #[test]
    fn a_premium_reserve_takes_the_plan_out_early() {
        let mut c = all([0.88, 0.5, 0.5, 0.5]);
        let claude = c.get_mut(&AgentId::Claude).unwrap();
        claude.settings.premium = true;
        claude.settings.reserve = 0.15;
        let d = route(&c, &request("refactor the parser and debug the deadlock")).unwrap();
        let s = d.score(AgentId::Claude).unwrap();
        assert!(!s.eligible);
        assert!(
            s.warnings.iter().any(|w| w.contains("reserve")),
            "{:?}",
            s.warnings
        );
        assert_ne!(d.selected, AgentId::Claude);
        assert!(!d.fallback_order.contains(&AgentId::Claude));
    }

    #[test]
    fn missing_usage_scores_neutrally_and_auth_problems_cost() {
        let mut c = all([0.1, 0.1, 0.1, 0.1]);
        c.get_mut(&AgentId::Codex).unwrap().usage = Usage::missing(AgentId::Codex, "no usage file");
        let grok = &mut c.get_mut(&AgentId::Grok).unwrap().usage;
        grok.windows.clear();
        grok.status_text = "Not signed in".into();
        let d = route(&c, &request("hello")).unwrap();
        let codex = d.score(AgentId::Codex).unwrap();
        assert!(codex.eligible);
        assert!(codex.reasons.iter().any(|r| r.contains("limits unknown")));
        let grok = d.score(AgentId::Grok).unwrap();
        assert!(grok.penalty >= 32.0);
        assert_eq!(d.ranking.last().unwrap().agent, AgentId::Grok);
    }

    #[test]
    fn near_limit_ramps_a_penalty_and_ranking_is_deterministic() {
        let c = all([0.90, 0.90, 0.90, 0.90]);
        let d = route(&c, &request("hello")).unwrap();
        assert!(d.ranking.iter().all(|s| s.penalty > 10.0 && s.eligible));
        // Identical scores: the id order decides.
        assert_eq!(d.selected, AgentId::Claude);
        let again = route(&c, &request("hello")).unwrap();
        assert_eq!(d.fallback_order, again.fallback_order);
    }

    #[test]
    fn relative_fit_ramps_smoothly_and_stays_in_range() {
        let mut previous = 0.0;
        for decided in 1..=100 {
            let sample = Outcomes {
                accepted: decided,
                decided,
            };
            let fit = sample.blend(0.95, Some(0.1));
            assert!(fit.weight > previous && fit.weight - previous < 0.025);
            assert!(fit.weight < 0.25 && fit.effective <= 1.0);
            previous = fit.weight;
        }
        assert_eq!(
            Outcomes {
                accepted: 0,
                decided: 100
            }
            .blend(0.05, Some(0.9))
            .effective,
            0.0
        );
    }

    #[test]
    fn learning_changes_only_fit_never_admission_or_explicit_selection() {
        let mut req = request("refactor parser");
        let mut candidates = all([0.1; 4]);
        let prior = route(&candidates, &req).unwrap();
        req.outcomes.insert(
            AgentId::Claude,
            Outcomes {
                accepted: 7,
                decided: 10,
            },
        );
        let sole = route(&candidates, &req).unwrap();
        assert_eq!(sole.selected, AgentId::Claude);
        assert_eq!(sole.ranking[0].total, prior.ranking[0].total);
        assert_eq!(sole.ranking[0].affinity.pooled, Some(0.7));
        let unseen = sole.score(AgentId::Codex).unwrap().affinity;
        assert_eq!(unseen.weight, 0.0);
        assert_eq!(unseen.effective, unseen.prior);
        req.outcomes.insert(
            AgentId::Claude,
            Outcomes {
                accepted: 0,
                decided: 10,
            },
        );
        req.outcomes.insert(
            AgentId::Codex,
            Outcomes {
                accepted: 30,
                decided: 30,
            },
        );
        let learned = route(&candidates, &req).unwrap();
        assert_eq!(learned.selected, AgentId::Codex);
        let fit = learned.score(AgentId::Claude).unwrap().affinity;
        assert_eq!(fit.pooled, Some(0.75));
        assert_eq!(fit.weight, 0.125);
        assert_eq!(fit.effective, fit.prior - 0.125 * 0.75);
        assert_eq!(fit.observed, Some(0.0));
        for id in AgentId::ALL {
            req.outcomes.insert(
                id,
                Outcomes {
                    accepted: 100,
                    decided: 100,
                },
            );
        }
        req.permission = Permission::ReadOnly;
        candidates
            .get_mut(&AgentId::Codex)
            .unwrap()
            .settings
            .enabled = false;
        req.excluded.insert(AgentId::Grok, "excluded".into());
        let only = route(&candidates, &req).unwrap();
        assert_eq!(only.fallback_order, [AgentId::Claude]);
        req.forced = Some(AgentId::Agy);
        assert!(route(&candidates, &req).is_err());
        req.forced = Some(AgentId::Codex);
        assert!(route(&candidates, &req).is_err());
        req.forced = None;
        candidates.insert(AgentId::Codex, weekly(AgentId::Codex, 0.999));
        let d = route(&candidates, &req).unwrap();
        assert_eq!(
            d.score(AgentId::Codex).unwrap().blocked,
            Some(Blocked::Exhausted)
        );
        assert_eq!(d.fallback_order, [AgentId::Claude]);
        req.forced = Some(AgentId::Claude);
        assert_eq!(route(&candidates, &req).unwrap().selected, AgentId::Claude);
    }

    #[test]
    fn pacing_targets_reserve_ceiling_not_full_exhaustion() {
        // Halfway through a 7-day window (3.5 days left) with a 20% reserve (ceiling = 80%):
        // on-pace target is 40%. At 45% used the plan is ahead of pace (negative pacing),
        // whereas naive 100%-target pacing would have boosted it (+5%).
        let mut s = settings();
        s.reserve = 0.20;
        let ahead = Candidate {
            settings: s.clone(),
            usage: usage(
                AgentId::Grok,
                vec![window("Weekly (7-day)", 0.45, 3 * DAY + DAY / 2)],
            ),
        };
        let d = route(&BTreeMap::from([(AgentId::Grok, ahead)]), &request("hello")).unwrap();
        let score = d.score(AgentId::Grok).unwrap();
        assert!(
            score.pacing < 0.0,
            "45% used at mid-week with 80% ceiling should cool off, got {}",
            score.pacing
        );

        // Near reset (12h left, ~93% elapsed) at 78% used with 20% reserve (ceiling = 80%,
        // target ~74%): must NOT get a "use it before it resets" push into the reserve.
        let near_cap = Candidate {
            settings: s,
            usage: usage(AgentId::Grok, vec![window("Weekly (7-day)", 0.78, DAY / 2)]),
        };
        let d = route(
            &BTreeMap::from([(AgentId::Grok, near_cap)]),
            &request("hello"),
        )
        .unwrap();
        let score = d.score(AgentId::Grok).unwrap();
        assert!(
            score.pacing <= 0.0,
            "78% used against 80% ceiling should not earn a burn-more bonus, got {}",
            score.pacing
        );
        assert!(
            !score.reasons.iter().any(|r| r.contains("resets in")),
            "should not nag to spend inside the final quarter of the ceiling: {:?}",
            score.reasons
        );
    }

    #[test]
    fn pacing_boosts_plan_behind_weekly_curve_over_freshly_reset_plan() {
        // Two plans with identical settings and similar usage, one resetting in 1 day (way behind
        // its weekly pace) and one resetting in 6 days (just reset).
        let mut s = settings();
        s.reserve = 0.15;
        let behind = Candidate {
            settings: s.clone(),
            usage: usage(AgentId::Claude, vec![window("Weekly (7-day)", 0.20, DAY)]),
        };
        let fresh = Candidate {
            settings: s,
            usage: usage(
                AgentId::Codex,
                vec![window("Weekly (7-day)", 0.05, 6 * DAY)],
            ),
        };
        let c = BTreeMap::from([(AgentId::Claude, behind), (AgentId::Codex, fresh)]);
        let d = route(&c, &request("hello")).unwrap();
        let claude = d.score(AgentId::Claude).unwrap();
        let codex = d.score(AgentId::Codex).unwrap();
        assert!(
            claude.pacing > codex.pacing + 3.0,
            "behind-pace plan should get a stronger pacing boost: claude={} codex={}",
            claude.pacing,
            codex.pacing
        );
    }
}
