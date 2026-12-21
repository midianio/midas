//! Shared Git project identity. Only task and job writers register aliases.
use super::{expected, workspace, Store};
use crate::{
    agent::config::Env,
    core::{CliError, Ctx},
    flow::instance::Repo,
};
use anyhow::{ensure, Context, Result};
use sqlx::{Connection, SqliteConnection};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

// Keep aliases in state, never in the checkout. On filesystems with birth times
// the Git directory survives a same-filesystem rename without confusing reused inodes.
fn identity(primary: &Path, rel: &Path) -> Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = primary.join(".git").metadata()?;
        if let Ok(birth) = meta.created() {
            return Ok(format!(
                "{}:{}:{}:{}",
                meta.dev(),
                meta.ino(),
                birth.duration_since(std::time::UNIX_EPOCH)?.as_nanos(),
                rel.display()
            ));
        }
    }
    Ok(primary.join(rel).display().to_string())
}

pub(super) struct Project {
    pub path: PathBuf,
    pub relative: PathBuf,
    pub repositories: Vec<PathBuf>,
    aliases: Vec<(String, String)>,
}

impl Project {
    pub fn current(ctx: &Ctx, env: &Env, root: Option<&Path>) -> Result<Option<Self>, CliError> {
        let cwd = crate::manifest::resolve_root(&ctx.global)?.canonicalize()?;
        Self::at(ctx, env, &cwd, root)
    }

    pub fn at(
        ctx: &Ctx,
        env: &Env,
        cwd: &Path,
        root: Option<&Path>,
    ) -> Result<Option<Self>, CliError> {
        let Ok(repo) = Repo::at(cwd) else {
            return Ok(None);
        };
        let rel = cwd.strip_prefix(&repo.toplevel).map_err(CliError::tool)?;
        let local = workspace::local(&repo, rel, env).map_err(expected)?;
        Self::new(ctx, &repo, rel, &local.config.jobs.sibling_clones, root).map(Some)
    }

    pub fn new(
        ctx: &Ctx,
        repo: &Repo,
        rel: &Path,
        siblings: &[PathBuf],
        root: Option<&Path>,
    ) -> Result<Self, CliError> {
        let mut repositories = Vec::new();
        let paths = if siblings
            .iter()
            .any(|p| p.canonicalize().ok().as_ref() == Some(&repo.main_worktree))
        {
            siblings
        } else {
            std::slice::from_ref(&repo.main_worktree)
        };
        let mut aliases = vec![];
        for path in paths {
            let primary = path.canonicalize();
            let current = primary.as_ref().ok() == Some(&repo.main_worktree);
            let resolved = primary
                .map_err(anyhow::Error::from)
                .and_then(|primary| {
                    let alias = identity(&primary, rel)?;
                    Ok((primary, alias))
                })
                .with_context(|| format!("cannot resolve project checkout {}", path.display()));
            let (primary, alias) = match resolved {
                Ok(pair) => pair,
                Err(e) if root.is_none() && !current => {
                    ctx.out.warn(format!("skipping unavailable sibling: {e:#}"));
                    continue;
                }
                Err(e) => return Err(expected(e)),
            };
            if root.is_some_and(|p| p.starts_with(&primary) || p.starts_with(&repo.toplevel)) {
                return Err(CliError::usage(
                    "job and task state must be outside the worktree",
                ));
            }
            let legacy = primary
                .join(rel)
                .into_os_string()
                .into_string()
                .map_err(|_| CliError::usage("expected a UTF-8 project path"))?;
            repositories.push(primary);
            aliases.push((alias, legacy));
        }

        let mut path = repo.main_worktree.clone();
        if !rel.as_os_str().is_empty() {
            path.push(rel);
        }
        Ok(Self {
            path,
            relative: rel.to_owned(),
            repositories,
            aliases,
        })
    }

