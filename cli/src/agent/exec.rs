//! Running an agent, and deciding — safely — whether another one may take over.
//!
//! The rules `air` got wrong, enforced here:
//!
//! - **Fallback needs a real signal.** Only a rate-limit/auth phrase from the agent's own error
//!   tail counts; a non-zero exit with "401" or "quota" somewhere in test output does not.
//! - **Never after a timeout or interrupt**, and **never once the working tree has changed**: a
//!   second agent must not redo side effects on top of a half-finished first one.
//! - **Timeouts kill the whole process group** (TERM, grace, KILL), so no test runner or dev
//!   server outlives the agent that started it.
//! - **A recursion guard** stops an agent that was launched by midas from launching midas again.

use super::adapter::{self, Invocation, RunSpec};
use super::config::Env;
use super::{AgentId, Permission};
use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------------------------
// Recursion guard
// ---------------------------------------------------------------------------------------------

pub const DEPTH_VAR: &str = "MIDAS_AGENT_DEPTH";
const PERMISSION_VAR: &str = "MIDAS_AGENT_PERMISSION";
pub const PARENT_VAR: &str = "MIDAS_AGENT_PARENT";
/// `air`'s variable: honored and propagated so the two tools refuse each other while both exist.
const LEGACY_DEPTH_VAR: &str = "AI_ROUTER_DEPTH";
/// Even with `--allow-nested`, nothing runs deeper than this.
pub const MAX_DEPTH: u32 = 3;

/// How many midas/air agent launches are already above this process.
pub fn depth(env: &Env) -> u32 {
    [DEPTH_VAR, LEGACY_DEPTH_VAR]
        .iter()
        .filter_map(|k| env.get(k)?.trim().parse::<u32>().ok())
        .max()
        .unwrap_or(0)
}

/// Refuse a nested launch. `Err` is the message to show.
pub fn nested_guard(env: &Env, allow_nested: bool) -> Result<(), String> {
    let d = depth(env);
    let parent = env.get(PARENT_VAR).unwrap_or("an agent");
    if d >= MAX_DEPTH {
        return Err(format!(
            "refusing to launch an agent at depth {d} (limit {MAX_DEPTH}) — this is a recursive agent loop"
        ));
    }
    if d >= 1 && !allow_nested {
        return Err(format!(
            "refusing a nested agent launch (depth {d}, started by {parent}) — pass --allow-nested if this is intended"
        ));
    }
    Ok(())
}

/// Legacy parents do not advertise a sandbox. Allow only inspection in that case.
pub fn nested_permission(env: &Env, permission: Permission) -> Result<(), String> {
    let ceiling = match env.get(PERMISSION_VAR) {
        Some("workspace-write" | "full") => Permission::WorkspaceWrite,
        _ => Permission::ReadOnly,
    };
    if depth(env) > 0 && permission > ceiling {
        return Err(format!(
            "nested launch cannot exceed {ceiling} (requested {permission})"
        ));
    }
    Ok(())
}

pub fn child_env(env: &Env, agent: AgentId, permission: Permission) -> Vec<(String, String)> {
    let next = (depth(env) + 1).to_string();
    vec![
        (DEPTH_VAR.into(), next.clone()),
        (LEGACY_DEPTH_VAR.into(), next),
        (PARENT_VAR.into(), agent.as_str().into()),
        (PERMISSION_VAR.into(), permission.as_str().into()),
    ]
}

