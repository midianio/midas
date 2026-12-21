//! Parallel dev instances: one per git worktree. The main checkout is slot 0; each linked worktree
//! gets a slot N that shifts every declared `[dev]` port (and the tunnel's) by `N * SLOT_STRIDE`,
//! and a `<name>.<project>.localhost` host for `midas proxy`. The registry lives in the git common
//! dir, so every worktree of a repo sees the same slots.

use crate::proc::capture;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Port distance between slots: slot 1 runs web 5173 → 5183, api 8080 → 8090, tunnel 3309 → 3319.
pub const SLOT_STRIDE: u16 = 10;
/// Highest slot handed out; keeps shifted ports well clear of the next service's default.
pub const MAX_SLOT: u16 = 50;
const REGISTRY_FILE: &str = "midas-instances.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Instance {
    pub name: String,
    pub slot: u16,
    pub path: PathBuf,
    #[serde(default)]
    pub branch: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Registry {
    #[serde(default)]
    pub instances: Vec<Instance>,
}

/// Where a checkout sits in its repo: the shared registry location plus the main worktree.
#[derive(Debug, Clone)]
pub struct Repo {
    pub common_dir: PathBuf,
    pub main_worktree: PathBuf,
    pub toplevel: PathBuf,
}

impl Repo {
    pub fn at(dir: &Path) -> Result<Repo> {
        let d = dir.to_string_lossy();
        let git = |args: &[&str]| -> Result<PathBuf> {
            let mut full = vec!["-C", d.as_ref()];
            full.extend_from_slice(args);
            Ok(PathBuf::from(capture("git", &full)?))
        };
        let toplevel = canon(&git(&["rev-parse", "--show-toplevel"])?);
        let common_dir = canon(&git(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
        ])?);
        // A bare-repo common dir has no parent checkout; fall back to the toplevel.
        let main_worktree = if common_dir.file_name().is_some_and(|n| n == ".git") {
            common_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| toplevel.clone())
        } else {
            toplevel.clone()
        };
        Ok(Repo {
            common_dir,
            main_worktree,
            toplevel,
        })
    }

    pub fn is_main(&self) -> bool {
        self.toplevel == self.main_worktree
    }

    /// `midian` for `/…/midian` — the last DNS label of every host this repo serves.
    pub fn project(&self) -> String {
        let base = self
            .main_worktree
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".into());
        let slug = super::config::slugify(&base).replace('_', "-");
        if slug.is_empty() {
            "project".into()
        } else {
            slug
        }
    }

    fn registry_path(&self) -> PathBuf {
        self.common_dir.join(REGISTRY_FILE)
    }

    pub fn load(&self) -> Result<Registry> {
        match std::fs::read_to_string(self.registry_path()) {
            Ok(s) => serde_json::from_str(&s)
                .map_err(|e| anyhow!("{}: {e}", self.registry_path().display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Registry::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Serialize edits only. Atomic replacement lets readers use the last complete snapshot.
    pub fn update<T>(&self, edit: impl FnOnce(&mut Registry) -> Result<T>) -> Result<T> {
        use std::{
            fs::File,
            io::Write,
            time::{Duration, Instant},
        };
        let lock = File::options()
            .create(true)
            // read + write, not append: Windows LockFileEx rejects
            // append-only handles (FILE_APPEND_DATA, os error 5).
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.common_dir.join("midas-instances.lock"))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    bail!("timed out waiting for instance registry lock")
                }
                Err(e) => return Err(e.into()),
            }
        }
        let mut reg = self.load()?;
        let before = reg.instances.clone();
        let value = edit(&mut reg)?;
        if before != reg.instances {
            let tmp = self
                .common_dir
                .join(format!("{REGISTRY_FILE}.{}.tmp", std::process::id()));
            // Under the writer lock even a reused PID can only find an abandoned file.
            match std::fs::remove_file(&tmp) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            let mut file = File::create_new(&tmp)?;
            let result = (|| -> Result<()> {
                serde_json::to_writer_pretty(&mut file, &reg)?;
                file.write_all(b"\n")?;
                drop(file);
                std::fs::rename(&tmp, self.registry_path())?;
                Ok(())
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(tmp);
            }
            result?;
        }
        Ok(value)
    }

    pub fn live_instances(&self) -> Result<Registry> {
        let mut reg = self.load()?;
        if reg.prune_missing().is_empty() {
            return Ok(reg);
        }
        self.update(|reg| {
            reg.prune_missing();
            Ok(Registry {
                instances: reg.instances.clone(),
            })
        })
    }

    /// The main checkout as slot 0 — never stored, always implied.
    pub fn main_instance(&self) -> Instance {
        Instance {
            name: self.project(),
            slot: 0,
            path: self.main_worktree.clone(),
            branch: String::new(),
        }
    }

    /// The instance for this checkout. A linked worktree nobody registered (made by hand, or by
    /// another tool) is registered on first use so it never collides with slot 0.
    pub fn current(&self, branch: &str) -> Result<(Instance, bool)> {
        if self.is_main() {
            return Ok((self.main_instance(), false));
        }
        if let Some(i) = self
            .load()?
            .instances
            .iter()
            .find(|i| canon(&i.path) == self.toplevel)
        {
            return Ok((i.clone(), false));
        }
        let name = default_name(&self.project(), &self.toplevel, branch);
        self.update(|reg| {
            if let Some(i) = reg
                .instances
                .iter()
                .find(|i| canon(&i.path) == self.toplevel)
            {
                return Ok((i.clone(), false));
            }
            Ok((reg.add(&name, &self.toplevel, branch)?, true))
        })
    }
}

