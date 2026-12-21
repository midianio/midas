//! Count jobs once. Attempts hold per-run timings, but usage in jobs is cumulative.
use super::{project::Project, retention::WINDOW, CallUsage, Store};
use crate::agent::{
    classify::{classify, Task},
    config::Env,
    usage::Tokens,
    AgentId,
};
use crate::core::{exit::CliResult, CliError, Ctx};
use anyhow::Result;
use serde::Serialize;
use sqlx::{sqlite::SqliteRow, Row};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
enum Dimension {
    Agent,
    Category,
}

#[derive(clap::Args)]
pub struct Args {
    /// Group by agent, category, or both (comma-separated).
    #[arg(
        long,
        value_enum,
        value_delimiter = ',',
        default_value = "agent,category"
    )]
    by: Vec<Dimension>,
}

#[derive(Default, Serialize)]
struct Group {
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<AgentId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<Task>,
    jobs: u64,
    accepted: u64,
    rejected: u64,
    test_failures: u64,
    scope_drift: u64,
    metered_accepted: u64,
    ms_per_accepted: Option<f64>,
    tokens_per_accepted: Option<f64>,
    #[serde(skip)]
    ms: u128,
    #[serde(skip)]
    tokens: u128,
}

fn key(row: &SqliteRow) -> Result<(AgentId, Task)> {
    let agent = serde_json::from_str(row.try_get("agent")?)?;
    let category = match row.try_get::<Option<&str>, _>("category")? {
        Some(json) if json != "null" => serde_json::from_str(json)?,
        _ => classify(row.try_get("goal")?, "").task,
    };
    Ok((agent, category))
}

fn total_tokens(calls: &[CallUsage]) -> Option<u128> {
    if calls.is_empty() {
        return None;
    }
    calls
        .iter()
        .map(|call| match call.tokens {
            Tokens::Reported {
                input_tokens,
                output_tokens,
                ..
            } => Some(u128::from(input_tokens) + u128::from(output_tokens)),
            Tokens::Unknown => None,
        })
        .sum()
}

impl Group {
    fn add(&mut self, row: &SqliteRow) -> Result<()> {
        self.test_failures += row.try_get::<i64, _>("failures")? as u64;
        self.scope_drift += row.try_get::<i64, _>("drift")? as u64;
        if !row.try_get::<bool, _>("final_writer")? {
            return Ok(());
        }
        self.jobs += 1;
        match row.try_get::<Option<bool>, _>("accepted")? {
            Some(true) => {
                self.accepted += 1;
                self.ms += row.try_get::<i64, _>("ms")? as u128;
                let usage: Vec<CallUsage> = serde_json::from_str(row.try_get("usage")?)?;
                if let Some(tokens) = total_tokens(&usage) {
                    self.tokens += tokens;
                    self.metered_accepted += 1;
                }
            }
            Some(false) => self.rejected += 1,
            None => {}
        }
        Ok(())
    }

    fn finish(mut self) -> Self {
        if self.accepted > 0 {
            self.ms_per_accepted = Some(self.ms as f64 / self.accepted as f64);
            if self.accepted == self.metered_accepted {
                self.tokens_per_accepted = Some(self.tokens as f64 / self.accepted as f64);
            }
        }
        self
    }

    fn line(&self, by: &[Dimension]) -> String {
        let name = by
            .iter()
            .map(|d| match d {
                Dimension::Agent => self.agent.unwrap().as_str(),
                Dimension::Category => self.category.unwrap().as_str(),
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let mean =
            |value: Option<f64>| value.map_or_else(|| "unknown".into(), |n| format!("{n:.1}"));
        format!("{name} · jobs {} · accepted {} · rejected {} · {} ms/accepted · {} tokens/accepted · test failures {} · scope drift {}",
            self.jobs,self.accepted,self.rejected,mean(self.ms_per_accepted),mean(self.tokens_per_accepted),self.test_failures,self.scope_drift)
    }
}

// Prefer the durable project key, including the key on pre-v4 task jobs.
// Only keyless legacy jobs may match by primary checkout AND relative project.
// A missing repository never acts as a wildcard.
const SCOPED: &str = "WITH scoped AS (
    SELECT * FROM jobs WHERE CASE
        WHEN coalesce(document->>'$.project_key',document->>'$.task.project') IS NOT NULL
        THEN coalesce(document->>'$.project_key',document->>'$.task.project') IN (SELECT value FROM json_each(?))
        ELSE document->>'$.repository' IN (SELECT value FROM json_each(?))
            AND coalesce(document->>'$.project','')=?
    END
)";

fn scoped_query<'a>(
    sql: &'a str,
    store: &mut Store,
    project: &'a Project,
) -> Result<sqlx::query::Query<'a, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'a>>> {
    Ok(sqlx::query(sql)
        .bind(serde_json::to_string(&project.lookup(store)?)?)
        .bind(serde_json::to_string(&project.repositories)?)
        .bind(project.relative.to_str()))
}

