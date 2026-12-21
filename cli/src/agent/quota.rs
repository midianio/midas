//! Subscription usage, read from the Omarchy collectors' state files
//! (`~/.local/state/omarchy/agents/usage/<agent>.json`). midas only reads these files; it never
//! runs a collector or calls a provider.
//!
//! Three things here are deliberate corrections of the `air` router this replaces:
//!
//! - **Window length** comes from an explicit `N-hour` / `N-day` in the label before any keyword,
//!   so `Monthly (30-day)` is thirty days, not one.
//! - **Scope.** A window named after a model (`Fable Weekly`) limits that model, not the plan.
//! - **Freshness** is the age of the *limits* (`limitsFetchedAt`), never the file's `updatedAt`,
//!   which the collector rewrites even when it could not refresh them.

use super::AgentId;
use regex::Regex;
use serde::Serialize;
use std::path::Path;
use std::sync::OnceLock;

/// What a quota window limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "kind", content = "model")]
pub enum Scope {
    /// The whole subscription.
    Plan,
    /// One or more slash-separated model families, lowercased (`fable`, `claude/gpt`).
    Model(String),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Window {
    pub label: String,
    /// Fraction used as reported (0.0–1.0; can exceed 1.0).
    pub used: f64,
    /// Unix seconds.
    pub resets_at: Option<i64>,
    pub duration_secs: Option<u64>,
    pub scope: Scope,
}

impl Window {
    /// Fraction used right now: a window whose reset time has passed has rolled over.
    pub fn used_at(&self, now: i64) -> f64 {
        match self.resets_at {
            Some(r) if r <= now => 0.0,
            _ => self.used.max(0.0),
        }
    }

    pub fn secs_until_reset(&self, now: i64) -> Option<i64> {
        self.resets_at.map(|r| (r - now).max(0))
    }

    /// Whether this window constrains a run that uses `model`. A plan window always does; a model
    /// window matches all words of any one family.
    pub fn applies_to(&self, model: Option<&str>) -> bool {
        match (&self.scope, model) {
            (Scope::Plan, _) => true,
            (Scope::Model(name), Some(m)) => {
                let m = m.to_lowercase();
                name.split('/')
                    .any(|family| family.split_whitespace().all(|part| m.contains(part)))
            }
            (Scope::Model(_), None) => false,
        }
    }
}

/// Length of a window, from its label. Explicit counts win over keywords.
pub fn window_duration_secs(label: &str) -> Option<u64> {
    static COUNT: OnceLock<Regex> = OnceLock::new();
    let count = COUNT.get_or_init(|| {
        Regex::new(r"(?i)\b(\d+)[\s-]*(hours?|hrs?|h|days?|d|weeks?|w|months?)\b").unwrap()
    });
    let low = label.to_lowercase();
    if let Some(c) = count.captures(&low) {
        let n: u64 = c[1].parse().ok()?;
        let unit = match c[2].chars().next()? {
            'h' => 3600,
            'd' => 86_400,
            'w' => 7 * 86_400,
            _ => 30 * 86_400,
        };
        if n > 0 {
            return n.checked_mul(unit);
        }
    }
    let has = |w: &str| {
        low.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| t == w)
    };
    if has("session") {
        Some(5 * 3600)
    } else if has("hourly") {
        Some(3600)
    } else if has("daily") || has("day") {
        Some(86_400)
    } else if has("weekly") || has("week") {
        Some(7 * 86_400)
    } else if has("monthly") || has("month") {
        Some(30 * 86_400)
    } else {
        None
    }
}