/// Which agent CLI midas is running inside, if any (from the markers each one exports).
pub fn caller_agent(env: &Env) -> Option<AgentId> {
    // A nested process can inherit markers from several CLIs. Prefer its immediate parent.
    if depth(env) > 0 {
        if let Some(parent) = AgentId::ALL
            .into_iter()
            .find(|id| env.get(PARENT_VAR) == Some(id.as_str()))
        {
            return Some(parent);
        }
    }
    let any = |keys: &[&str]| keys.iter().any(|k| env.get(k).is_some());
    if any(&["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"]) {
        Some(AgentId::Claude)
    } else if any(&[
        "CODEX_SESSION_ID",
        "CODEX_THREAD_ID",
        "CODEX_CI",
        "CODEX_SANDBOX_NETWORK_DISABLED",
    ]) {
        Some(AgentId::Codex)
    } else if any(&["GROK_SESSION_ID", "GROK_CLI", "GROK_SANDBOX"]) {
        Some(AgentId::Grok)
    } else if any(&["ANTIGRAVITY_AGENT", "ANTIGRAVITY_CONVERSATION_ID"]) {
        Some(AgentId::Agy)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// Working-tree fingerprint
// ---------------------------------------------------------------------------------------------

pub(super) fn git_bytes(cwd: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

/// Fingerprint ignored inputs separately so a writing job can guard them too.
pub fn local_state(top: &Path) -> Option<String> {
    let mut h = Sha256::new();
    for file in [".env", ".env.local", "midas.local.toml"] {
        match top.join(file).symlink_metadata() {
            Ok(meta) => {
                h.update(file);
                h.update([meta.is_symlink() as u8, meta.is_file() as u8]);
                h.update(meta.len().to_le_bytes());
                h.update(
                    meta.modified()
                        .ok()?
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()?
                        .as_nanos()
                        .to_le_bytes(),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(format!("{:x}", h.finalize()))
}

/// A backstop for concurrent changes in the work tree: HEAD, the index and
/// status, tracked content, and each untracked file's size and mtime. `None` outside git.
/// Also cover common ignored root config files without opening their contents or following links.
pub fn tree_state(cwd: &Path) -> Option<String> {
    let top = git_bytes(cwd, &["rev-parse", "--show-toplevel"])?;
    let top = std::path::PathBuf::from(String::from_utf8_lossy(&top).trim());
    let status = git_bytes(
        cwd,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let mut h = Sha256::new();
    h.update(git_bytes(cwd, &["rev-parse", "HEAD"]).unwrap_or_default());
    h.update(&status);
    h.update(local_state(&top)?);
    // Cover staged-only changes even if the working copy is already dirty or HEAD is unborn.
    h.update(git_bytes(cwd, &["ls-files", "--stage", "-z"])?);
    h.update(git_bytes(
        cwd,
        &["diff", "--binary", "--no-ext-diff", "--no-textconv", "--"],
    )?);
    for entry in status.split(|b| *b == 0) {
        if let Some(path) = entry.strip_prefix(b"?? ") {
            let path = top.join(String::from_utf8_lossy(path).as_ref());
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                h.update(meta.len().to_le_bytes());
                if let Ok(d) = meta.modified().and_then(|m| {
                    m.duration_since(std::time::UNIX_EPOCH)
                        .map_err(std::io::Error::other)
                }) {
                    h.update(d.as_nanos().to_le_bytes());
                }
            }
        }
    }
    Some(format!("{:x}", h.finalize()))
}

// ---------------------------------------------------------------------------------------------
// Running one process
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct Outcome {
    /// `None` when the process was killed by a signal or never started.
    pub exit_code: Option<i32>,
    pub stdout: String,
    /// The tail of stderr (the agent's own diagnostics end up here).
    pub stderr: String,
    pub timed_out: bool,
    pub interrupted: bool,
    pub spawn_error: Option<String>,
    pub duration_ms: u64,
}

impl Outcome {
    pub fn code(&self) -> i32 {
        if self.timed_out {
            124
        } else if self.interrupted {
            130
        } else if self.spawn_error.is_some() {
            127
        } else {
            self.exit_code.unwrap_or(1)
        }
    }

    pub fn answer(&self, inv: &Invocation) -> String {
        inv.result_file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.stdout.clone())
    }
}

/// The seam tests replace: production spawns a process, tests return a scripted [`Outcome`].
pub trait Runner {
    fn run(
        &mut self,
        inv: &Invocation,
        cwd: &Path,
        env: &[(String, String)],
        timeout: Duration,
    ) -> Outcome;
}

/// Keep at most this much of a child's stderr.
const STDERR_KEEP: usize = 64 * 1024;

pub struct ProcessRunner {
    /// Set by the Ctrl-C/SIGTERM handler; the running child's group is then torn down.
    pub interrupted: Arc<AtomicBool>,
    /// Where the child's stderr is mirrored live (progress), if anywhere.
    pub echo: Option<crate::core::Output>,
}

// Keep the leader unreaped until the last group signal. Its PID cannot be recycled
// between observing exit and cleaning up background descendants.
#[cfg(unix)]
pub(crate) fn exited(child: &std::process::Child) -> std::io::Result<bool> {
    unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        if libc::waitid(
            libc::P_PID,
            child.id() as _,
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        ) == 0
        {
            return Ok(info.si_pid() != 0);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

#[cfg(unix)]
pub(crate) fn poll(
    child: &mut std::process::Child,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    if !exited(child)? {
        return Ok(None);
    }
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    child.wait().map(Some)
}

#[cfg(windows)]
pub(crate) fn poll(
    child: &mut std::process::Child,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    child.try_wait()
}

/// Kill the child's whole process tree and reap it. Unix: the child leads its own process group —
/// TERM the group, give it a grace window, then KILL whatever is left (grandchildren included).
/// Windows: `taskkill /T /F` fells the tree.
pub(crate) fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = child.id() as i32;
        unsafe { libc::kill(-pgid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if exited(child).unwrap_or(true) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        // The leader exiting does not mean its descendants did.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        let _ = child.wait();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .output();
        let _ = child.wait();
    }
}

/// A shared append-only sink for a job's two pipes. Keep the first write error
/// while continuing to drain both pipes so a full disk cannot deadlock the child.
type Log = Arc<Mutex<std::io::Result<std::fs::File>>>;

fn pump(
    mut from: impl Read + Send + 'static,
    keep: usize,
    echo: Option<crate::core::Output>,
    log: Option<Log>,
    stopped: Arc<AtomicBool>,
) -> (Arc<Mutex<Vec<u8>>>, std::thread::JoinHandle<()>) {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&buf);
    let handle = std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match from.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stopped.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(log) = &log {
                        let mut sink = log.lock().unwrap_or_else(|p| p.into_inner());
                        // run_logged also takes this lock after stopping us, so no
                        // delayed write can cross the next transcript header.
                        if stopped.load(Ordering::Acquire) {
                            break;
                        }
                        if let Ok(file) = &mut *sink {
                            if let Err(e) = file.write_all(&chunk[..n]) {
                                *sink = Err(e);
                            }
                        }
                    }
                    if let Some(out) = &echo {
                        out.raw_err(&chunk[..n]);
                    }
                    let mut b = sink.lock().unwrap_or_else(|p| p.into_inner());
                    b.extend_from_slice(&chunk[..n]);
                    if b.len() > keep {
                        let cut = b.len() - keep;
                        b.drain(..cut);
                    }
                }
            }
        }
    });
    (buf, handle)
}

impl Runner for ProcessRunner {
    fn run(
        &mut self,
        inv: &Invocation,
        cwd: &Path,
        env: &[(String, String)],
        timeout: Duration,
    ) -> Outcome {
        self.supervise(inv, cwd, env, timeout, None)
    }
}

impl ProcessRunner {
    /// Stream progress and checks. Structured stdout is decoded separately.
    pub fn run_logged(
        &mut self,
        inv: &Invocation,
        cwd: &Path,
        env: &[(String, String)],
        timeout: Duration,
        file: &std::fs::File,
    ) -> std::io::Result<Outcome> {
        let log = Arc::new(Mutex::new(Ok(file.try_clone()?)));
        let result = self.supervise(inv, cwd, env, timeout, Some(log.clone()));
        let sink = log.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = &*sink {
            return Err(std::io::Error::new(e.kind(), e.to_string()));
        }
        Ok(result)
    }

    fn supervise(
        &mut self,
        inv: &Invocation,
        cwd: &Path,
        env: &[(String, String)],
        timeout: Duration,
        log: Option<Log>,
    ) -> Outcome {
        if self.interrupted.load(Ordering::SeqCst) {
            return Outcome {
                interrupted: true,
                ..Default::default()
            };
        }
        let started = Instant::now();
        let mut cmd = Command::new(&inv.program);
        cmd.args(&inv.args)
            .current_dir(cwd)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(if inv.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
            #[cfg(target_os = "linux")]
            unsafe {
                let parent = libc::getpid();
                // Only async-signal-safe operations between fork and exec. Close the race
                // where the parent died before the child could arm the signal.
                cmd.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::getppid() != parent {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
        }
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return Outcome {
                    spawn_error: Some(format!("{}: {e}", inv.program)),
                    ..Outcome::default()
                }
            }
        };

        // Feed stdin from its own thread so a child that writes before it reads can't deadlock us.
        if let (Some(mut pipe), Some(text)) = (child.stdin.take(), inv.stdin.clone()) {
            std::thread::spawn(move || {
                let _ = pipe.write_all(text.as_bytes());
            });
        }
        let stopped = Arc::new(AtomicBool::new(false));
        let (out_buf, out_thread) = pump(
            child.stdout.take().expect("stdout is piped"),
            if inv.structured {
                4 * 1024 * 1024
            } else if log.is_some() {
                STDERR_KEEP
            } else {
                usize::MAX
            },
            log.as_ref().filter(|_| !inv.structured).and(self.echo),
            log.clone().filter(|_| !inv.structured),
            stopped.clone(),
        );
        let (err_buf, err_thread) = pump(
            child.stderr.take().expect("stderr is piped"),
            STDERR_KEEP,
            self.echo,
            log,
            stopped.clone(),
        );

        let mut outcome = Outcome::default();
        let status = loop {
            match poll(&mut child) {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(_) => break None,
            }
            if self.interrupted.load(Ordering::SeqCst) {
                outcome.interrupted = true;
                kill_tree(&mut child);
                break None;
            }
            if started.elapsed() >= timeout {
                outcome.timed_out = true;
                kill_tree(&mut child);
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };

        // A descendant that escaped the group could hold the pipes open; don't wait on it forever.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !(out_thread.is_finished() && err_thread.is_finished()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        stopped.store(true, Ordering::Release);
        let take = |b: &Arc<Mutex<Vec<u8>>>| {
            String::from_utf8_lossy(&b.lock().unwrap_or_else(|p| p.into_inner())).into_owned()
        };
        outcome.stdout = take(&out_buf);
        outcome.stderr = take(&err_buf);
        outcome.exit_code = status.and_then(|s| s.code());
        outcome.duration_ms = started.elapsed().as_millis() as u64;
        outcome
    }
}

// ---------------------------------------------------------------------------------------------
// The fallback decision
// ---------------------------------------------------------------------------------------------

/// A rate-limit or auth failure *as the agent CLIs phrase it*. Deliberately phrase-level: bare
/// words like "quota", "capacity", "401" or "unauthorized" appear in ordinary test output.
fn limit_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)(",
            r"rate[\s_-]?limit(?:ed|s)?\s+(?:exceeded|reached|hit|error)",
            r"|rate_limit_(?:exceeded|error)",
            r"|usage\s+limit\s+(?:reached|exceeded)",
            r"|(?:hit|reached|exceeded)\s+your\s+(?:[a-z0-9-]+\s+){0,3}limit",
            r"|too\s+many\s+requests",
            r"|quota\s+(?:exceeded|exhausted)",
            r"|insufficient_quota|resource_exhausted|overloaded_error",
            r"|out\s+of\s+credits",
            r"|(?P<auth>not\s+(?:logged|signed)\s+in|please\s+(?:log|sign)\s+in",
            r"|run\s+`?(?:(?:codex|grok|claude|agy)\s+(?:auth\s+)?login|/login)`?",
            r"|authentication_error|invalid\s+api\s+key",
            r"|(?:oauth\s+)?(?:token|session)\s+(?:has\s+)?expired",
            r"|authentication (?:required|failed)|not authenticated|login required|missing (?:credentials|api key))",
            r")"
        ))
        .expect("limit regex compiles")
    })
}