    /// Legacy databases may predate task aliases. Never migrate for stats or routing.
    pub fn lookup(&self, store: &mut Store) -> Result<BTreeSet<String>> {
        store.rt.block_on(async {
            let mut tx = store.db.begin().await?;
            let tables: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('project_history','task_projects','tasks')"
            ).fetch_all(&mut *tx).await?;
            let schema = Schema {
                aliases: tables.iter().any(|t| t == "task_projects"),
                history: tables.iter().any(|t| t == "project_history"),
            };
            let mut keys = if !tables.iter().any(|t| t == "tasks") {
                BTreeSet::new()
            } else {
                self.existing(&mut tx, schema).await?.keys
            };
            if schema.history {
                let retired: Vec<String> = sqlx::query_scalar(
                    "SELECT retired FROM project_history WHERE project IN (SELECT value FROM json_each(?))"
                ).bind(serde_json::to_string(&keys)?).fetch_all(&mut *tx).await?;
                keys.extend(retired);
            }
            tx.commit().await?;
            Ok(keys)
        })
    }

    async fn existing(&self, db: &mut SqliteConnection, schema: Schema) -> Result<Existing> {
        let mut keys = BTreeSet::new();
        for ((alias, legacy), repo) in self.aliases.iter().zip(&self.repositories) {
            // Before aliases, v3 task jobs used the full project path.
            if let Some(key) =
                sqlx::query_scalar::<_, String>("SELECT project FROM tasks WHERE project=? LIMIT 1")
                    .bind(legacy)
                    .fetch_optional(&mut *db)
                    .await?
            {
                keys.insert(key);
            }
            if !schema.aliases {
                continue;
            }
            let registered: Option<String> =
                sqlx::query_scalar("SELECT project FROM task_projects WHERE identity=?")
                    .bind(alias)
                    .fetch_optional(&mut *db)
                    .await?;
            let missing = registered.is_none();
            keys.extend(registered);
            // A re-clone loses its identity. A v4 merge could also overwrite
            // the alias, leaving job-only keys with no remaining owner. Never
            // override another registered project's key just because paths match.
            let candidates: Vec<(String, String)> = sqlx::query_as(
                "SELECT DISTINCT document->>'$.project_key', document->>'$.policy_sha'
                 FROM jobs WHERE json_valid(document) AND document->>'$.repository'=?
                 AND coalesce(document->>'$.project','')=?
                 AND document->>'$.project_key' IS NOT NULL
                 AND document->>'$.policy_sha' IS NOT NULL
                 AND (? OR (
                     NOT EXISTS (SELECT 1 FROM task_projects WHERE project=jobs.document->>'$.project_key')
                     AND NOT EXISTS (SELECT 1 FROM tasks WHERE project=jobs.document->>'$.project_key')
                 ))",
            )
            .bind(repo.to_str())
            .bind(self.relative.to_str())
            .bind(missing)
            .fetch_all(&mut *db)
            .await?;
            for (key, sha) in candidates {
                let current = if schema.history {
                    sqlx::query_scalar("SELECT project FROM project_history WHERE retired=?")
                        .bind(&key)
                        .fetch_optional(&mut *db)
                        .await?
                } else {
                    None
                };
                if !missing && current.is_some() {
                    continue;
                }
                let key = current.unwrap_or(key);
                if !keys.contains(&key)
                    && matches!(sha.len(), 40 | 64)
                    && sha.bytes().all(|b| b.is_ascii_hexdigit())
                    && workspace::git(repo, &["cat-file", "-e", &format!("{sha}^{{commit}}")])
                        .is_ok()
                {
                    keys.insert(key);
                }
            }
        }
        let graphs: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT project FROM tasks WHERE project IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&keys)?)
        .fetch_all(&mut *db)
        .await?;
        ensure!(
            graphs.len() <= 1,
            "sibling checkouts have distinct task projects {graphs:?}, check sibling_clones"
        );
        Ok(Existing {
            graph: graphs.into_iter().next(),
            keys,
        })
    }

    pub fn register(&self, store: &mut Store) -> Result<String> {
        store.rt.block_on(async {
            let mut tx = store.db.begin_with("BEGIN IMMEDIATE").await?;
            let Existing { graph, keys } = self
                .existing(
                    &mut tx,
                    Schema {
                        aliases: true,
                        history: true,
                    },
                )
                .await?;
            let key = match graph.or_else(|| keys.first().cloned()) {
                Some(key) => key,
                None => {
                    sqlx::query_scalar("SELECT lower(hex(randomblob(16)))")
                        .fetch_one(&mut *tx)
                        .await?
                }
            };
            // Flatten prior merges. The old key remains valid even if a running
            // writer later publishes another snapshot under that key.
            for retired in keys.iter().filter(|k| **k != key) {
                for sql in [
                    "UPDATE task_projects SET project=? WHERE project=?",
                    "UPDATE project_history SET project=? WHERE project=?",
                    "INSERT INTO project_history(project,retired) VALUES(?,?)",
                ] {
                    sqlx::query(sql)
                        .bind(&key)
                        .bind(retired)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            for (alias, _) in &self.aliases {
                sqlx::query(
                    "INSERT INTO task_projects VALUES(?,?) ON CONFLICT(identity) DO NOTHING",
                )
                .bind(alias)
                .bind(&key)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(key)
        })
    }
}

#[derive(Clone, Copy)]
struct Schema {
    aliases: bool,
    history: bool,
}

struct Existing {
    graph: Option<String>,
    keys: BTreeSet<String>,
}