fn groups(store: &mut Store, project: &Project, by: &[Dimension]) -> Result<Vec<Group>> {
    // Keep one row per contributing writer. Only the final writer receives
    // the verdict, cumulative usage and elapsed time across all attempts.
    let sql = format!("{SCOPED}, effort AS (
               SELECT job, document->'$.agent' AS agent,
                 sum(sum(document->>'$.duration_ms')) OVER (PARTITION BY job) AS ms,
                 sum(EXISTS(SELECT 1 FROM json_each(document,'$.checks') WHERE value->>'$.exit_code' != 0)) AS failures,
                 sum(json_array_length(document,'$.scope_drift')>0) AS drift
               FROM attempts WHERE job IN (SELECT id FROM scoped) GROUP BY job, agent
             )
             SELECT e.agent, j.document->'$.category' AS category,
               j.document->>'$.brief.goal' AS goal, coalesce(j.document->'$.usage','[]') AS usage,
               e.agent = (j.document->'$.agent') AS final_writer,
               o.accepted, e.ms, e.failures, e.drift
             FROM scoped j JOIN effort e ON e.job=j.id LEFT JOIN outcomes o ON o.job=j.id
             WHERE j.document->>'$.status'!='running'
               AND (e.agent = (j.document->'$.agent') OR e.failures > 0 OR e.drift > 0)");
    let query = scoped_query(&sql, store, project)?;
    let rows = store.rt.block_on(query.fetch_all(&mut store.db))?;
    let mut groups = BTreeMap::new();
    for row in rows {
        let (agent, category) = key(&row)?;
        let parts = by
            .iter()
            .map(|d| match d {
                Dimension::Agent => agent.as_str(),
                Dimension::Category => category.as_str(),
            })
            .collect::<Vec<_>>();
        groups
            .entry(parts)
            .or_insert_with(|| Group {
                agent: by.contains(&Dimension::Agent).then_some(agent),
                category: by.contains(&Dimension::Category).then_some(category),
                ..Group::default()
            })
            .add(&row)?;
    }
    Ok(groups.into_values().map(Group::finish).collect())
}

pub fn show(ctx: &Ctx, args: Args) -> CliResult {
    let by = args.by;
    if by.len() > 2 || (by.len() == 2 && by[0] == by[1]) {
        return Err(CliError::usage("choose agent and/or category once each"));
    }
    let env = Env::from_process();
    let project = Project::current(ctx, &env, None)?
        .ok_or_else(|| CliError::usage("stats requires a Git project (use --root)"))?;
    let groups = match Store::read_only(&env)? {
        Some(mut store) => groups(&mut store, &project, &by)?,
        None => vec![],
    };
    ctx.out.data(
        &serde_json::json!({"project":project.path,"by":by,"groups":groups}),
        |_| {
            let body = if groups.is_empty() {
                "No finished jobs.".into()
            } else {
                groups
                    .iter()
                    .map(|g| g.line(&by))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            format!("Project · {}\n{body}", project.path.display())
        },
    );
    Ok(())
}

pub(in crate::cmd) fn prompt_learning(
    ctx: &Ctx,
    env: &Env,
    workspace: &std::path::Path,
    category: Task,
) -> (
    Option<std::path::PathBuf>,
    BTreeMap<AgentId, crate::agent::route::Outcomes>,
) {
    match Project::at(ctx, env, workspace, None) {
        Ok(Some(project)) => {
            let data = learning(ctx, env, &project, category);
            (Some(project.path), data)
        }
        Ok(None) => (None, BTreeMap::new()),
        Err(e) => {
            ctx.out
                .warn(format!("project unavailable, using static affinities: {e}"));
            (None, BTreeMap::new())
        }
    }
}

/// Prefer a short read-only query over collecting timing and usage for every route.
/// Only explicit final decisions qualify, never preflight blocks or retries.
pub(super) fn learning(
    ctx: &Ctx,
    env: &Env,
    project: &Project,
    category: Task,
) -> BTreeMap<AgentId, crate::agent::route::Outcomes> {
    match decisions(env, project, category) {
        Ok(data) => data,
        Err(e) => {
            ctx.out.warn(format!(
                "outcome history unavailable, using static affinities: {e:#}"
            ));
            BTreeMap::new()
        }
    }
}

fn decisions(
    env: &Env,
    project: &Project,
    category: Task,
) -> Result<BTreeMap<AgentId, crate::agent::route::Outcomes>> {
    let mut data = BTreeMap::new();
    let Some(mut store) = Store::read_only(env)? else {
        return Ok(data);
    };
    // The outcome and final jobs.updated timestamp commit together.
    let sql = format!("{SCOPED}
        SELECT j.document->'$.agent' AS agent,j.document->'$.category' AS category,
            CASE WHEN j.document->>'$.category' IS NULL THEN j.document->>'$.brief.goal' END AS goal,
            sum(o.accepted) AS accepted,count(*) AS decided
         FROM outcomes o JOIN scoped j ON j.id=o.job
         WHERE coalesce(j.document->>'$.category',?)=?
           AND j.updated >= unixepoch()-?
           AND (o.accepted OR o.revision != 'unknown')
           AND coalesce(json_array_length(j.document,'$.contributors'), 1) <= 1
         GROUP BY 1,2,3");
    let query = scoped_query(&sql, &mut store, project)?
        .bind(category.as_str())
        .bind(category.as_str())
        .bind(WINDOW);
    let rows = store.rt.block_on(query.fetch_all(&mut store.db))?;
    for row in rows {
        let (agent, task) = key(&row)?;
        if task == category {
            let sample = data
                .entry(agent)
                .or_insert_with(crate::agent::route::Outcomes::default);
            sample.accepted += u64::try_from(row.try_get::<i64, _>("accepted")?)?;
            sample.decided += u64::try_from(row.try_get::<i64, _>("decided")?)?;
        }
    }
    Ok(data)
}