pub fn auth_signal(line: &str) -> bool {
    limit_re()
        .captures(line)
        .is_some_and(|m| m.name("auth").is_some())
}

/// The rate-limit/auth line the agent ended on, if any. Looks only at the last lines of stderr,
/// plus stdout when stdout is short enough to *be* an error message rather than a real answer.
pub fn limit_signal(stdout: &str, stderr: &str) -> Option<String> {
    const TAIL_LINES: usize = 20;
    const SHORT_STDOUT: usize = 2000;
    let mut lines: Vec<&str> = stderr.lines().rev().take(TAIL_LINES).collect();
    if stdout.len() <= SHORT_STDOUT {
        lines.extend(stdout.lines().rev().take(TAIL_LINES));
    }
    lines
        .into_iter()
        .find(|l| limit_re().is_match(l))
        .map(|l| l.trim().chars().take(200).collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The agent succeeded.
    Done,
    /// Safe to try the next agent; carries the signal that justified it.
    Fallback(String),
    /// The run failed and must stop here; carries why no fallback happened.
    Stop(String),
}

pub struct VerdictInput<'a> {
    pub outcome: &'a Outcome,
    pub permission: Permission,
    pub tree_before: &'a Option<String>,
    pub tree_after: &'a Option<String>,
    pub has_next: bool,
    pub fallback_enabled: bool,
}

