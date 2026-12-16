//! Offline, reproducible evidence. No checkout mutation, agent calls or job recovery.
mod files;
use super::{expected, store, task, workspace, Brief, Check, Job, Store};
use crate::agent::config::Env;
use crate::core::{exit::CliResult, CliError, Ctx};
use crate::flow::instance::Repo;
use crate::{manifest::Manifest, registry::Registry};
use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::{sqlite::SqliteRow, Row};
use std::path::Path;

pub(super) const DEFAULT_BUDGET: u32 = 2500;

#[derive(clap::Args)]
pub struct Args {
    /// Numeric local task ID, J… job ID or SWA-123.
    id: String,
    /// Offline goal, required only for a Swarm label.
    #[arg(long)]
    goal: Option<String>,
    /// Allowed repo-relative glob for a Swarm goal (repeatable).
    #[arg(long, requires = "goal")]
    allow: Vec<String>,
    /// Maximum estimated tokens, counting four UTF-8 bytes per token.
    #[arg(long,default_value_t=DEFAULT_BUDGET,value_parser=clap::value_parser!(u32).range(1..=1_000_000))]
    budget: u32,
}

#[derive(Serialize)]
pub(super) struct Report {
    budget: u32,
    estimated_tokens: usize,
    truncated: bool,
    pub text: String,
}

pub fn show(ctx: &Ctx, args: Args) -> CliResult {
    let env = Env::from_process();
    let root = store::state_root(&env)?;
    if super::run::swa(&args.id) != args.goal.is_some() {
        return Err(CliError::usage(
            "--goal is required for SWA labels and invalid for task or job IDs",
        ));
    }
    let mut warnings = vec![];
    let report = if args.id.starts_with('J') {
        let mut store = Store::open(root)?;
        store.maintain(ctx, &env);
        let job = store.load(&args.id).map_err(expected)?;
        Source::job(&job).preview(&mut store, args.budget, &mut warnings)
    } else {
        let cwd = crate::manifest::resolve_root(&ctx.global)?.canonicalize()?;
        let repo = Repo::at(&cwd).map_err(expected)?;
        let project = cwd.strip_prefix(&repo.toplevel).map_err(CliError::tool)?;
        if root.starts_with(&repo.toplevel) || root.starts_with(&repo.main_worktree) {
            return Err(CliError::usage(
                "context state must be outside the worktree",
            ));
        }
        let (mut store, brief, task) = if let Some(goal) = args.goal {
            let brief = Brief {
                goal,
                allowed_paths: args.allow,
                swa: Some(args.id),
                verification: None,
                branch: None,
                acceptance: vec![],
                non_goals: vec![],
            };
            brief
                .validate()
                .map_err(|e| CliError::usage(format!("{e:#}")))?;
            (Store::open(root)?, brief, None)
        } else {
            let id = args
                .id
                .parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| {
                    CliError::usage("expected a task ID, job ID or SWA-123 --goal TEXT")
                })?;
            let (mut store, key) = task::project(ctx, &env, &root)?;
            let brief = task::brief(&mut store, &key, id)?;
            (store, brief, Some(id))
        };
        store.maintain(ctx, &env);
        let sha = workspace::git(&repo.toplevel, &["rev-parse", "HEAD"]).map_err(expected)?;
        Source {
            brief: &brief,
            repo: &repo.main_worktree,
            project,
            sha: &sha,
            policy: &sha,
            task,
            job: None,
        }
        .preview(&mut store, args.budget, &mut warnings)
    }
    .map_err(expected)?;
    for warning in warnings {
        ctx.out.warn(warning);
    }
    ctx.out.data(&report, |_| report.text.clone());
    Ok(())
}

pub(super) struct Source<'a> {
    brief: &'a Brief,
    repo: &'a Path,
    project: &'a Path,
    sha: &'a str,
    policy: &'a str,
    task: Option<i64>,
    job: Option<&'a str>,
}

impl<'a> Source<'a> {
    pub fn job(job: &'a Job) -> Self {
        Self {
            brief: &job.brief,
            repo: &job.repository,
            project: &job.project,
            sha: &job.base_sha,
            policy: &job.policy_sha,
            task: job.task.as_ref().map(|t| t.id),
            job: Some(&job.id),
        }
    }

    fn preview(
        &self,
        store: &mut Store,
        budget: u32,
        warnings: &mut Vec<String>,
    ) -> Result<Report> {
        let b = self.brief;
        let goal = format!("Goal · {}", b.goal);
        let mut contract = format!(
            "Allowed paths · {}",
            serde_json::to_string(&b.allowed_paths)?
        );
        for (label, items) in [("Non-goals", &b.non_goals), ("Acceptance", &b.acceptance)] {
            if !items.is_empty() {
                contract.push_str(&format!("\n{label} · {}", serde_json::to_string(items)?));
            }
        }
        if let Some(swa) = &b.swa {
            contract.push_str(&format!("\nTicket · {swa}"));
        }
        if let Some(profile) = &b.verification {
            contract.push_str(&format!("\nProfile · {profile}"));
        }
        let [checks, attempts, rules, paths] = self.evidence(store, warnings);
        Ok(render(
            [goal, contract, checks, attempts, rules, paths],
            budget,
        ))
    }

