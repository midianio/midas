//! `midas sync` — materialize the version-stamped managed block into the repo's `AGENTS.md`.
//! The file is required (AGT-0001). Only the delimited region is touched; project content is
//! untouched. `--check` reports drift (missing/stale block) without writing — exit 2 on drift.
//!
//! Sync also owns the repo's **managed ignores**: per-person files midas reads but that must
//! never be committed (`midas.local.toml`). In a git repo it appends any missing entry to the
//! root `.gitignore` — the same mechanism reaches `adopt` and `doctor --fix`.

use crate::core::exit::{CliError, CliResult};
use crate::core::Ctx;
use crate::manifest::Manifest;
use crate::registry::Registry;
use serde::Serialize;
use serde_json::json;

/// Files AGT-0001 requires: the managed block must be present and current.
pub(crate) const REQUIRED_TARGETS: &[&str] = &["AGENTS.md"];

/// Root-level paths every midas-managed git repo ignores, with the comment written above each.
pub(crate) const MANAGED_IGNORES: &[(&str, &str)] = &[(
    crate::agent::config::LOCAL_NAME,
    "midas: per-person agent setup (never committed)",
)];

const GITIGNORE: &str = ".gitignore";

const BEGIN_PREFIX: &str = "<!-- midas:";
const END: &str = "<!-- /midas -->";

#[derive(Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BlockStatus {
    Missing,
    Stale,
    Current,
}

#[derive(Serialize)]
struct Target {
    name: String,
    status: BlockStatus,
}

/// Resolve the stamp version for `root`: `[standard].version` when pinned, else the binary's
/// embedded standard. Sync, AGT-0001, and doctor all share this — one pin across files.
pub(crate) fn stamp_version_for(root: &std::path::Path) -> String {
    let embedded = Registry::embedded()
        .map(|r| r.version)
        .unwrap_or_else(|_| "0.0.0".into());
    match Manifest::find(root) {
        Ok(Some((m, _))) => m.stamp_version(&embedded).to_string(),
        _ => embedded,
    }
}

/// Write the managed block into every agent doc under `root` (no output). Returns
/// `(version, changed targets)` — the quiet core `run` and `midas adopt` share.
pub(crate) fn write_blocks(root: &std::path::Path) -> Result<(String, Vec<String>), CliError> {
    let version = stamp_version_for(root);
    let (version, mut changed) = write_blocks_at_version(root, &version)?;
    if write_gitignore(root)? {
        changed.push(GITIGNORE.to_string());
    }
    Ok((version, changed))
}

/// Sync manages `.gitignore` only where there is something to ignore *from*: a git work tree (a
/// `.git` dir, or the `.git` file of a linked worktree) or an existing `.gitignore`.
fn manages_gitignore(root: &std::path::Path) -> bool {
    root.join(".git").exists() || root.join(GITIGNORE).is_file()
}

/// `.gitignore` text with every missing managed entry appended; `None` when all are present.
fn next_gitignore(existing: Option<&str>) -> Option<String> {
    let text = existing.unwrap_or("");
    let present = |entry: &str| {
        text.lines().map(str::trim).any(|l| {
            l == entry || l.strip_prefix('/') == Some(entry) || l.strip_prefix("**/") == Some(entry)
        })
    };
    let missing: Vec<&(&str, &str)> = MANAGED_IGNORES
        .iter()
        .filter(|(entry, _)| !present(entry))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let mut next = text.trim_end_matches(['\n', ' ', '\t', '\r']).to_string();
    for (entry, comment) in missing {
        if !next.is_empty() {
            next.push_str("\n\n");
        }
        next.push_str(&format!("# {comment}\n{entry}"));
    }
    next.push('\n');
    Some(next)
}

/// Whether the managed ignores are in place (`Current` where sync does not manage `.gitignore`).
pub(crate) fn gitignore_status(root: &std::path::Path) -> BlockStatus {
    let existing = std::fs::read_to_string(root.join(GITIGNORE)).ok();
    if manages_gitignore(root) && next_gitignore(existing.as_deref()).is_some() {
        BlockStatus::Missing
    } else {
        BlockStatus::Current
    }
}