/// A label with a word left over once the generic period vocabulary is removed names a model:
/// `Fable Weekly` → `Model("fable")`; `Weekly (7-day)`, `Session (5-hour)` → `Plan`.
pub fn window_scope(label: &str) -> Scope {
    const GENERIC: &[&str] = &[
        "session", "hourly", "hour", "hours", "hr", "hrs", "h", "daily", "day", "days", "d",
        "weekly", "week", "weeks", "w", "monthly", "month", "months", "limit", "limits", "usage",
        "quota", "rolling", "window", "all", "models", "model", "overall", "total", "current",
    ];
    // `5`, `weekly`, `5h`, `30day` are all period vocabulary.
    let is_generic = |t: &str| {
        let rest = t.trim_start_matches(|c: char| c.is_ascii_digit());
        rest.is_empty() || GENERIC.contains(&rest)
    };
    if label.trim().eq_ignore_ascii_case("spend limit") {
        return Scope::Plan;
    }
    let low = label.to_lowercase();
    let families = low
        .split('/')
        .map(|family| {
            family
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
                .filter(|t| !t.is_empty() && !is_generic(t))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|family| !family.is_empty())
        .collect::<Vec<_>>();
    if families.is_empty() {
        Scope::Plan
    } else {
        Scope::Model(families.join("/"))
    }
}

/// One agent's usage picture. Carries no account identity (names/emails are never read).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Usage {
    pub agent: AgentId,
    /// A usage file was found and parsed.
    pub found: bool,
    pub ready: bool,
    /// The provider's plan label (`Team 5x`).
    pub plan: String,
    pub status_text: String,
    pub windows: Vec<Window>,
    /// How old the limits are, in seconds. `None` when no fetch time was recorded.
    pub age_secs: Option<i64>,
    /// The limits are older than the freshness window, or the collector flagged them stale.
    pub stale: bool,
    pub retry_advised: bool,
    pub complete_limits: bool,
    pub today_tokens: u64,
    /// Why there is no data, when `found` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Usage {
    pub fn missing(agent: AgentId, note: impl Into<String>) -> Usage {
        Usage {
            agent,
            found: false,
            ready: false,
            plan: String::new(),
            status_text: String::new(),
            windows: Vec::new(),
            age_secs: None,
            stale: false,
            retry_advised: false,
            complete_limits: false,
            today_tokens: 0,
            note: Some(note.into()),
        }
    }

    /// Fresh limits are evidence the session works; stale ones are not — a cached number must
    /// never hide a sign-in problem.
    pub fn auth_issue(&self) -> bool {
        if !self.windows.is_empty() && !self.stale {
            return false;
        }
        let low = self.status_text.to_lowercase();
        [
            "waiting for auth",
            "sign in",
            "sign-in",
            "expired",
            "signed out",
            "not signed in",
            "not logged in",
            "login required",
            "log in",
            "logged out",
        ]
        .iter()
        .any(|p| low.contains(p))
            || (low.contains("auth") && self.windows.is_empty())
    }

    /// Peak used fraction across the windows that constrain `model`.
    pub fn peak(&self, model: Option<&str>, now: i64) -> Option<f64> {
        self.windows
            .iter()
            .filter(|w| w.applies_to(model))
            .map(|w| w.used_at(now))
            .reduce(f64::max)
    }
}

