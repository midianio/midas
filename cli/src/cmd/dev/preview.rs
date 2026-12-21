//! The dev supervisor is the only process that can tear down its children.
//! Other commands leave requests in a private directory for that live session.
use crate::agent::config::Env;
use crate::cmd::job::{self, PreviewLink};
use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn parent(root: &Path) -> Result<PathBuf> {
    let state = job::store::state_root(&Env::from_process())?;
    let root = root.canonicalize()?;
    ensure!(
        !state.starts_with(&root),
        "preview state must be outside the project"
    );
    let hash = Sha256::digest(root.as_os_str().as_encoded_bytes());
    Ok(state.join("previews").join(format!("{hash:x}")))
}

fn sessions(root: &Path) -> Result<Vec<PathBuf>> {
    let base = parent(root)?;
    let mut live = Vec::new();
    if !base.try_exists()? {
        return Ok(live);
    }
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_dir()
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with("midas-dev-")
        {
            continue;
        }
        let Ok(file) = File::open(path.join("owner.lock")) else {
            continue;
        };
        match file.try_lock_shared() {
            Err(fs::TryLockError::WouldBlock) => live.push(path),
            // The ready marker distinguishes a crash from the gap before initial lock acquisition.
            Ok(()) if path.join("ready").exists() => {
                let _ = fs::remove_dir_all(path);
            }
            _ => {}
        }
    }
    Ok(live)
}

pub fn pin(root: &Path, pinned: bool) -> Result<usize> {
    let live = sessions(root)?;
    ensure!(
        !live.is_empty(),
        "no running midas dev preview in this project"
    );
    for dir in &live {
        fs::write(dir.join("activity"), b"")?;
        let path = dir.join("pinned");
        if pinned {
            fs::write(path, b"")?;
        } else if path.try_exists()? {
            fs::remove_file(path)?;
        }
    }
    Ok(live.len())
}

pub fn reclaim(root: &Path, port: u16) -> Result<bool> {
    let mut found = false;
    for dir in sessions(root)? {
        if dir.join(format!("port-{port}")).is_file() {
            fs::write(dir.join("stop"), b"")?;
            found = true;
        }
    }
    Ok(found)
}

/// A matched proxy connection counts even if it closes between supervisor polls.
pub(in crate::cmd) fn request(root: &Path, pid: u32) {
    if let Ok(live) = sessions(root) {
        for dir in live {
            if dir.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with(&format!("midas-dev-{pid}-"))
            }) {
                let _ = fs::write(dir.join("activity"), b"");
            }
        }
    }
}

pub struct Preview {
    dir: PathBuf,
    _owner: job::store::Owner,
    link: Option<PreviewLink>,
    timeout: Option<Duration>,
    last: Instant,
    activity: Option<SystemTime>,
    ports: Vec<u16>,
    sample: Instant,
}

fn idle_timeout(seconds: Option<u64>, job: bool) -> Option<Duration> {
    seconds.or(job.then_some(1800)).map(Duration::from_secs)
}

#[test]
fn only_job_previews_expire_by_default() {
    assert_eq!(idle_timeout(None, false), None);
    assert_eq!(idle_timeout(None, true), Some(Duration::from_secs(1800)));
    for job in [true, false] {
        assert_eq!(idle_timeout(Some(30), job), Some(Duration::from_secs(30)));
    }
}

impl Preview {
    pub fn start(root: &Path, opts: &super::Options, ports: Vec<u16>) -> Result<Self> {
        let inherited = std::env::var("MIDAS_JOB_ID").ok();
        let id = inherited.as_ref().or(opts.job.as_ref());
        let link = if let Some(id) = id {
            ensure!(
                opts.job.as_ref().is_none_or(|j| j == id),
                "cannot switch an inherited job"
            );
            let attempt = inherited
                .as_ref()
                .map(|_| -> Result<u32> { Ok(std::env::var("MIDAS_JOB_ATTEMPT")?.parse()?) })
                .transpose()?;
            let link = PreviewLink::attach(root, id, attempt)?;
            // A job's agent group is reaped as soon as the agent exits. Stay
            // alive to handle the handoff request and reap our own groups.
            #[cfg(unix)]
            if inherited.is_some()
                && unsafe { libc::getpgrp() != libc::getpid() && libc::setpgid(0, 0) != 0 }
            {
                return Err(std::io::Error::last_os_error().into());
            }
            Some(link)
        } else {
            None
        };
        let dir = parent(root)?.join(format!(
            "midas-dev-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        ));
        job::store::private_dir(&dir)?;
        let owner = job::store::owner(&dir)?
            .ok_or_else(|| anyhow::anyhow!("preview already registered"))?;
        let preview = Self {
            dir,
            _owner: owner,
            link,
            timeout: idle_timeout(opts.idle_seconds, id.is_some()),
            last: Instant::now(),
            activity: None,
            ports,
            sample: Instant::now(),
        };
        for port in &preview.ports {
            fs::write(preview.dir.join(format!("port-{port}")), b"")?;
        }
        if opts.pin {
            fs::write(preview.dir.join("pinned"), b"")?;
        }
        if let Some(id) = id {
            fs::write(preview.dir.join("job"), id)?;
        }
        fs::write(preview.dir.join("ready"), b"")?;
        Ok(preview)
    }

    pub fn active(&mut self) {
        self.last = Instant::now();
    }

    pub fn stop_reason(&mut self) -> Option<&'static str> {
        if self.link.as_ref().is_some_and(PreviewLink::finished) {
            return Some("job handoff");
        }
        if self.dir.join("stop").exists() {
            return Some("port reclaim");
        }
        let timeout = self.timeout?;
        let activity = fs::metadata(self.dir.join("activity"))
            .and_then(|m| m.modified())
            .ok();
        if activity != self.activity || self.dir.join("pinned").exists() {
            self.activity = activity;
            self.active();
        }
        if !self.ports.is_empty() && self.sample.elapsed() >= Duration::from_secs(1) {
            self.sample = Instant::now();
            #[cfg(target_os = "linux")]
            if ["/proc/net/tcp", "/proc/net/tcp6"].iter().any(|file| {
                fs::read_to_string(file).is_ok_and(|text| connected(&text, &self.ports))
            }) {
                self.active();
            }
        }
        (self.last.elapsed() >= timeout).then_some("idle timeout")
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(target_os = "linux")]
fn connected(text: &str, ports: &[u16]) -> bool {
    text.lines().any(|line| {
        let mut cols = line.split_whitespace();
        let port = cols
            .nth(1)
            .and_then(|addr| addr.rsplit_once(':'))
            .and_then(|(_, p)| u16::from_str_radix(p, 16).ok());
        cols.nth(1) == Some("01") && port.is_some_and(|p| ports.contains(&p))
    })
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn count_only_established_local_preview_connections() {
    let line = " 1: 0100007F:1F90 0100007F:A020 01 00000000:00000000";
    assert!(connected(line, &[8080]));
    assert!(!connected(line, &[8081]));
    assert!(!connected(&line.replace(" 01 ", " 0A "), &[8080]));
}
