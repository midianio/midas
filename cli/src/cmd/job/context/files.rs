//! Rank committed paths first, then refine a bounded shortlist with declaration names.
//! Cache only names, never source text, local settings, symlinks or untracked files.
use super::{workspace, Source, Store};
use anyhow::{ensure, Context, Result};
use regex::Regex;
use sqlx::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

pub(super) type Terms = BTreeSet<String>;

pub(super) fn terms(text: &str) -> Terms {
    let mut words = String::with_capacity(text.len());
    let mut lower = false;
    for c in text.chars() {
        if lower && c.is_uppercase() {
            words.push(' ');
        }
        words.push(c);
        lower = c.is_lowercase() || c.is_numeric();
    }
    words
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() >= 3)
        .map(str::to_lowercase)
        .filter(|word| {
            !matches!(
                word.as_str(),
                "and" | "the" | "for" | "with" | "from" | "this" | "that"
            )
        })
        .collect()
}

pub(super) fn matches(text: &str, goal: &Terms) -> usize {
    terms(text).intersection(goal).count()
}

struct File<'a> {
    path: &'a str,
    oid: &'a str,
    score: usize,
    symbols: Vec<String>,
    size: usize,
}

pub(super) fn relevant(store: &mut Store, src: &Source<'_>, goal: &Terms) -> Result<String> {
    let tree = workspace::git_bytes(
        workspace::git_cmd(src.repo),
        &["ls-tree", "-rlz", "--full-tree", src.sha],
    )?;
    let scope = workspace::allowed(src.brief)?;
    let mut paths = vec![];
    for raw in tree.split(|&byte| byte == 0) {
        let Ok(entry) = std::str::from_utf8(raw) else {
            continue;
        };
        let Some((meta, path)) = entry.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split_whitespace();
        if !matches!(parts.next(), Some("100644" | "100755"))
            || parts.next() != Some("blob")
            || path.chars().any(char::is_control)
            || path
                .split('/')
                .any(|part| part.starts_with(".env") || part == "midas.local.toml")
        {
            continue;
        }
        let oid = parts.next().context("missing blob ID")?;
        let size = parts
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(usize::MAX);
        let score = matches(path, goal) * 4 + usize::from(scope.is_match(path)) * 8;
        if score == 0 {
            continue;
        }
        paths.push(File {
            path,
            oid,
            score,
            symbols: vec![],
            size,
        });
    }
    paths.sort_by_key(|f| (std::cmp::Reverse(f.score), f.path));
    let candidates = paths
        .iter_mut()
        .filter(|f| {
            let ext = Path::new(f.path)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            f.size <= 65536
                && [
                    "rs", "py", "go", "js", "ts", "tsx", "jsx", "svelte", "java", "kt", "rb",
                    "cpp", "h", "cs",
                ]
                .contains(&ext)
        })
        .take(64)
        .collect::<Vec<_>>();
    let ids = candidates.iter().map(|f| f.oid).collect();
    let facts = cached(store, src.repo, &ids)?;
    for f in candidates {
        if let Some(names) = facts.get(f.oid) {
            let mut ranked: Vec<_> = names
                .iter()
                .filter_map(|n| {
                    let score = matches(n, goal);
                    (score > 0).then_some((std::cmp::Reverse(score), n))
                })
                .collect();
            ranked.sort();
            if let Some((score, _)) = ranked.first() {
                f.score += score.0 * 6;
            }
            f.symbols = ranked.into_iter().take(6).map(|(_, n)| n.clone()).collect();
        }
    }
    paths.sort_by_key(|f| (std::cmp::Reverse(f.score), f.path));
    let mut text = format!("Relevant files · {}", src.sha);
    for f in paths.iter().take(12) {
        text.push_str(&format!("\n- {}", f.path));
        if !f.symbols.is_empty() {
            text.push_str(&format!(" · {}", f.symbols.join(", ")));
        }
    }
    if !text.contains('\n') {
        text.push_str(" · no matches");
    }
    Ok(text)
}

type Facts = BTreeMap<String, Vec<String>>;

fn cached(store: &mut Store, repo: &Path, ids: &BTreeSet<&str>) -> Result<Facts> {
    let mut facts = Facts::new();
    if ids.is_empty() {
        return Ok(facts);
    }
    let rows: Vec<(String, String)> = store.rt.block_on(
        sqlx::query_as("SELECT blob,names FROM context_symbols_v2 WHERE blob IN (SELECT value FROM json_each(?))")
            .bind(serde_json::to_string(ids)?)
            .fetch_all(&mut store.db),
    )?;
    for (id, json) in rows {
        if let Ok(names) = serde_json::from_str(&json) {
            facts.insert(id, names);
        }
    }
    let missing: Vec<_> = ids
        .iter()
        .copied()
        .filter(|id| !facts.contains_key(*id))
        .collect();
    if !missing.is_empty() {
        let fresh = extract(repo, &missing)?;
        let json = serde_json::to_string(&fresh)?;
        store.rt.block_on(async {
            let mut tx = store.db.begin().await?;
            sqlx::query(
                "INSERT OR REPLACE INTO context_symbols_v2(blob,names) SELECT key,value FROM json_each(?)",
            )
            .bind(json)
            .execute(&mut *tx)
            .await?;
            // FIFO by insertion, so cache hits never require a write.
            sqlx::query(
                "DELETE FROM context_symbols_v2 WHERE rowid IN (
                SELECT rowid FROM context_symbols_v2 ORDER BY rowid DESC LIMIT -1 OFFSET 4096
            )",
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await
        })?;
        facts.extend(fresh);
    }
    Ok(facts)
}

fn extract(repo: &Path, ids: &[&str]) -> Result<Facts> {
    let mut child = workspace::git_cmd(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("git stdin")?;
    let output = std::thread::scope(|scope| -> Result<_> {
        let writer = scope.spawn(move || writeln!(input, "{}", ids.join("\n")));
        let out = child.wait_with_output()?;
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("git input thread failed"))??;
        Ok(out)
    })?;
    ensure!(output.status.success(), "git cat-file failed");
    let mut data = &output.stdout[..];
    let mut facts = Facts::new();
    let declarations = Regex::new(
        r"(?m)^\s*(?:(?:pub(?:\([^)]*\))?|export|default|async|public|private|static|abstract|unsafe)\s+)*(?:fn|func|def|function|struct|enum|trait|class|interface|type|const|mod|object|fun)\s+([A-Za-z_][A-Za-z0-9_]{0,95})\b",
    )?;
    for &id in ids {
        let end = data
            .iter()
            .position(|b| *b == b'\n')
            .context("missing blob header")?;
        let header = std::str::from_utf8(&data[..end])?;
        data = &data[end + 1..];
        if header.ends_with(" missing") {
            continue;
        }
        let size: usize = header
            .strip_prefix(&format!("{id} blob "))
            .context("unexpected blob")?
            .parse()?;
        ensure!(data.len() > size, "short blob");
        let mut names = vec![];
        if let Ok(source) = std::str::from_utf8(&data[..size]) {
            if !source.contains('\0') {
                names = declarations
                    .captures_iter(source)
                    .take(128)
                    .map(|c| c[1].to_owned())
                    .collect();
                names.sort();
                names.dedup();
            }
        }
        facts.insert(id.to_owned(), names);
        data = &data[size + 1..];
    }
    Ok(facts)
}
