//! Managed `.env.local` block injection. Replaces a marker-delimited region without touching
//! anything the user wrote outside it. Markers default to `# >>> midas >>>` (set `[flow] env_marker`).

use super::config::FlowConfig;
use super::git;
use anyhow::Result;
use std::path::{Path, PathBuf};

fn markers(cfg: &FlowConfig) -> (String, String) {
    (
        format!("# >>> {} >>>", cfg.env_marker),
        format!("# <<< {} <<<", cfg.env_marker),
    )
}

fn api_env_path(cfg: &FlowConfig) -> Result<PathBuf> {
    Ok(git::repo_root()?.join(&cfg.api_env_local))
}

fn block(cfg: &FlowConfig) -> String {
    let (begin, end) = markers(cfg);
    format!(
        "{begin}\nMYSQL_DATABASE_URL={}\n{end}\n",
        cfg.local_db_url()
    )
}

/// Find the byte range of the managed block (markers inclusive, plus a trailing newline) in `text`.
fn block_span(cfg: &FlowConfig, text: &str) -> Option<(usize, usize)> {
    let (begin, end) = markers(cfg);
    let start = text.find(&begin)?;
    let end_marker = text[start..].find(&end)? + start;
    let mut stop = end_marker + end.len();
    if text[stop..].starts_with('\n') {
        stop += 1;
    }
    Some((start, stop))
}

/// Replace (or append) the managed block with a `MYSQL_DATABASE_URL` pointing at the local tunnel.
pub fn write_api_env_local(cfg: &FlowConfig) -> Result<()> {
    write_api_env_at(cfg, &api_env_path(cfg)?)
}

/// `write_api_env_local` for a checkout other than the current one (a new worktree).
pub fn write_api_env_in(cfg: &FlowConfig, worktree: &Path) -> Result<()> {
    write_api_env_at(cfg, &worktree.join(&cfg.api_env_local))
}

fn write_api_env_at(cfg: &FlowConfig, p: &Path) -> Result<()> {
    let new_block = block(cfg);

    let existing = match std::fs::read_to_string(p) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(p, new_block)?;
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };

    let next = if let Some((s, e)) = block_span(cfg, &existing) {
        format!("{}{}{}", &existing[..s], new_block, &existing[e..])
    } else {
        let trimmed = existing.trim_end_matches([' ', '\t', '\r', '\n']);
        format!("{trimmed}\n{new_block}")
    };
    std::fs::write(p, next)?;
    Ok(())
}

/// Remove the managed block, leaving everything else; collapse 3+ blank lines to 2.
pub fn clear_api_env_local(cfg: &FlowConfig) -> Result<()> {
    let p = api_env_path(cfg)?;
    let existing = match std::fs::read_to_string(&p) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let stripped = match block_span(cfg, &existing) {
        Some((s, e)) => format!("{}{}", &existing[..s], &existing[e..]),
        None => existing,
    };
    let collapsed = collapse_blank_lines(&stripped);
    std::fs::write(&p, collapsed)?;
    Ok(())
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut newline_run = 0;
    for c in s.chars() {
        if c == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                out.push(c);
            }
        } else {
            newline_run = 0;
            out.push(c);
        }
    }
    out
}

/// Pull the Vercel **Development** environment into `cfg.env_file` at `worktree`. Development only
/// by design: a local checkout never gets Preview or Production secrets this way. A worktree with no
/// `.vercel` link borrows the link files from `link_from` (the main checkout). The managed DB block
/// is rewritten afterwards when it lives in the same file, since the pull replaces the file.
pub fn vercel_pull(cfg: &FlowConfig, worktree: &Path, link_from: &Path) -> Result<PathBuf> {
    if crate::proc::on_path("vercel").is_none() {
        anyhow::bail!("vercel CLI not found — install it (`bun add -g vercel`) and `vercel login`");
    }
    copy_vercel_link(link_from, worktree)?;
    if !is_linked(worktree) {
        anyhow::bail!(
            "{} is not linked to a Vercel project — run `vercel link` there first",
            worktree.display()
        );
    }
    let target = worktree.join(&cfg.env_file);
    let status = std::process::Command::new("vercel")
        .args([
            "env",
            "pull",
            &cfg.env_file,
            "--environment=development",
            "--yes",
        ])
        .current_dir(worktree)
        .status()
        .map_err(|e| anyhow::anyhow!("vercel: {e}"))?;
    if !status.success() {
        anyhow::bail!(
            "vercel env pull exited with status {}",
            status.code().unwrap_or(-1)
        );
    }
    if cfg.env_file == cfg.api_env_local {
        write_api_env_in(cfg, worktree)?;
    }
    Ok(target)
}

/// A project link (`vercel link`) or a repo link (`vercel link --repo`, `repo.json`).
fn is_linked(dir: &Path) -> bool {
    let v = dir.join(".vercel");
    v.join("project.json").exists() || v.join("repo.json").exists()
}

/// Copy `.vercel/*.json` (the link, not cached env or build output) when `to` has none.
fn copy_vercel_link(from: &Path, to: &Path) -> Result<()> {
    let src = from.join(".vercel");
    let dst = to.join(".vercel");
    if from == to || is_linked(to) || !is_linked(from) {
        return Ok(());
    }
    std::fs::create_dir_all(&dst)?;
    for entry in std::fs::read_dir(&src)?.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "json") && path.is_file() {
            std::fs::copy(&path, dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vercel_link_copies_only_json() {
        let main = tempfile::tempdir().unwrap();
        let wt = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(main.path().join(".vercel")).unwrap();
        std::fs::write(main.path().join(".vercel/repo.json"), "{}").unwrap();
        std::fs::write(
            main.path().join(".vercel/.env.production.local"),
            "SECRET=1",
        )
        .unwrap();
        copy_vercel_link(main.path(), wt.path()).unwrap();
        assert!(wt.path().join(".vercel/repo.json").exists());
        assert!(!wt.path().join(".vercel/.env.production.local").exists());
    }

    #[test]
    fn env_block_written_into_another_worktree() {
        let wt = tempfile::tempdir().unwrap();
        let cfg = FlowConfig {
            port: 3319,
            api_env_local: ".env".into(),
            ..FlowConfig::default()
        };
        std::fs::write(wt.path().join(".env"), "KEEP=1\n").unwrap();
        write_api_env_in(&cfg, wt.path()).unwrap();
        let text = std::fs::read_to_string(wt.path().join(".env")).unwrap();
        assert!(text.starts_with("KEEP=1\n"));
        assert!(text.contains("127.0.0.1:3319"));
    }
}