impl Registry {
    pub fn find(&self, name: &str) -> Option<&Instance> {
        self.instances.iter().find(|i| i.name == name)
    }

    /// Register a worktree under the lowest free slot. Names must be unique (they become hosts).
    pub fn add(&mut self, name: &str, path: &Path, branch: &str) -> Result<Instance> {
        if self.find(name).is_some() {
            bail!("an instance named {name:?} already exists — pick another slug");
        }
        let slot = next_free_slot(&self.instances).ok_or_else(|| {
            anyhow!(
                "all {MAX_SLOT} instance slots are taken — remove one with `midas flow end <name>`"
            )
        })?;
        let inst = Instance {
            name: name.to_string(),
            slot,
            path: canon(path),
            branch: branch.to_string(),
        };
        self.instances.push(inst.clone());
        self.instances.sort_by_key(|i| i.slot);
        Ok(inst)
    }

    /// Drop entries whose worktree directory is gone (removed outside midas).
    pub fn prune_missing(&mut self) -> Vec<Instance> {
        let (gone, keep): (Vec<_>, Vec<_>) =
            self.instances.drain(..).partition(|i| !i.path.exists());
        self.instances = keep;
        gone
    }
}

impl Instance {
    pub fn offset(&self) -> u16 {
        self.slot * SLOT_STRIDE
    }

    pub fn port(&self, base: u16) -> u16 {
        base.saturating_add(self.offset())
    }

    /// `midian.localhost` for the main checkout, `maps.midian.localhost` for a worktree.
    pub fn host(&self, project: &str) -> String {
        if self.slot == 0 {
            format!("{project}.localhost")
        } else {
            format!("{}.{project}.localhost", self.name)
        }
    }
}

pub fn next_free_slot(instances: &[Instance]) -> Option<u16> {
    (1..=MAX_SLOT).find(|s| !instances.iter().any(|i| i.slot == *s))
}

