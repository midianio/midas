//! Transient scopes keep the existing foreground supervisor, environment and pipes.
//! Every launch gets a unique name and a separately checked ownership description.
use super::{
    adapter::Invocation,
    config::Limits,
    exec::{Outcome, ProcessRunner, Runner},
};
use crate::core::Output;
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

pub fn available() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("MIDAS_NO_SYSTEMD").is_none()
        && crate::proc::on_path("systemd-run").is_some()
}

fn control(args: &[&str]) -> Outcome {
    ProcessRunner {
        interrupted: Arc::new(AtomicBool::new(false)),
        echo: None,
    }
    .run(
        &Invocation {
            program: "systemctl".into(),
            args: std::iter::once("--user")
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect(),
            files: vec![],
            result_file: None,
            structured: false,
            stdin: None,
        },
        Path::new("."),
        &[],
        Duration::from_secs(if args[0] == "stop" { 10 } else { 4 }),
    )
}

fn slice(bytes: u64) -> String {
    format!("midas-p{bytes}.slice")
}

pub fn cap_slice(bytes: u64, restore: bool) -> Result<()> {
    ensure!(available(), "systemd-run unavailable or disabled");
    let name = slice(bytes);
    let value = if restore {
        "infinity".to_owned()
    } else {
        bytes.to_string()
    };
    let result = control(&[
        "set-property",
        "--runtime",
        &name,
        &format!("MemoryMax={value}"),
    ]);
    ensure!(
        result.code() == 0,
        "cannot set {name} memory cap (systemctl exit {}) {}",
        result.code(),
        result
            .spawn_error
            .as_deref()
            .unwrap_or(result.stderr.trim())
    );
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Unit {
    pub name: String,
    pub label: String,
}

impl Unit {
    pub fn new(job: &str, attempt: u32, step: usize) -> Result<Self> {
        let mut nonce = [0u8; 16];
        fs::File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        Ok(Self {
            name: format!("midas-{job}-{attempt}-{step}.scope"),
            label: format!("midas-{:032x}", u128::from_le_bytes(nonce)),
        })
    }

    /// A name by itself cannot prove ownership. A collected scope needs no stop.
    pub fn stop(&self, job: &str, attempt: u32, step: usize, oom: &mut bool) -> Result<()> {
        ensure!(available(), "systemd cleanup unavailable or disabled");
        ensure!(
            self.name == format!("midas-{job}-{attempt}-{step}.scope")
                && self
                    .label
                    .strip_prefix("midas-")
                    .is_some_and(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit())),
            "invalid stored unit identity"
        );
        let show = control(&[
            "show",
            "--property=LoadState,Description,Result",
            "--value",
            &self.name,
        ]);
        if show.stdout.lines().any(|line| line == "not-found") {
            return Ok(());
        }
        ensure!(
            show.code() == 0 && show.stdout.lines().any(|line| line == self.label),
            "refusing to stop unowned {}",
            self.name
        );
        *oom |= show.stdout.lines().any(|line| line == "oom-kill");
        let stopped = control(&["stop", &self.name]);
        ensure!(stopped.code() == 0, "could not stop {}", self.name);
        Ok(())
    }
}

pub struct Step {
    pub unit: Option<Unit>,
    pub limits: Limits,
    pub dir: PathBuf,
    pub out: Output,
    pub job: String,
    pub attempt: u32,
}

impl Step {
    pub fn run(
        &self,
        inv: &Invocation,
        mut env: Vec<(String, String)>,
        mut launch: impl FnMut(&Invocation, &[(String, String)]) -> Result<Outcome>,
    ) -> Result<Outcome> {
        env.push(("MIDAS_JOB_ID".into(), self.job.clone()));
        env.push(("MIDAS_JOB_ATTEMPT".into(), self.attempt.to_string()));
        let Some(unit) = &self.unit else {
            return launch(inv, &env);
        };
        // One exclusive claim shared by both paths. A nonzero work command,
        // including exit 1 or 127, must never be replayed as a launcher failure.
        let claim = self.dir.join(format!("{}.started", unit.name));
        let mut args = vec![
            "--user".into(),
            "--scope".into(),
            "--quiet".into(),
            "--property=TimeoutStopSec=5s".into(),
            "--property=OOMPolicy=stop".into(),
            "--expand-environment=no".into(),
            format!("--slice={}", slice(self.limits.slice_memory_max)),
            format!("--unit={}", unit.name),
            format!("--description={}", unit.label),
            format!("--property=MemoryHigh={}", self.limits.memory_high),
            format!("--property=MemoryMax={}", self.limits.memory_max),
            "--".into(),
            "/bin/sh".into(),
            "-c".into(),
            r#"set -C; : > "$1" || exit 125; shift; exec "$@""#.into(),
            "midas-scope".into(),
            claim
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("non-UTF8 state path"))?
                .into(),
            inv.program.clone(),
        ];
        args.extend_from_slice(&inv.args);
        let wrapped = Invocation {
            program: "systemd-run".into(),
            args,
            stdin: inv.stdin.clone(),
            files: vec![],
            result_file: None,
            structured: inv.structured,
        };
        // A preview can remain in this scope after the command leader exits.
        // Handoff closes preview admission before stopping any residual scope.
        let result = launch(&wrapped, &env)?;
        if result.interrupted || result.timed_out || claim.try_exists()? {
            return Ok(result);
        }
        // A launcher that returned without exec (even with exit zero) ran no work.
        fs::File::create_new(&claim)?;
        self.out.warn("systemd-run did not start the command, falling back to a plain process group without memory limits");
        launch(inv, &env)
    }
}