pub fn verdict(i: &VerdictInput) -> Verdict {
    let o = i.outcome;
    if o.interrupted {
        return Verdict::Stop("interrupted".into());
    }
    if o.timed_out {
        return Verdict::Stop(
            "timed out — a timed-out run is never retried on another agent".into(),
        );
    }
    let can_move = |signal: String| {
        if !i.fallback_enabled {
            Verdict::Stop(format!("{signal} (fallback is off)"))
        } else if !i.has_next {
            Verdict::Stop(format!("{signal} (no other eligible agent)"))
        } else {
            Verdict::Fallback(signal)
        }
    };
    if i.tree_before.is_some() && i.tree_after.is_none() {
        return Verdict::Stop("could not verify the working tree after the run".into());
    }
    if let Some(e) = &o.spawn_error {
        // Nothing ran, so nothing can be repeated.
        return can_move(format!("could not start: {e}"));
    }
    if o.exit_code == Some(0) {
        return Verdict::Done;
    }
    let Some(signal) = limit_signal(&o.stdout, &o.stderr) else {
        return Verdict::Stop("failed without a rate-limit or auth signal".into());
    };
    // Unknown tree state (not a git repo) is only acceptable when the agent could not write.
    let unchanged = match (i.tree_before, i.tree_after) {
        (Some(a), Some(b)) => a == b,
        (None, None) => i.permission == Permission::ReadOnly,
        _ => false,
    };
    if !unchanged {
        return Verdict::Stop(format!(
            "{signal} — but the working tree changed during the run, so no other agent will retry it"
        ));
    }
    can_move(signal)
}

// ---------------------------------------------------------------------------------------------
// The attempt loop
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    pub agent: AgentId,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttemptReport {
    pub agent: AgentId,
    pub model: Option<String>,
    pub exit_code: i32,
    pub duration_ms: u64,
    /// `ok` · `failed` · `timeout` · `interrupted` · `fallback`
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub agent: AgentId,
    pub model: Option<String>,
    pub permission: Permission,
    pub exit_code: i32,
    /// The agent's answer (its final message).
    pub output: String,
    pub attempts: Vec<AttemptReport>,
    /// Whether the work tree differs from before the run (`null` outside git).
    pub tree_changed: Option<bool>,
    /// A read-only run that nonetheless changed the work tree.
    pub read_only_violation: bool,
}

pub struct Plan<'a> {
    pub attempts: &'a [Attempt],
    pub permission: Permission,
    pub prompt: &'a str,
    pub cwd: &'a Path,
    pub in_git: bool,
    pub fallback: bool,
    pub timeout: Duration,
    /// A private directory for per-attempt prompt/result files.
    pub scratch: &'a Path,
    pub env: &'a Env,
}