/// Instance name for an unregistered worktree: the branch slug (`feat/maps` → `maps`), else the
/// directory name minus a `<project>-` prefix (`midian-maps` → `maps`).
pub fn default_name(project: &str, path: &Path, branch: &str) -> String {
    let from_branch = branch.rsplit('/').next().unwrap_or("");
    let raw = if !from_branch.is_empty() && branch.contains('/') {
        from_branch.to_string()
    } else {
        let dir = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        dir.strip_prefix(&format!("{project}-"))
            .map(str::to_string)
            .unwrap_or(dir)
    };
    let slug = super::config::slugify(&raw).replace('_', "-");
    if slug.is_empty() {
        "worktree".into()
    } else {
        slug
    }
}

/// Canonical path without Windows' `\\?\` verbatim prefix, which git cannot take as an argument.
pub fn canon(p: &Path) -> PathBuf {
    strip_verbatim(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    let Some(s) = p.to_str() else { return p };
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

/// Values the `[dev] env` templates may reference.
pub struct TemplateVars {
    pub ports: BTreeMap<String, u16>,
    pub url: String,
    pub host: String,
    pub name: String,
    pub slot: u16,
}

/// Expand `{port.<process>}`, `{url}`, `{host}`, `{name}` and `{slot}`. `{{` is a literal brace.
/// An unknown placeholder is an error, so a typo fails `midas dev` instead of shipping `{prot.api}`.
pub fn render(template: &str, vars: &TemplateVars) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(i) = rest.find(['{', '}']) {
        out.push_str(&rest[..i]);
        let c = rest.as_bytes()[i];
        if rest[i + 1..].starts_with(c as char) {
            out.push(c as char);
            rest = &rest[i + 2..];
            continue;
        }
        if c == b'}' {
            bail!("unmatched `}}` in {template:?}");
        }
        let close = rest[i..]
            .find('}')
            .ok_or_else(|| anyhow!("unclosed `{{` in {template:?}"))?
            + i;
        let key = &rest[i + 1..close];
        let value = match key {
            "url" if vars.url.is_empty() => {
                bail!("{{url}} needs `[dev] proxy` naming the served process")
            }
            "url" => vars.url.clone(),
            "host" => vars.host.clone(),
            "name" => vars.name.clone(),
            "slot" => vars.slot.to_string(),
            _ => match key.strip_prefix("port.") {
                Some(p) => vars
                    .ports
                    .get(p)
                    .map(u16::to_string)
                    .ok_or_else(|| anyhow!("{{{key}}}: no process {p:?} with a `port`"))?,
                None => bail!(
                    "unknown placeholder {{{key}}} — use port.<process>, url, host, name or slot"
                ),
            },
        };
        out.push_str(&value);
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(name: &str, slot: u16) -> Instance {
        Instance {
            name: name.into(),
            slot,
            path: PathBuf::from(format!("/tmp/{name}")),
            branch: String::new(),
        }
    }

    fn vars() -> TemplateVars {
        TemplateVars {
            ports: BTreeMap::from([("api".into(), 8090), ("db".into(), 3319)]),
            url: "http://maps.midian.localhost".into(),
            host: "maps.midian.localhost".into(),
            name: "maps".into(),
            slot: 1,
        }
    }

    #[test]
    fn concurrent_registry_edits_cannot_lose_a_slot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let repo = Repo {
            common_dir: root.clone(),
            main_worktree: root.clone(),
            toplevel: root.clone(),
        };
        let stale = root.join(format!("{REGISTRY_FILE}.{}.tmp", std::process::id()));
        std::fs::write(&stale, "partial").unwrap();
        std::thread::scope(|scope| {
            for i in 0..8 {
                let repo = &repo;
                scope.spawn(move || {
                    repo.update(|reg| reg.add(&format!("w{i}"), &repo.toplevel, ""))
                        .unwrap();
                });
            }
        });
        let slots: Vec<_> = repo
            .load()
            .unwrap()
            .instances
            .iter()
            .map(|i| i.slot)
            .collect();
        assert!(!stale.exists());
        assert_eq!(slots, (1..=8).collect::<Vec<_>>());
    }

    #[test]
    fn readers_do_not_lock_and_writers_time_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let repo = Repo {
            common_dir: root.clone(),
            main_worktree: root.clone(),
            toplevel: root,
        };
        assert!(repo.load().unwrap().instances.is_empty());
        assert!(!dir.path().join("midas-instances.lock").exists());
        repo.update(|reg| {
            reg.add("one", dir.path(), "")?;
            assert!(repo.load()?.instances.is_empty());
            assert!(repo
                .update(|_| Ok(()))
                .unwrap_err()
                .to_string()
                .contains("timed out"));
            Ok(())
        })
        .unwrap();
        assert!(repo.load().unwrap().find("one").is_some());
    }

    #[test]
    fn slots_fill_the_lowest_gap() {
        assert_eq!(next_free_slot(&[]), Some(1));
        assert_eq!(next_free_slot(&[inst("a", 1), inst("b", 3)]), Some(2));
        let full: Vec<Instance> = (1..=MAX_SLOT).map(|s| inst(&s.to_string(), s)).collect();
        assert_eq!(next_free_slot(&full), None);
    }

    #[test]
    fn registry_rejects_duplicate_names() {
        let mut reg = Registry::default();
        let a = reg.add("maps", Path::new("/tmp/x"), "feat/maps").unwrap();
        assert_eq!(a.slot, 1);
        assert!(reg.add("maps", Path::new("/tmp/y"), "").is_err());
        assert_eq!(reg.add("other", Path::new("/tmp/y"), "").unwrap().slot, 2);
        reg.instances.retain(|i| i.name != "maps");
        assert_eq!(reg.add("again", Path::new("/tmp/z"), "").unwrap().slot, 1);
    }

    #[test]
    fn ports_and_hosts_shift_by_slot() {
        let main = inst("midian", 0);
        assert_eq!(main.port(5173), 5173);
        assert_eq!(main.host("midian"), "midian.localhost");
        let maps = inst("maps", 2);
        assert_eq!(maps.port(5173), 5193);
        assert_eq!(maps.host("midian"), "maps.midian.localhost");
    }

    #[test]
    fn default_name_prefers_branch_slug_then_dir() {
        let p = Path::new("/x/midian-store-captures");
        assert_eq!(default_name("midian", p, "feat/maps"), "maps");
        assert_eq!(default_name("midian", p, "HEAD"), "store-captures");
        assert_eq!(
            default_name("midian", Path::new("/x/u7v7"), "mattrs/e84de97b"),
            "e84de97b"
        );
    }

    #[test]
    fn render_expands_known_placeholders() {
        let v = vars();
        assert_eq!(
            render("http://127.0.0.1:{port.api}", &v).unwrap(),
            "http://127.0.0.1:8090"
        );
        assert_eq!(
            render("root@tcp(127.0.0.1:{port.db})/app", &v).unwrap(),
            "root@tcp(127.0.0.1:3319)/app"
        );
        assert_eq!(
            render("{url}|{host}|{name}|{slot}", &v).unwrap(),
            "http://maps.midian.localhost|maps.midian.localhost|maps|1"
        );
        assert_eq!(render("{{literal}}", &v).unwrap(), "{literal}");
    }

    #[test]
    fn render_rejects_typos() {
        let v = vars();
        assert!(render("{prot.api}", &v).is_err());
        assert!(render("{port.web}", &v).is_err());
        assert!(render("{url", &v).is_err());
        assert!(render("x}", &v).is_err());
    }

    #[test]
    fn strip_verbatim_drops_windows_prefixes() {
        assert_eq!(
            strip_verbatim(r"\\?\C:\a\b".into()),
            PathBuf::from(r"C:\a\b")
        );
        assert_eq!(
            strip_verbatim(r"\\?\UNC\srv\share".into()),
            PathBuf::from(r"\\srv\share")
        );
        assert_eq!(strip_verbatim("/tmp/x".into()), PathBuf::from("/tmp/x"));
    }
}
