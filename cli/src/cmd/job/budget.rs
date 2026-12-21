//! Reserve a fraction of each applicable window, never convert account deltas to tokens.
use super::{store, Status, Store};
use crate::agent::{
    config::{Env, Settings},
    quota::{self, Scope, Window},
    AgentId,
};
use crate::core::{exit::CliResult, Ctx};
use serde::Serialize;
use std::fmt::Write;

const ESTIMATE: f64 = 0.05;

#[derive(Serialize)]
struct Allowance {
    #[serde(flatten)]
    window: Window,
    unused: f64,
    reserve: f64,
    in_flight: f64,
    pending: f64,
    available: f64,
}

#[derive(Serialize)]
pub(super) struct Plan {
    agent: AgentId,
    plan: Option<String>,
    premium: bool,
    reserve: f64,
    ready: bool,
    stale: bool,
    auth_issue: bool,
    status: String,
    windows: Vec<Allowance>,
    cutoff: f64,
    fetched_at: Option<i64>,
    complete: bool,
}

fn applies(w: &Window, model: Option<&str>) -> bool {
    // A CLI-selected default could belong to any reported family.
    model.is_none() || w.applies_to(model)
}

impl Plan {
    pub fn read(
        settings: &Settings,
        agent: AgentId,
        store: Option<&mut Store>,
        now: i64,
    ) -> anyhow::Result<Self> {
        let s = settings.agent(agent);
        let usage = quota::read_usage(
            settings.detection.usage_dir.as_deref(),
            agent,
            now,
            settings.stale_after_secs(),
        );
        let cutoff = settings
            .shared
            .config
            .routing
            .hard_limit
            .min(1.0 - s.reserve);
        let auth_issue = usage.auth_issue();
        let fetched_at = usage.age_secs.map(|age| now - age);
        let estimates = store
            .map(|s| s.estimates(agent, fetched_at))
            .transpose()?
            .unwrap_or_default();
        let windows = usage
            .windows
            .into_iter()
            .map(|mut window| {
                let count = |live: bool| {
                    estimates
                        .iter()
                        .filter(|(model, running)| {
                            *running == live && applies(&window, model.as_deref())
                        })
                        .count() as f64
                        * ESTIMATE
                };
                let in_flight = count(true);
                let pending = count(false);
                window.used = window.used_at(now);
                let unused = (1.0 - window.used).max(0.0);
                let available = (cutoff - window.used - in_flight - pending).max(0.0);
                Allowance {
                    window,
                    unused,
                    reserve: s.reserve,
                    in_flight,
                    pending,
                    available,
                }
            })
            .collect();
        Ok(Self {
            agent,
            plan: s
                .plan
                .or_else(|| (!usage.plan.is_empty()).then_some(usage.plan)),
            premium: s.premium,
            reserve: s.reserve,
            ready: usage.ready,
            stale: usage.stale,
            auth_issue,
            status: usage.note.unwrap_or(usage.status_text),
            windows,
            cutoff,
            fetched_at,
            complete: usage.complete_limits && !usage.retry_advised,
        })
    }

    pub fn refusal(&self, model: Option<&str>) -> Option<(Status, String)> {
        if self.auth_issue {
            return Some((Status::Auth, format!("{}: {}", self.agent, self.status)));
        }
        let a = self
            .windows
            .iter()
            .filter(|a| applies(&a.window, model))
            .find(|a| a.available + 1e-10 < ESTIMATE)?;
        let reason = format!(
            "{} {} would cross the reserve or hard limit ({:.1}% used, {:.1}% in flight, {:.1}% pending refresh, {:.1}% estimate, {:.1}% reserve)",
            self.agent, a.window.label, a.window.used * 100.0, a.in_flight * 100.0,
            a.pending * 100.0, ESTIMATE * 100.0, self.reserve * 100.0
        );
        Some((Status::Limited, reason))
    }