/// Parse one collector state file. `now` is Unix seconds.
pub fn parse_usage(agent: AgentId, text: &str, now: i64, stale_after_secs: u64) -> Usage {
    let v: serde_json::Value = match serde_json::from_str(text) {
        Ok(v @ serde_json::Value::Object(_)) => v,
        _ => return Usage::missing(agent, "usage file is not a JSON object"),
    };
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let b = |k: &str| v.get(k).and_then(|x| x.as_bool()).unwrap_or(false);

    let mut windows = Vec::new();
    for item in v
        .get("limits")
        .and_then(|l| l.as_array())
        .into_iter()
        .flatten()
    {
        let Some(used) = item.get("percent").and_then(|p| p.as_f64()) else {
            continue;
        };
        let text_of = |k: &str| item.get(k).and_then(|x| x.as_str()).unwrap_or("");
        let title = text_of("title").trim();
        let label = match (text_of("label").trim(), title) {
            ("", "") => "Limit",
            ("", t) => t,
            (l, _) => l,
        }
        .to_string();
        let resets_at = ["resetsAt", "resets_at"]
            .iter()
            .find_map(|k| item.get(*k).and_then(|x| x.as_str()))
            .and_then(crate::date::rfc3339_to_epoch);
        windows.push(Window {
            duration_secs: window_duration_secs(&label).or_else(|| window_duration_secs(title)),
            // Codex reuses the general duration label for model-specific buckets.
            scope: match window_scope(&label) {
                Scope::Plan if !title.is_empty() && !label.eq_ignore_ascii_case("spend limit") => {
                    window_scope(title)
                }
                scope => scope,
            },
            label,
            used,
            resets_at,
        });
    }

    let fetched_ms = v
        .get("limitsFetchedAt")
        .and_then(|x| x.as_f64())
        .unwrap_or(0.0);
    let age_secs = (fetched_ms > 0.0).then(|| (now - (fetched_ms / 1000.0) as i64).max(0));
    // No fetch time on record counts as stale: "we don't know how old this is" is not "fresh".
    let too_old = age_secs.is_none_or(|a| a > stale_after_secs as i64);
    let stale = !windows.is_empty() && (b("limitsStale") || too_old);

    Usage {
        agent,
        found: true,
        ready: b("ready"),
        plan: s("tierLabel"),
        status_text: s("usageStatusText"),
        complete_limits: fetched_ms > 0.0
            && fetched_ms / 1000.0 < (now + 1) as f64
            && v["limits"].as_array().is_some_and(|items| {
                !items.is_empty()
                    && items.len() == windows.len()
                    && windows
                        .iter()
                        .all(|w| w.used >= 0.0 && w.resets_at.is_some())
            }),
        windows,
        age_secs,
        stale,
        retry_advised: b("retryAdvised"),
        today_tokens: v
            .get("todayTotalTokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0),
        note: None,
    }
}

/// Read `<dir>/<agent>.json`. A missing or unreadable file is "no data", not an error — routing
/// then scores the agent neutrally.
pub fn read_usage(dir: Option<&Path>, agent: AgentId, now: i64, stale_after_secs: u64) -> Usage {
    let Some(dir) = dir else {
        return Usage::missing(agent, "no usage dir");
    };
    let path = dir.join(format!("{agent}.json"));
    match std::fs::read_to_string(&path) {
        Ok(text) => parse_usage(agent, &text, now, stale_after_secs),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Usage::missing(agent, "no usage file")
        }
        Err(e) => Usage::missing(agent, format!("usage file unreadable: {e}")),
    }
}