/// Run the first attempt; move to the next only when [`verdict`] says it is safe. `tree` reports
/// the work-tree fingerprint; `note` receives a human line for each fallback.
pub fn run_with_fallback<G>(
    plan: &Plan,
    runner: &mut dyn Runner,
    tree: &mut dyn FnMut() -> Option<String>,
    note: &mut dyn FnMut(String),
    track: impl Fn(AgentId, Option<&str>) -> G,
) -> std::io::Result<RunReport> {
    let initial = tree();
    if plan.in_git && initial.is_none() {
        return Err(std::io::Error::other(
            "could not fingerprint git working tree",
        ));
    }
    let mut before = initial.clone();
    let mut reports: Vec<AttemptReport> = Vec::new();
    let mut last: Option<(Attempt, i32, String)> = None;

    for (idx, attempt) in plan.attempts.iter().enumerate() {
        let scratch = plan.scratch.join(format!("attempt-{idx}"));
        std::fs::create_dir_all(&scratch)?;
        let inv = adapter::build(&RunSpec {
            private_prompt: false,
            agent: attempt.agent,
            permission: plan.permission,
            model: attempt.model.as_deref(),
            effort: attempt.effort.as_deref(),
            prompt: plan.prompt,
            cwd: plan.cwd,
            scratch: &scratch,
            in_git: plan.in_git,
        })?;
        for (path, body) in &inv.files {
            std::fs::write(path, body)?;
        }
        let call = track(attempt.agent, attempt.model.as_deref());
        let outcome = runner.run(
            &inv,
            plan.cwd,
            &child_env(plan.env, attempt.agent, plan.permission),
            plan.timeout,
        );
        drop(call);
        let after = tree();
        let v = verdict(&VerdictInput {
            outcome: &outcome,
            permission: plan.permission,
            tree_before: &before,
            tree_after: &after,
            has_next: idx + 1 < plan.attempts.len(),
            fallback_enabled: plan.fallback,
        });

        let exit_code = outcome.code();
        let output = outcome.answer(&inv);
        let (result, detail) = match &v {
            Verdict::Done => ("ok", None),
            Verdict::Fallback(signal) => ("fallback", Some(signal.clone())),
            Verdict::Stop(why) if outcome.timed_out => ("timeout", Some(why.clone())),
            Verdict::Stop(why) if outcome.interrupted => ("interrupted", Some(why.clone())),
            Verdict::Stop(why) => ("failed", Some(why.clone())),
        };
        reports.push(AttemptReport {
            agent: attempt.agent,
            model: attempt.model.clone(),
            exit_code,
            duration_ms: outcome.duration_ms,
            result,
            detail,
        });
        last = Some((attempt.clone(), exit_code, output));

        before = after;
        match v {
            Verdict::Fallback(signal) => {
                let next = plan.attempts[idx + 1].agent;
                note(format!("{} → {next}: {signal}", attempt.agent));
            }
            Verdict::Done | Verdict::Stop(_) => break,
        }
    }

    let (attempt, exit_code, output) =
        last.ok_or_else(|| std::io::Error::other("no agent to run"))?;
    // Use the same observation as the fallback decision. A later successful
    // probe must not mask a lost Git fingerprint.
    let tree_changed = match (&initial, &before) {
        (None, None) => None,
        _ => Some(initial != before),
    };
    Ok(RunReport {
        agent: attempt.agent,
        model: attempt.model,
        permission: plan.permission,
        exit_code,
        output,
        attempts: reports,
        tree_changed,
        read_only_violation: plan.permission == Permission::ReadOnly && tree_changed == Some(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env(pairs: &[(&str, &str)]) -> Env {
        Env(pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<BTreeMap<_, _>>())
    }

    // ---- recursion guard ----

    #[test]
    fn nested_launches_are_refused_unless_allowed_and_capped_regardless() {
        assert!(nested_guard(&env(&[]), false).is_ok());
        let one = env(&[(DEPTH_VAR, "1"), (PARENT_VAR, "codex")]);
        let e = nested_guard(&one, false).unwrap_err();
        assert!(e.contains("codex") && e.contains("--allow-nested"), "{e}");
        assert!(nested_guard(&one, true).is_ok());
        let deep = env(&[(DEPTH_VAR, "3")]);
        assert!(
            nested_guard(&deep, true).is_err(),
            "the cap ignores --allow-nested"
        );
        // air's variable counts too, and garbage is not a depth.
        assert_eq!(depth(&env(&[("AI_ROUTER_DEPTH", "2")])), 2);
        assert_eq!(depth(&env(&[(DEPTH_VAR, "nope")])), 0);
    }

    #[test]
    fn child_env_goes_one_level_deeper() {
        let vars = child_env(
            &env(&[(DEPTH_VAR, "1")]),
            AgentId::Grok,
            Permission::WorkspaceWrite,
        );
        assert!(vars.contains(&(PERMISSION_VAR.into(), "workspace-write".into())));
        assert!(vars.contains(&(DEPTH_VAR.to_string(), "2".to_string())));
        assert!(vars.contains(&("AI_ROUTER_DEPTH".to_string(), "2".to_string())));
        assert!(vars.contains(&(PARENT_VAR.to_string(), "grok".to_string())));
    }

    /// Regression from air: an air test changed its answer under `CLAUDECODE=1`. Detection here reads
    /// only the env it is handed, so it is the same wherever the tests run.
    #[test]
    fn caller_detection_reads_only_the_given_env() {
        assert_eq!(caller_agent(&env(&[])), None);
        assert_eq!(
            caller_agent(&env(&[("CLAUDECODE", "1")])),
            Some(AgentId::Claude)
        );
        assert_eq!(
            caller_agent(&env(&[("CODEX_THREAD_ID", "t")])),
            Some(AgentId::Codex)
        );
        assert_eq!(
            caller_agent(&env(&[("GROK_SESSION_ID", "s")])),
            Some(AgentId::Grok)
        );
        assert_eq!(
            caller_agent(&env(&[("ANTIGRAVITY_AGENT", "1")])),
            Some(AgentId::Agy)
        );
        assert_eq!(
            caller_agent(&env(&[("CLAUDECODE", "")])),
            None,
            "empty is unset"
        );
    }

    // ---- limit signals ----

    /// Regression from air: each of these made air fall back (and re-run a side-effecting task).
    #[test]
    fn test_output_is_not_a_limit_signal() {
        for text in [
            "AssertionError: expected capacity 10 got 9",
            "HTTP 401 Unauthorized from api under test",
            "test_quota failed",
            "FAILED tests/test_rate.py::test_rate_limit_header - assert 429 == 200",
            "error: the service is overloaded with warnings",
            "quota: 5 remaining",
        ] {
            assert_eq!(limit_signal("", text), None, "{text}");
        }
    }

    #[test]
    fn real_agent_limit_and_auth_errors_are_signals() {
        for text in [
            "Error: rate limit exceeded, retry in 3600s",
            "You've hit your usage limit. Upgrade to Pro or try again at 9pm.",
            "Claude usage limit reached. Your limit will reset at 8pm.",
            "API Error: 429 Too Many Requests",
            "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\"}}",
            "ERROR: Not logged in. Run `codex login` to authenticate.",
            "Please run /login",
            "quota exceeded for model gemini-4-neon-high",
            "OAuth token has expired",
        ] {
            assert!(limit_signal("", text).is_some(), "{text}");
        }
    }

    #[test]
    fn stdout_counts_only_when_it_is_short_enough_to_be_the_error() {
        // claude -p prints its limit error on stdout.
        assert!(limit_signal("Claude usage limit reached.", "").is_some());
        // A long answer that happens to discuss rate limits is not an error.
        let essay = format!(
            "{}\nHandle the case where the rate limit exceeded.\n",
            "x".repeat(3000)
        );
        assert_eq!(limit_signal(&essay, ""), None);
        // Only the tail of stderr is read.
        let early = format!("rate limit exceeded\n{}", "progress line\n".repeat(40));
        assert_eq!(limit_signal("", &early), None);
    }

    // ---- verdict ----

    fn failed(stderr: &str) -> Outcome {
        Outcome {
            exit_code: Some(1),
            stderr: stderr.into(),
            ..Outcome::default()
        }
    }

    fn judge(
        o: &Outcome,
        permission: Permission,
        before: Option<&str>,
        after: Option<&str>,
    ) -> Verdict {
        verdict(&VerdictInput {
            outcome: o,
            permission,
            tree_before: &before.map(str::to_string),
            tree_after: &after.map(str::to_string),
            has_next: true,
            fallback_enabled: true,
        })
    }

    const LIMIT: &str = "Error: rate limit exceeded";

    #[test]
    fn fallback_only_on_a_real_signal_with_an_unchanged_tree() {
        let w = Permission::WorkspaceWrite;
        assert!(matches!(
            judge(&failed(LIMIT), w, Some("a"), Some("a")),
            Verdict::Fallback(_)
        ));
        // Same signal, but the agent already edited files.
        let v = judge(&failed(LIMIT), w, Some("a"), Some("b"));
        assert!(
            matches!(&v, Verdict::Stop(why) if why.contains("working tree changed")),
            "{v:?}"
        );
        // An ordinary failure.
        assert!(matches!(
            judge(
                &failed("AssertionError: expected capacity 10 got 9"),
                w,
                Some("a"),
                Some("a")
            ),
            Verdict::Stop(_)
        ));
        // Success is success, whatever stderr says.
        let ok = Outcome {
            exit_code: Some(0),
            stderr: LIMIT.into(),
            ..Outcome::default()
        };
        assert_eq!(judge(&ok, w, Some("a"), Some("a")), Verdict::Done);
    }

    /// Regression from air: air moved to the next agent on TimeoutExpired.
    #[test]
    fn never_fallback_after_a_timeout_or_an_interrupt() {
        let mut o = failed(LIMIT);
        o.timed_out = true;
        o.exit_code = None;
        let v = judge(&o, Permission::ReadOnly, Some("a"), Some("a"));
        assert!(
            matches!(&v, Verdict::Stop(why) if why.contains("timed out")),
            "{v:?}"
        );
        let mut o = failed(LIMIT);
        o.interrupted = true;
        assert!(matches!(
            judge(&o, Permission::ReadOnly, Some("a"), Some("a")),
            Verdict::Stop(_)
        ));
    }

    #[test]
    fn unknown_tree_state_fails_closed_for_writing_profiles() {
        // Not a git repo: we cannot prove nothing changed.
        assert!(matches!(
            judge(&failed(LIMIT), Permission::WorkspaceWrite, None, None),
            Verdict::Stop(_)
        ));
        assert!(matches!(
            judge(&failed(LIMIT), Permission::Full, Some("a"), None),
            Verdict::Stop(_)
        ));
        // A read-only agent could not have written.
        assert!(matches!(
            judge(&failed(LIMIT), Permission::ReadOnly, None, None),
            Verdict::Fallback(_)
        ));
    }

    #[test]
    fn fallback_respects_the_switch_and_the_candidate_list() {
        let o = failed(LIMIT);
        let base = |has_next, fallback_enabled| {
            verdict(&VerdictInput {
                outcome: &o,
                permission: Permission::ReadOnly,
                tree_before: &None,
                tree_after: &None,
                has_next,
                fallback_enabled,
            })
        };
        assert!(matches!(base(true, false), Verdict::Stop(why) if why.contains("fallback is off")));
        assert!(matches!(base(false, true), Verdict::Stop(why) if why.contains("no other")));
        // A CLI that could not start ran nothing — moving on is safe.
        let missing = Outcome {
            spawn_error: Some("grok: not found".into()),
            ..Outcome::default()
        };
        assert!(matches!(
            judge(&missing, Permission::Full, Some("a"), Some("a")),
            Verdict::Fallback(_)
        ));
    }

    // ---- the attempt loop, with a scripted runner (no real CLI is ever started) ----

    struct Scripted {
        outcomes: Vec<Outcome>,
        seen: Vec<Invocation>,
        envs: Vec<Vec<(String, String)>>,
    }

    impl Runner for Scripted {
        fn run(
            &mut self,
            inv: &Invocation,
            _: &Path,
            env: &[(String, String)],
            _: Duration,
        ) -> Outcome {
            self.seen.push(inv.clone());
            self.envs.push(env.to_vec());
            // Play the part of `codex -o`: leave a final message where the CLI would.
            if let Some(f) = &inv.result_file {
                let _ = std::fs::write(f, "final message from codex");
            }
            self.outcomes.remove(0)
        }
    }

    fn attempts(ids: &[AgentId]) -> Vec<Attempt> {
        ids.iter()
            .map(|a| Attempt {
                agent: *a,
                model: None,
                effort: None,
            })
            .collect()
    }

    fn run_plan(
        ids: &[AgentId],
        permission: Permission,
        outcomes: Vec<Outcome>,
        trees: Vec<Option<&str>>,
    ) -> (RunReport, Scripted, Vec<String>) {
        let scratch = tempfile::tempdir().unwrap();
        let attempts = attempts(ids);
        let e = env(&[]);
        let plan = Plan {
            attempts: &attempts,
            permission,
            prompt: "do it",
            cwd: Path::new("work"),
            in_git: true,
            fallback: true,
            timeout: Duration::from_secs(5),
            scratch: scratch.path(),
            env: &e,
        };
        let mut runner = Scripted {
            outcomes,
            seen: vec![],
            envs: vec![],
        };
        let mut trees = trees.into_iter();
        let mut last = None;
        let mut tree = || {
            if let Some(t) = trees.next() {
                last = t.map(str::to_string);
            }
            last.clone()
        };
        let mut notes = Vec::new();
        let report = run_with_fallback(
            &plan,
            &mut runner,
            &mut tree,
            &mut |n| notes.push(n),
            |_, _| (),
        )
        .unwrap();
        (report, runner, notes)
    }

    fn ok(stdout: &str) -> Outcome {
        Outcome {
            exit_code: Some(0),
            stdout: stdout.into(),
            ..Outcome::default()
        }
    }

    #[test]
    fn a_rate_limited_agent_hands_over_to_the_next() {
        let (report, runner, notes) = run_plan(
            &[AgentId::Claude, AgentId::Grok],
            Permission::WorkspaceWrite,
            vec![failed(LIMIT), ok("done by grok")],
            vec![Some("t0")],
        );
        assert_eq!(report.agent, AgentId::Grok);
        assert_eq!(report.exit_code, 0);
        assert_eq!(report.output, "done by grok");
        assert_eq!(report.attempts.len(), 2);
        assert_eq!(report.attempts[0].result, "fallback");
        assert_eq!(report.attempts[1].result, "ok");
        assert_eq!(report.tree_changed, Some(false));
        assert_eq!(notes.len(), 1);
        assert_eq!(runner.seen[0].program, "claude");
        assert_eq!(runner.seen[1].program, "grok");
        // Each child is told it is one level deep.
        assert!(runner.envs[1].contains(&(DEPTH_VAR.to_string(), "1".to_string())));
    }

    #[test]
    fn a_dirty_tree_stops_the_chain() {
        // initial t0, after the first attempt t1: the agent edited files before being limited.
        let (report, runner, notes) = run_plan(
            &[AgentId::Claude, AgentId::Grok],
            Permission::WorkspaceWrite,
            vec![failed(LIMIT)],
            vec![Some("t0"), Some("t1")],
        );
        assert_eq!(report.agent, AgentId::Claude);
        assert_eq!(report.exit_code, 1);
        assert_eq!(runner.seen.len(), 1, "grok must not be started");
        assert!(notes.is_empty());
        assert_eq!(report.attempts[0].result, "failed");
        assert_eq!(report.tree_changed, Some(true));
        assert!(!report.read_only_violation);
    }

    #[test]
    fn a_timeout_stops_the_chain_with_exit_124() {
        let (report, runner, _) = run_plan(
            &[AgentId::Codex, AgentId::Claude],
            Permission::ReadOnly,
            vec![Outcome {
                timed_out: true,
                ..Outcome::default()
            }],
            vec![Some("t0")],
        );
        assert_eq!(report.exit_code, 124);
        assert_eq!(report.attempts[0].result, "timeout");
        assert_eq!(runner.seen.len(), 1);
    }

    #[test]
    fn codex_output_comes_from_its_final_message_file() {
        let (report, runner, _) = run_plan(
            &[AgentId::Codex],
            Permission::ReadOnly,
            vec![ok("streamed transcript…")],
            vec![Some("t0")],
        );
        assert_eq!(report.output, "final message from codex");
        assert_eq!(runner.seen[0].stdin.as_deref(), Some("do it"));
    }

    #[test]
    fn losing_a_git_fingerprint_blocks_fallback_and_invalidates_read_only_results() {
        for outcome in [ok("reviewed"), failed(LIMIT)] {
            let (report, runner, _) = run_plan(
                &[AgentId::Claude, AgentId::Grok],
                Permission::ReadOnly,
                vec![outcome],
                vec![Some("t0"), None, Some("t0")],
            );
            assert_eq!(runner.seen.len(), 1);
            assert!(report.read_only_violation);
        }
    }

    #[test]
    fn a_read_only_run_that_changes_the_tree_is_flagged() {
        let (report, _, _) = run_plan(
            &[AgentId::Claude],
            Permission::ReadOnly,
            vec![ok("reviewed")],
            vec![Some("t0"), Some("t1")],
        );
        assert!(report.read_only_violation);
    }

    // ---- the real process runner, driven with `sh` (never an agent CLI) ----

    #[cfg(unix)]
    fn sh(script: &str, stdin: Option<&str>) -> Invocation {
        Invocation {
            program: "sh".into(),
            args: vec!["-c".into(), script.into()],
            stdin: stdin.map(str::to_string),
            files: vec![],
            result_file: None,
            structured: false,
        }
    }

    #[cfg(unix)]
    fn runner() -> ProcessRunner {
        ProcessRunner {
            interrupted: Arc::new(AtomicBool::new(false)),
            echo: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_process_runner_pipes_stdin_and_captures_both_streams() {
        let o = runner().run(
            &sh(
                "cat; echo \"depth=$MIDAS_AGENT_DEPTH\" >&2; exit 3",
                Some("hello"),
            ),
            Path::new("/"),
            &[(DEPTH_VAR.to_string(), "1".to_string())],
            Duration::from_secs(10),
        );
        assert_eq!(o.exit_code, Some(3));
        assert_eq!(o.stdout, "hello");
        assert_eq!(o.stderr.trim(), "depth=1");
        assert!(!o.timed_out && o.spawn_error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn stdin_is_closed_when_there_is_no_prompt_to_pipe() {
        // `cat` returns at once on a closed stdin instead of waiting on an inherited pipe.
        let o = runner().run(
            &sh("cat; echo done", None),
            Path::new("/"),
            &[],
            Duration::from_secs(10),
        );
        assert_eq!(o.stdout.trim(), "done");
    }

    /// Regression from air: air's timeout left grandchildren running.
    #[cfg(unix)]
    #[test]
    fn a_timeout_kills_the_whole_process_group() {
        let started = Instant::now();
        let o = runner().run(
            &sh("sleep 60 & echo $!; sleep 60", None),
            Path::new("/"),
            &[],
            Duration::from_millis(400),
        );
        assert!(o.timed_out);
        assert_eq!(o.exit_code, None);
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "teardown must not hang"
        );
        let grandchild: i32 = o.stdout.trim().parse().expect("the script printed a pid");
        // Reaped by init or not, it must be gone (signal 0 probes liveness) or a zombie at most.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut alive = true;
        while Instant::now() < deadline {
            let stat =
                std::fs::read_to_string(format!("/proc/{grandchild}/stat")).unwrap_or_default();
            let zombie = stat
                .rsplit(')')
                .next()
                .is_some_and(|s| s.trim_start().starts_with('Z'));
            if unsafe { libc::kill(grandchild, 0) } != 0 || zombie {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive, "the background sleep survived the timeout");
    }

    #[cfg(unix)]
    #[test]
    fn an_interrupt_tears_the_child_down() {
        let flag = Arc::new(AtomicBool::new(true));
        let mut r = ProcessRunner {
            interrupted: flag,
            echo: None,
        };
        let o = r.run(
            &sh("sleep 60", None),
            Path::new("/"),
            &[],
            Duration::from_secs(60),
        );
        assert!(o.interrupted && !o.timed_out);
    }

    #[test]
    fn a_missing_binary_is_a_spawn_error() {
        let inv = Invocation {
            program: "midas-test-no-such-agent-cli".into(),
            args: vec![],
            stdin: None,
            files: vec![],
            result_file: None,
            structured: false,
        };
        let mut r = ProcessRunner {
            interrupted: Arc::new(AtomicBool::new(false)),
            echo: None,
        };
        let o = r.run(&inv, Path::new("."), &[], Duration::from_secs(5));
        assert!(o.spawn_error.is_some());
    }

    #[test]
    fn stopped_pump_ignores_late_bytes() {
        let file = tempfile::tempfile().unwrap();
        let sink = Arc::new(Mutex::new(Ok(file.try_clone().unwrap())));
        let (buf, handle) = pump(
            &b"late"[..],
            32,
            None,
            Some(sink),
            Arc::new(AtomicBool::new(true)),
        );
        handle.join().unwrap();
        assert!(buf.lock().unwrap().is_empty());
        assert_eq!(file.metadata().unwrap().len(), 0);
    }

    #[test]
    fn tree_state_changes_with_tracked_and_untracked_edits() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        let clean = tree_state(dir.path()).unwrap();
        assert_eq!(
            tree_state(dir.path()).unwrap(),
            clean,
            "stable when nothing changes"
        );

        std::fs::write(dir.path().join("a.txt"), "two\n").unwrap();
        let edited = tree_state(dir.path()).unwrap();
        assert_ne!(edited, clean);
        // A further edit to an already-dirty file still registers.
        std::fs::write(dir.path().join("a.txt"), "three\n").unwrap();
        let edited_again = tree_state(dir.path()).unwrap();
        assert_ne!(edited_again, edited);

        std::fs::write(dir.path().join("new.txt"), "x").unwrap();
        let untracked = tree_state(dir.path()).unwrap();
        assert_ne!(untracked, edited_again);
        // …and so does growing an already-untracked file.
        std::fs::write(dir.path().join("new.txt"), "xyz").unwrap();
        assert_ne!(tree_state(dir.path()).unwrap(), untracked);
    }
}