    pub fn writer(&self, store: &mut Store, warnings: &mut Vec<String>) -> String {
        // The full JSON brief precedes these hints in the writer prompt.
        render(self.evidence(store, warnings), DEFAULT_BUDGET).text
    }

    fn evidence(&self, store: &mut Store, warnings: &mut Vec<String>) -> [String; 4] {
        let mut section = |title: &str, result: Result<String>| {
            result.unwrap_or_else(|e| {
                let message = format!("{title} · unavailable ({e:#})");
                warnings.push(message.clone());
                message
            })
        };
        let terms = files::terms(&self.brief.goal);
        let history = self.history(store);
        let rows = || history.as_deref().map_err(|e| anyhow::anyhow!("{e:#}"));
        [
            section("Last verification", rows().and_then(checks)),
            section("Previous attempts", rows().and_then(attempts)),
            section("Conventions", self.conventions(&terms)),
            section("Relevant files", files::relevant(store, self, &terms)),
        ]
    }

    fn conventions(&self, terms: &files::Terms) -> Result<String> {
        let path = self
            .project
            .join("midas.toml")
            .to_string_lossy()
            .replace('\\', "/");
        // Standalone previews also work in repos without midas.toml. A job,
        // however, always had a policy at admission. Never guess its pin.
        let manifest = if self.job.is_none()
            && workspace::git(
                self.repo,
                &["--literal-pathspecs", "ls-tree", self.policy, "--", &path],
            )?
            .is_empty()
        {
            None
        } else {
            Some(
                workspace::git(self.repo, &["show", &format!("{}:{path}", self.policy)])
                    .context("cannot read committed context policy")?,
            )
        };
        let parsed: Manifest = manifest
            .as_deref()
            .map(toml::from_str)
            .transpose()?
            .unwrap_or_default();
        let version = parsed.stamp_version(env!("CARGO_PKG_VERSION"));
        let registry = Registry::at_version(version)?
            .with_context(|| format!("standard {version} is not embedded"))?;
        let mut rules = registry
            .conventions
            .into_iter()
            .filter(|c| crate::cmd::check::applicable(c, &parsed, manifest.is_some()))
            .map(|c| {
                let text = format!("{} {}", c.id, c.title);
                let score = files::matches(&text, terms) * 4
                    + if c.stack.is_some() {
                        2
                    } else {
                        usize::from(c.layer == "agent")
                    };
                (std::cmp::Reverse(score), text)
            })
            .collect::<Vec<_>>();
        rules.sort();
        let mut section = format!("Conventions · {version}");
        for (_, rule) in rules.into_iter().take(8) {
            section.push_str(&format!("\n- {rule}"));
        }
        Ok(section)
    }

    fn history(&self, store: &mut Store) -> Result<Vec<SqliteRow>> {
        // Attempt snapshots do not change at acceptance. Attach the human outcome
        // only to the final attempt. Include the last checks even after many retries.
        let rows = store.rt.block_on(
            sqlx::query(
                "WITH history AS (
               SELECT a.job,a.number,a.rowid AS seq,a.document AS doc,
                   CASE WHEN a.number=j.document->>'$.attempt' THEN o.accepted END AS accepted,
                   o.reason AS outcome
               FROM attempts a JOIN jobs j ON j.id=a.job LEFT JOIN outcomes o ON o.job=a.job
               WHERE a.document->>'$.status' != 'running' AND
                (a.job=? OR a.document->>'$.task.id'=? OR
                 (a.document->>'$.brief.swa'=? AND a.document->>'$.repository'=?
                   AND a.document->>'$.project'=?))
             )
             SELECT job,number,doc->>'$.agent' AS agent,doc->>'$.status' AS status,
                doc->>'$.reason' AS reason,doc->>'$.checks' AS checks,
                doc->>'$.changed_paths' AS paths,accepted,outcome FROM history
             WHERE seq IN (SELECT seq FROM history ORDER BY seq DESC LIMIT 8)
                OR seq=(SELECT max(seq) FROM history WHERE json_array_length(doc,'$.checks')>0)
             ORDER BY seq DESC",
            )
            .bind(self.job)
            .bind(self.task)
            .bind(self.brief.swa.as_deref().filter(|_| self.task.is_none()))
            .bind(self.repo.to_str())
            .bind(self.project.to_str())
            .fetch_all(&mut store.db),
        )?;
        Ok(rows)
    }
}

