//! Shared Git project identity. Only task and job writers register aliases.
use super::{expected, workspace, Store};
use crate::{
    agent::config::Env,
    core::{CliError, Ctx},
    flow::instance::Repo,
};
use anyhow::{ensure, Context, Result};
use sqlx::{Connection, SqliteConnection};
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
        let Ok(repo) = Repo::at(&cwd) else {
            return Ok(None);
        };
        let rel = cwd.strip_prefix(&repo.toplevel).map_err(CliError::tool)?;
        let local = workspace::local(&repo, rel, env).map_err(expected)?;
        Self::new(&repo, rel, &local.config.jobs.sibling_clones, root).map(Some)
    }

    pub fn new(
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
            let primary = path
                .canonicalize()
                .with_context(|| format!("cannot resolve project checkout {}", path.display()))
                .map_err(expected)?;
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
            let alias = identity(&primary, rel)
                .with_context(|| format!("identify project checkout {}", primary.display()))
                .map_err(expected)?;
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
    pub fn lookup(&self, store: &mut Store) -> Result<Option<String>> {
        store.rt.block_on(async {
            let mut tx = store.db.begin().await?;
            let tables: Vec<String> = sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type='table' AND name IN ('task_projects','tasks')"
            ).fetch_all(&mut *tx).await?;
            let key = match tables.len() {
                2 => self.existing(&mut tx).await?,
                1 => {
                    // Before aliases, v3 task jobs used the full project path.
                    let paths: Vec<_> = self.aliases.iter().map(|(_,path)|path).collect();
                    sqlx::query_scalar("SELECT DISTINCT project FROM tasks
                        WHERE project IN (SELECT value FROM json_each(?))")
                        .bind(serde_json::to_string(&paths)?)
                        .fetch_optional(&mut *tx).await?
                }
                _ => None,
            };
            tx.commit().await?;
            Ok(key)
        })
    }

    async fn existing(&self, db: &mut SqliteConnection) -> Result<Option<String>> {
        let mut keys = std::collections::BTreeSet::<String>::new();
        let mut previous = None;
        for (alias, legacy) in &self.aliases {
            // Recognize pre-alias v3 tasks. Never silently combine independent graphs.
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT project FROM task_projects WHERE identity=? AND project IN (SELECT project FROM tasks)
                 UNION SELECT project FROM tasks WHERE project=?",
            )
            .bind(alias)
            .bind(legacy)
            .fetch_all(&mut *db)
            .await?;
            keys.extend(rows);
            if previous.is_none() {
                previous = sqlx::query_scalar("SELECT project FROM task_projects WHERE identity=?")
                    .bind(alias)
                    .fetch_optional(&mut *db)
                    .await?;
            }
        }
        ensure!(
            keys.len() <= 1,
            "sibling checkouts have distinct task projects {keys:?}, check sibling_clones"
        );

        Ok(keys.pop_first().or(previous))
    }

    pub fn register(&self, store: &mut Store) -> Result<String> {
        store.rt.block_on(async {
            let mut tx = store.db.begin_with("BEGIN IMMEDIATE").await?;
            let key = match self.existing(&mut tx).await? {
                Some(key) => key,
                None => {
                    sqlx::query_scalar("SELECT lower(hex(randomblob(16)))")
                        .fetch_one(&mut *tx)
                        .await?
                }
            };
            for (alias, _) in &self.aliases {
                sqlx::query(
                    "INSERT INTO task_projects VALUES(?,?)
                     ON CONFLICT(identity) DO UPDATE SET project=excluded.project
                     WHERE task_projects.project != excluded.project",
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