    /// A reviewer need not have an imminent reset, but must pass the same safety margin.
    pub fn backfill(
        &self,
        model: Option<&str>,
        now: i64,
        last_call: Option<i64>,
        require_due: bool,
    ) -> bool {
        if !self.ready
            || !self.complete
            || self.auth_issue
            || self.stale
            || self.fetched_at <= last_call
        {
            return false;
        }
        let applicable = self.windows.iter().filter(|a| applies(&a.window, model));
        let longest = applicable
            .clone()
            .filter_map(|a| a.window.duration_secs)
            .max();
        let mut eligible = false;
        for a in applicable {
            let Some(reset) = a.window.resets_at else {
                return false;
            };
            // A past reset is not evidence of the next window's actual usage.
            if reset <= now || a.available + 1e-10 < ESTIMATE + 0.05 {
                return false;
            }
            // Ties and unknown durations must also be due. A session alone cannot
            // justify spending next week's allowance.
            if require_due
                && (a.window.duration_secs.is_none() || a.window.duration_secs == longest)
                && (reset - now > 6 * 3600 || a.unused + 1e-10 < 0.30)
            {
                return false;
            }
            eligible |=
                a.window.applies_to(model) && (!require_due || a.window.duration_secs == longest);
        }
        eligible
    }

    fn human(&self) -> String {
        let mut text = format!(
            "{} · {} · {}{:.0}% reserve",
            self.agent,
            self.plan.as_deref().unwrap_or("plan unknown"),
            if self.premium { "premium · " } else { "" },
            self.reserve * 100.0
        );
        if self.stale {
            text.push_str(" · stale");
        }
        if self.auth_issue {
            text.push_str(" · needs sign-in");
        }
        if self.windows.is_empty() {
            text.push_str(" · no limits reported");
        }
        for a in &self.windows {
            let scope = match &a.window.scope {
                Scope::Plan => "plan".into(),
                Scope::Model(m) => format!("model {m}"),
            };
            let reset = a
                .window
                .resets_at
                .map(crate::date::utc_timestamp)
                .unwrap_or_else(|| "unknown".into());
            let _ = write!(text,
                "\n  {} ({scope}) · {:.1}% used · {:.1}% unused · {:.1}% in flight · {:.1}% pending refresh · {:.1}% available · resets {reset}",
                a.window.label, a.window.used * 100.0, a.unused * 100.0, a.in_flight * 100.0, a.pending * 100.0, a.available * 100.0
            );
        }
        text
    }
}

pub(super) enum Admission {
    Admit(usize),
    Refuse(Status, String),
}

/// Caller holds admission through publication. Retain the first refusal if
/// no provider fits, and never retry after a provider actually starts.
pub(super) fn select<'a>(
    ctx: &Ctx,
    store: &mut Store,
    settings: &Settings,
    ranked: impl Iterator<Item = (AgentId, Option<&'a str>)>,
    backfill_review: bool,
) -> anyhow::Result<Admission> {
    store.active()?;
    let now = quota::now_epoch();
    let mut first = None;
    for (index, (agent, model)) in ranked.enumerate() {
        let plan = Plan::read(settings, agent, Some(store), now)?;
        if plan.stale || !plan.windows.iter().any(|a| applies(&a.window, model)) {
            ctx.out.warn(format!(
                "{agent} has stale or missing limits, reserve cannot be guaranteed"
            ));
        }
        let refusal = if let Some(reason) = plan.refusal(model) {
            reason
        } else if backfill_review && !plan.backfill(model, now, store.last_call(agent)?, false) {
            (
                Status::Limited,
                format!("{agent} lacks fresh backfill headroom"),
            )
        } else {
            return Ok(Admission::Admit(index));
        };
        ctx.out.warn(&refusal.1);
        first.get_or_insert(Admission::Refuse(refusal.0, refusal.1));
    }
    first.ok_or_else(|| anyhow::anyhow!("no ranked candidates for admission"))
}

pub(crate) fn show(ctx: &Ctx) -> CliResult {
    let env = Env::from_process();
    let settings = Settings::load(&crate::manifest::resolve_root(&ctx.global)?, &env)
        .map_err(super::expected)?;
    let mut store = if env.state_home().is_some() {
        let root = store::state_root(&env)?;
        root.join("state.sqlite3")
            .try_exists()?
            .then(|| Store::open(root))
            .transpose()?
    } else {
        None
    };
    let _admission = store.as_ref().map(Store::admission).transpose()?;
    if let Some(store) = &mut store {
        store.active()?;
    }
    let now = quota::now_epoch();
    let plans = AgentId::ALL
        .into_iter()
        .map(|id| Plan::read(&settings, id, store.as_mut(), now))
        .collect::<anyhow::Result<Vec<_>>>()?;
    ctx.out.data(
        &serde_json::json!({"as_of":now,"estimate":ESTIMATE,"plans":plans}),
        |_| plans.iter().map(Plan::human).collect::<Vec<_>>().join("\n"),
    );
    Ok(())
}