fn checks(rows: &[SqliteRow]) -> Result<String> {
    for row in rows {
        let results: Vec<Check> = serde_json::from_str(row.try_get("checks")?)?;
        if !results.is_empty() {
            let label = label(row)?;
            let lines = results
                .into_iter()
                .map(|check| {
                    format!(
                        "{label} · exit {} · {} ({} ms)",
                        check.exit_code, check.command, check.duration_ms
                    )
                })
                .collect();
            return Ok(list("Last verification", lines));
        }
    }
    Ok("Last verification · none".into())
}

fn label(row: &SqliteRow) -> Result<String> {
    Ok(format!(
        "{} #{}",
        row.try_get::<&str, _>("job")?,
        row.try_get::<i64, _>("number")?
    ))
}

fn attempts(rows: &[SqliteRow]) -> Result<String> {
    let mut attempts = vec![];
    // The query may return a ninth row solely for its checks.
    for row in rows.iter().take(8) {
        let label = label(row)?;
        let (status, reason) = match row.try_get::<Option<bool>, _>("accepted")? {
            Some(accepted) => (
                if accepted { "accepted" } else { "rejected" },
                row.try_get::<&str, _>("outcome")?,
            ),
            None => (row.try_get("status")?, row.try_get("reason")?),
        };
        let agent: &str = row.try_get("agent")?;
        let paths: &str = row.try_get("paths")?;
        attempts.push(format!("{label} · {agent} · {status} · {reason} · {paths}"));
    }
    Ok(list("Previous attempts", attempts))
}

fn list(title: &str, lines: Vec<String>) -> String {
    if lines.is_empty() {
        format!("{title} · none")
    } else {
        format!("{title}\n- {}", lines.join("\n- "))
    }
}

/// Keep the last writer's evidence independent of optional repository hints.
/// Separate shares keep a long answer from hiding a failing command or vice versa.
pub(super) fn handoff(job: &Job) -> String {
    let failed = job
        .checks
        .iter()
        .filter(|c| c.exit_code != 0)
        .map(|c| format!("Failed check · exit {} · {}", c.exit_code, c.command))
        .collect::<Vec<_>>()
        .join("\n");
    render(
        [
            format!("Attempt {} · {} · {}", job.attempt, job.agent, job.reason),
            failed,
            format!("Answer · {}", job.answer),
        ],
        1536,
    )
    .text
}

// Split space fairly between sections and redistribute unused space. Reserve
// the output writer's trailing newline so even raw stdout stays inside budget.
fn render<const N: usize>(sections: [String; N], budget: u32) -> Report {
    let capacity = budget as usize * 4 - 1;
    let mut limits = [0usize; N];
    if capacity < 100 {
        // Prefer a readable prefix over fragments of multiple headings.
        let mut left = capacity;
        for (limit, section) in limits.iter_mut().zip(&sections) {
            *limit = section.len().min(left);
            left = left.saturating_sub(*limit + 1);
        }
    } else {
        let mut remaining = capacity - (N - 1);
        let mut order: [usize; N] = std::array::from_fn(|i| i);
        order.sort_by_key(|&i| sections[i].len());
        for (n, i) in order.into_iter().enumerate() {
            limits[i] = sections[i].len().min(remaining / (N - n));
            remaining -= limits[i];
        }
    }
    let mut text = String::new();
    let mut truncated = false;
    for (section, limit) in sections.iter().zip(limits) {
        let end = section.floor_char_boundary(limit);
        if end < section.len() {
            truncated = true;
        }
        if end > 0 {
            if !text.is_empty() {
                text.push('\n');
            }
            if end < section.len() && end >= 6 {
                text.push_str(&section[..section.floor_char_boundary(end - 3)]);
                text.push('…');
            } else {
                text.push_str(&section[..end]);
            }
        }
    }
    Report {
        budget,
        estimated_tokens: text.len().div_ceil(4),
        truncated,
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_cover_every_utf8_boundary_and_the_output_newline() {
        let sections = [
            "Goal · 🦀".repeat(53),
            "contract".into(),
            "verify".into(),
            "attempts".into(),
            "rules".into(),
            "files".into(),
        ];
        for n in 1..=250 {
            let r = render(sections.clone(), n);
            assert_eq!(r.estimated_tokens, r.text.len().div_ceil(4));
            assert!(r.text.len() < n as usize * 4);
            assert_eq!(r.text, render(sections.clone(), n).text);
            assert_eq!(r.truncated, sections.join("\n").len() >= n as usize * 4);
            if n >= 26 {
                assert!(r.text.ends_with("verify\nattempts\nrules\nfiles"));
            }
        }
        assert_eq!(render(sections.clone(), 1).text, "Goa");
        assert_eq!(render(sections.clone(), 1000).text, sections.join("\n"));
    }
}