/// Append any missing managed ignore to the root `.gitignore`. Returns whether it wrote.
pub(crate) fn write_gitignore(root: &std::path::Path) -> Result<bool, CliError> {
    if !manages_gitignore(root) {
        return Ok(false);
    }
    let path = root.join(GITIGNORE);
    let existing = std::fs::read_to_string(&path).ok();
    match next_gitignore(existing.as_deref()) {
        Some(next) => {
            std::fs::write(&path, next)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Like [`write_blocks`], but stamps agent docs with an explicit version (used by the release
/// bump, which already wrote the pin and needs the matching stamp before the binary rebuilds).
pub(crate) fn write_blocks_at_version(
    root: &std::path::Path,
    version: &str,
) -> Result<(String, Vec<String>), CliError> {
    let block = managed_block(version);
    let mut changed: Vec<String> = Vec::new();
    for name in REQUIRED_TARGETS {
        let path = root.join(name);
        let existing = std::fs::read_to_string(&path).ok();
        if let Some(next) = next_content(
            existing.as_deref(),
            &block,
            &preamble_for(name, existing.is_none()),
        ) {
            std::fs::write(&path, next)?;
            changed.push(name.to_string());
        }
    }
    Ok((version.to_string(), changed))
}

/// `AGT-0009`: a freshly created `AGENTS.md` needs `owner`/`last_reviewed`/`canon: true` frontmatter
/// from the start, or `midas check` would fail the file it just wrote. Existing files are never
/// touched here — this only applies when creating one.
fn preamble_for(name: &str, is_new: bool) -> String {
    if is_new && name == "AGENTS.md" {
        agents_frontmatter()
    } else {
        String::new()
    }
}

pub(crate) fn agents_frontmatter() -> String {
    format!(
        "---\nowner: unassigned\nlast_reviewed: {}\ncanon: true\n---\n\n",
        crate::date::today_ymd()
    )
}

pub fn run(ctx: &Ctx, check_only: bool) -> CliResult {
    let root = crate::manifest::resolve_root(&ctx.global)?;
    let version = stamp_version_for(&root);
    let block = managed_block(&version);

    let mut targets: Vec<Target> = Vec::new();
    let mut changed: Vec<String> = Vec::new();

    for name in REQUIRED_TARGETS {
        let path = root.join(name);
        let existing = std::fs::read_to_string(&path).ok();
        let status = status_of(existing.as_deref(), &version);

        if check_only {
            targets.push(Target {
                name: name.to_string(),
                status,
            });
            continue;
        }

        if let Some(next) = next_content(
            existing.as_deref(),
            &block,
            &preamble_for(name, existing.is_none()),
        ) {
            std::fs::write(&path, next)?;
            changed.push(name.to_string());
        }
        targets.push(Target {
            name: name.to_string(),
            status: BlockStatus::Current,
        });
    }

    if manages_gitignore(&root) {
        let status = if check_only {
            gitignore_status(&root)
        } else {
            if write_gitignore(&root)? {
                changed.push(GITIGNORE.to_string());
            }
            BlockStatus::Current
        };
        targets.push(Target {
            name: GITIGNORE.to_string(),
            status,
        });
    }

    if check_only {
        let drift: Vec<&Target> = targets
            .iter()
            .filter(|t| t.status != BlockStatus::Current)
            .collect();
        let drifted = !drift.is_empty();
        ctx.out.data(
            &json!({ "version": version, "targets": &targets, "drift": drifted }),
            |s| {
                let mut o = String::new();
                for t in &targets {
                    let m = match t.status {
                        BlockStatus::Current => s.green("✓"),
                        BlockStatus::Stale => s.yellow("⚑"),
                        BlockStatus::Missing => s.red("✗"),
                    };
                    o.push_str(&format!("  {m} {}\n", t.name));
                }
                o
            },
        );
        if drifted {
            return Err(CliError::expected(format!(
                "{} target(s) missing/stale — run `midas sync`",
                drift.len()
            )));
        }
        return Ok(());
    }

    if changed.is_empty() {
        ctx.out
            .success(format!("midas block already current ({version})"));
    } else {
        ctx.out
            .success(format!("synced {} ({})", changed.join(", "), version));
    }
    ctx.out
        .data(&json!({ "version": version, "changed": changed }), |_| {
            if changed.is_empty() {
                "already current".into()
            } else {
                changed.join(", ")
            }
        });
    Ok(())
}

pub(crate) fn status_of(existing: Option<&str>, version: &str) -> BlockStatus {
    let Some(text) = existing else {
        return BlockStatus::Missing;
    };
    match find_block(text) {
        None => BlockStatus::Missing,
        Some((start, _)) => {
            let header = &text[start..];
            let want = format!("{BEGIN_PREFIX}{version} -->");
            if header.starts_with(&want) {
                BlockStatus::Current
            } else {
                BlockStatus::Stale
            }
        }
    }
}

/// Return the new file content if a write is needed, else `None` (already identical). `preamble` is
/// prepended only when creating the file fresh (e.g. `AGENTS.md`'s canon frontmatter).
fn next_content(existing: Option<&str>, block: &str, preamble: &str) -> Option<String> {
    let next = match existing {
        None => format!("{preamble}{block}\n"),
        Some(text) => match find_block(text) {
            Some((start, end)) => format!("{}{}{}", &text[..start], block, &text[end..]),
            None => {
                let trimmed = text.trim_end_matches(['\n', ' ', '\t', '\r']);
                if trimmed.is_empty() {
                    format!("{block}\n")
                } else {
                    format!("{trimmed}\n\n{block}\n")
                }
            }
        },
    };
    if existing == Some(next.as_str()) {
        None
    } else {
        Some(next)
    }
}

/// Byte span of the managed block (begin marker .. end marker inclusive).
fn find_block(text: &str) -> Option<(usize, usize)> {
    let start = text.find(BEGIN_PREFIX)?;
    let end_marker = text[start..].find(END)? + start;
    Some((start, end_marker + END.len()))
}

pub(crate) fn managed_block(version: &str) -> String {
    format!(
        "{BEGIN_PREFIX}{version} -->\n\
<!-- Generated by `midas sync` — do not edit inside this block. -->\n\
\n\
## Engineering standard (midas {version})\n\
\n\
This project follows the midian engineering standard. Conventions are IDed (`BE-0010`, `FE-0001`, …)\n\
and live in the `midas` repo under `standards/`. Before opening a PR:\n\
\n\
- **Gate:** `midas check` must be clean — or each failure ledgered in `midas.toml [deviations]`.\n\
- **Scaffold** a conformant project or piece with `midas touch`, never hand-rolled.\n\
- **Use the seams** the conventions name; don't reach around them.\n\
- On conflict between a stale local doc and the pinned standard, the standard wins.\n\
\n\
Review agents: run `midas check --json` and read `standards/` for the full set (review-tier\n\
conventions are semantic and not machine-checked).\n\
{END}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitignore_gains_the_local_file_once() {
        let next = next_gitignore(Some("/target\n.env\n")).unwrap();
        assert!(next.starts_with("/target\n.env\n\n# midas:"));
        assert!(next.ends_with("\nmidas.local.toml\n"));
        // Idempotent, and an anchored or globbed spelling already counts.
        assert_eq!(next_gitignore(Some(&next)), None);
        assert_eq!(next_gitignore(Some("/midas.local.toml\n")), None);
        assert_eq!(next_gitignore(Some("**/midas.local.toml\n")), None);
        // A fresh file gets no leading blank lines.
        assert!(next_gitignore(None).unwrap().starts_with("# midas:"));
    }

    #[test]
    fn gitignore_is_managed_only_in_a_repo_or_beside_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        // Neither `.git` nor `.gitignore`: sync leaves the directory alone.
        assert!(!write_gitignore(dir.path()).unwrap());
        assert!(!dir.path().join(GITIGNORE).exists());
        assert!(gitignore_status(dir.path()) == BlockStatus::Current);

        std::fs::create_dir(dir.path().join(".git")).unwrap();
        assert!(gitignore_status(dir.path()) == BlockStatus::Missing);
        let (_, changed) = write_blocks(dir.path()).unwrap();
        assert!(changed.contains(&GITIGNORE.to_string()));
        let text = std::fs::read_to_string(dir.path().join(GITIGNORE)).unwrap();
        assert!(text.lines().any(|l| l == "midas.local.toml"));
        assert!(gitignore_status(dir.path()) == BlockStatus::Current);
        assert!(
            !write_gitignore(dir.path()).unwrap(),
            "second sync is a no-op"
        );
    }
}