pub fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `5400` → `1h30m`; for the status table.
pub fn human_duration(secs: i64) -> String {
    let s = secs.max(0);
    let (d, h, m) = (s / 86_400, (s % 86_400) / 3600, (s % 3600) / 60);
    if d > 0 {
        format!("{d}d{h}h")
    } else if h > 0 {
        format!("{h}h{m:02}m")
    } else {
        format!("{m}m")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u64 = 3600;
    const D: u64 = 86_400;

    /// Regression from air: air read "Monthly (30-day)" and "7 days" as one day.
    #[test]
    fn window_durations_parse_explicit_counts_before_keywords() {
        assert_eq!(window_duration_secs("Monthly (30-day)"), Some(30 * D));
        assert_eq!(window_duration_secs("7 days"), Some(7 * D));
        assert_eq!(window_duration_secs("Weekly (7-day)"), Some(7 * D));
        assert_eq!(window_duration_secs("Session (5-hour)"), Some(5 * H));
        assert_eq!(window_duration_secs("5h"), Some(5 * H));
        assert_eq!(window_duration_secs("24-hour"), Some(D));
        assert_eq!(window_duration_secs("Session"), Some(5 * H));
        assert_eq!(window_duration_secs("Daily"), Some(D));
        assert_eq!(window_duration_secs("Weekly"), Some(7 * D));
        assert_eq!(window_duration_secs("Fable Weekly"), Some(7 * D));
        assert_eq!(window_duration_secs("Monthly"), Some(30 * D));
        assert_eq!(window_duration_secs("Limit"), None);
        // "day" inside another word is not a daily window.
        assert_eq!(window_duration_secs("Holiday bonus"), None);
    }

    #[test]
    fn window_scope_separates_plan_from_model_windows() {
        assert_eq!(window_scope("Session (5-hour)"), Scope::Plan);
        assert_eq!(window_scope("Weekly (7-day)"), Scope::Plan);
        assert_eq!(window_scope("Weekly"), Scope::Plan);
        assert_eq!(window_scope("Monthly (30-day)"), Scope::Plan);
        assert_eq!(window_scope("5h limit"), Scope::Plan);
        assert_eq!(window_scope("Weekly (all models)"), Scope::Plan);
        assert_eq!(window_scope("Fable Weekly"), Scope::Model("fable".into()));
        assert_eq!(
            window_scope("Opus weekly (7-day)"),
            Scope::Model("opus".into())
        );
        let astra = Window {
            label: "GPT-6.3-Astra Weekly".into(),
            used: 1.0,
            resets_at: None,
            duration_secs: None,
            scope: window_scope("GPT-6.3-Astra Weekly"),
        };
        assert!(astra.applies_to(Some("gpt-6.3-astra")));
        assert!(!astra.applies_to(Some("gpt-6.3-mini")));
    }

    #[test]
    fn model_windows_apply_only_to_their_model() {
        let w = Window {
            label: "Fable Weekly".into(),
            used: 0.99,
            resets_at: None,
            duration_secs: Some(7 * D),
            scope: Scope::Model("fable".into()),
        };
        assert!(w.applies_to(Some("claude-fable-5-2")));
        assert!(w.applies_to(Some("Fable")));
        assert!(!w.applies_to(Some("opus")));
        assert!(!w.applies_to(None));
    }

    const NOW: i64 = 1_797_375_400; // 2026-12-15T22:56:40Z

    #[test]
    fn codex_titles_scope_generic_labels_but_spend_limits_apply_to_every_model() {
        let usage = parse_usage(
            AgentId::Codex,
            r#"{"ready":true,"limitsFetchedAt":1797375400000,"limits":[
            {"label":"Weekly (7-day)","title":"GPT-5.3-Codex Weekly","percent":0.99,"resetsAt":"2026-12-22T20:59:59Z"},
            {"label":"5h window","title":"Spark Session","percent":0.88,"resetsAt":"2026-12-16T02:59:59Z"},
            {"label":"Spend limit","title":"Spend limit","percent":0.76,"resetsAt":"2026-12-22T20:59:59Z"}
        ]}"#,
            NOW,
            900,
        );
        assert!(usage.complete_limits);
        assert_eq!(usage.windows[0].duration_secs, Some(7 * D));
        assert_eq!(usage.windows[1].duration_secs, Some(5 * H));
        assert_eq!(usage.peak(Some("gpt-5.3-codex"), NOW), Some(0.99));
        assert_eq!(usage.peak(Some("gpt-5.2-codex"), NOW), Some(0.76));
        assert_eq!(usage.peak(Some("spark"), NOW), Some(0.88));
        assert_eq!(usage.peak(None, NOW), Some(0.76));
        assert_eq!(window_scope("SPEND LIMIT"), Scope::Plan);
    }

    #[test]
    fn agy_shared_buckets_match_either_family_and_grok_reports_expired_sign_in() {
        let usage = parse_usage(
            AgentId::Agy,
            r#"{"limits":[
            {"label":"Claude/GPT Weekly","title":"Claude/GPT Weekly","percent":0.99,"resetsAt":"2026-12-22T20:59:59Z"},
            {"label":"Claude/GPT Session","title":"Claude/GPT Session","percent":0.95,"resetsAt":"2026-12-16T02:59:59Z"}
        ]}"#,
            NOW,
            900,
        );
        for window in usage.windows {
            assert!(window.applies_to(Some("claude-opus")));
            assert!(window.applies_to(Some("gpt-5.3-codex")));
            assert!(!window.applies_to(Some("gemini-pro")));
        }
        for status in ["Sign-in expired", "Sign-in required", "Session expired"] {
            let text = format!(r#"{{"ready":false,"usageStatusText":"{status}","limits":[]}}"#);
            assert!(parse_usage(AgentId::Grok, &text, NOW, 900).auth_issue());
        }
    }

    fn claude_fixture(fetched_ms: i64, stale: bool, status: &str) -> String {
        format!(
            r#"{{
  "schemaVersion": 1, "id": "claude", "name": "Claude", "accountName": "someone@example.com",
  "updatedAt": "2026-12-15T22:56:16.582758+00:00", "ready": true, "tierLabel": "Team 5x",
  "usageStatusText": "{status}", "limitsStale": {stale}, "limitsFetchedAt": {fetched_ms},
  "todayTotalTokens": 111547573, "retryAdvised": null,
  "limits": [
    {{"label": "Session (5-hour)", "percent": 0.08, "resetsAt": "2026-12-16T02:59:59.533652+00:00"}},
    {{"label": "Weekly (7-day)", "percent": 0.01, "resetsAt": "2026-12-22T20:59:59.533677+00:00"}},
    {{"label": "Fable Weekly", "percent": 0.99, "resetsAt": "2026-12-22T20:59:59.533871+00:00", "title": "Fable Weekly"}},
    {{"label": "broken", "percent": "n/a"}}
  ]
}}"#
        )
    }

    #[test]
    fn parses_a_collector_file() {
        let u = parse_usage(
            AgentId::Claude,
            &claude_fixture((NOW - 20) * 1000, false, ""),
            NOW,
            900,
        );
        assert!(u.found && u.ready && !u.stale);
        assert_eq!(u.plan, "Team 5x");
        assert_eq!(u.windows.len(), 3, "the non-numeric window is skipped");
        assert_eq!(u.age_secs, Some(20));
        assert_eq!(u.today_tokens, 111_547_573);
        assert_eq!(u.windows[0].duration_secs, Some(5 * H));
        assert_eq!(u.windows[2].scope, Scope::Model("fable".into()));
        // 2026-12-16T02:59:59Z
        assert_eq!(u.windows[0].resets_at, Some(1_797_389_999));
        // The plan is at 8%; only a fable run sees the 99% window.
        assert_eq!(u.peak(Some("opus"), NOW), Some(0.08));
        assert_eq!(u.peak(None, NOW), Some(0.08));
        assert_eq!(u.peak(Some("fable"), NOW), Some(0.99));
        // The serialized form carries no account identity.
        let json = serde_json::to_string(&u).unwrap();
        assert!(!json.contains("example.com"));
    }

    /// Regression from air: `updatedAt` is rewritten on every collector pass, so air took old limits
    /// for fresh. Only the limits' own fetch time counts.
    #[test]
    fn freshness_uses_the_limits_fetch_time_not_updated_at() {
        // Fetched two hours ago; the file's updatedAt is seconds old.
        let old = parse_usage(
            AgentId::Claude,
            &claude_fixture((NOW - 7200) * 1000, false, ""),
            NOW,
            900,
        );
        assert!(old.stale);
        // The collector's own flag is honored even when the fetch time looks recent.
        let flagged = parse_usage(
            AgentId::Claude,
            &claude_fixture((NOW - 10) * 1000, true, "Limits paused"),
            NOW,
            900,
        );
        assert!(flagged.stale);
        // No fetch time at all is not "fresh".
        let unknown = parse_usage(AgentId::Claude, &claude_fixture(0, false, ""), NOW, 900);
        assert!(unknown.stale);
        assert_eq!(unknown.age_secs, None);
    }

    /// Regression from air: cached limits cleared the auth flag. Stale limits must not.
    #[test]
    fn stale_limits_do_not_mask_an_auth_problem() {
        let stale = parse_usage(
            AgentId::Claude,
            &claude_fixture((NOW - 7200) * 1000, true, "Not signed in"),
            NOW,
            900,
        );
        assert!(stale.auth_issue());
        let fresh = parse_usage(
            AgentId::Claude,
            &claude_fixture((NOW - 10) * 1000, false, "Not signed in"),
            NOW,
            900,
        );
        assert!(!fresh.auth_issue(), "fresh limits prove the session works");
    }

    #[test]
    fn a_window_past_its_reset_has_rolled_over() {
        let w = Window {
            label: "Weekly".into(),
            used: 0.97,
            resets_at: Some(NOW - 1),
            duration_secs: Some(7 * D),
            scope: Scope::Plan,
        };
        assert_eq!(w.used_at(NOW), 0.0);
        assert_eq!(w.used_at(NOW - 10), 0.97);
    }

    #[test]
    fn missing_and_malformed_files_are_no_data_not_errors() {
        let dir = tempfile::tempdir().unwrap();
        let u = read_usage(Some(dir.path()), AgentId::Grok, NOW, 900);
        assert!(!u.found && u.windows.is_empty());
        std::fs::write(dir.path().join("grok.json"), "[1,2").unwrap();
        assert!(!read_usage(Some(dir.path()), AgentId::Grok, NOW, 900).found);
        assert!(!read_usage(None, AgentId::Grok, NOW, 900).found);
    }

    #[test]
    fn durations_render_compactly() {
        assert_eq!(human_duration(5400), "1h30m");
        assert_eq!(human_duration(2 * 86_400 + 3 * 3600), "2d3h");
        assert_eq!(human_duration(59), "0m");
    }
}
