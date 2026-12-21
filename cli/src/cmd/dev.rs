//! `midas dev` — the one-command dev orchestrator. Runs the `[dev].processes` from `midas.toml`
//! concurrently with prefixed, color-coded streaming output, and (when `[dev].tunnel = true`) raises
//! the pscale tunnel — using the `[flow]` config + the paired branch for the current git branch —
//! before the processes start. One Ctrl-C tears the whole group down (each process leads its own
//! process group, so `cargo run`'s child server is killed too, not orphaned).
//!
//! A process with `watch` paths gets the watch-and-restart loop (for anything that doesn't
//! hot-reload itself, i.e. `cargo run`): any change under those paths kills the process's whole
//! tree and respawns it, debounced so a save-burst restarts once. A watched process that exits —
//! e.g. `cargo run` on a compile error — stays down until the next change instead of ending the
//! session. `--no-watch` disables all watchers for the run.
//!
//! Declared `port`s (and the tunnel's) are preflighted before anything spawns, as are leftover
//! listeners whose cwd or executable lives under this project — an orphaned `cargo run` child
//! after a killed `midas` is the usual case, and it will not have been declared if the process
//! omitted `port`. A stale listener would otherwise surface as a mid-startup `AddrInUse` panic,
//! or worse, a dev server silently hopping to another port while everything configured against
//! the real one breaks. Reclaim declared project listeners through their preview when managed.
//!
//! Each git worktree is its own instance (`flow::instance`): a linked worktree's slot shifts every
//! declared port and the tunnel's, each process gets `PORT` plus the rendered `[dev] env`, and with
//! `[dev] proxy` set the instance is served at `<name>.<project>.localhost` through `midas proxy`.

use crate::cmd::proxy;
use crate::core::exit::{CliError, CliResult};
use crate::core::Ctx;
use crate::flow::config::{pscale_branch_from_git, FlowConfig};
use crate::flow::instance::{self, Instance, TemplateVars};
use crate::manifest::{DevProcess, Manifest};
use notify::Watcher;
use procgroup::Group;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, IsTerminal};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

/// ANSI fg colors cycled across processes; the tunnel always gets the first (blue).
const COLORS: &[&str] = &["34", "36", "35", "32", "33", "31"]; // blue cyan magenta green yellow red

/// Restart no sooner than this after the last change event, so a burst of saves (editor
/// format-on-save, `git checkout`) restarts once, not once per file.
const DEBOUNCE: Duration = Duration::from_millis(300);

pub(super) mod preview;

#[derive(clap::Args)]
pub struct Options {
    /// Run named processes.
    only: Vec<String>,
    /// Pin all live previews in this project.
    #[arg(long, conflicts_with_all=["unpin_running","only","pin","job","kill_ports","no_watch","idle_seconds"])]
    pin_running: bool,
    /// Restart the idle timer on all live previews in this project.
    #[arg(long, conflicts_with_all=["only","pin","job","kill_ports","no_watch","idle_seconds"])]
    unpin_running: bool,
    /// Disable watch and restart.
    #[arg(long)]
    no_watch: bool,
    /// Release declared ports held by this project's previews or leftover processes.
    #[arg(long)]
    kill_ports: bool,
    /// Exempt this preview from idle shutdown.
    #[arg(long)]
    pin: bool,
    /// Stop after this much inactivity, unless pinned (default: 1800 for jobs, never otherwise).
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    idle_seconds: Option<u64>,
    /// Attach to a running job in this checkout. Handoff stops even pinned previews.
    #[arg(long)]
    job: Option<String>,
}

pub fn run(ctx: &Ctx, opts: Options) -> CliResult {
    let only = &opts.only;
    let start = crate::manifest::resolve_root(&ctx.global).map_err(CliError::tool)?;
    let (manifest, root) = match Manifest::find(&start).map_err(CliError::tool)? {
        Some((m, r)) => (m, r),
        None => {
            return Err(CliError::usage(
                "no midas.toml found — run from a midas project (or pass --root)",
            ))
        }
    };

    if opts.pin_running || opts.unpin_running {
        let pinned = opts.pin_running;
        let count = preview::pin(&root, pinned).map_err(|e| CliError::expected(e.to_string()))?;
        ctx.out.data(
            &serde_json::json!({"pinned":pinned,"previews":count}),
            |_| {
                format!(
                    "{count} preview(s) {}pinned",
                    if pinned { "" } else { "un" }
                )
            },
        );
        return Ok(());
    }
    let branch = crate::proc::capture(
        "git",
        &["-C", &root.to_string_lossy(), "branch", "--show-current"],
    )
    .unwrap_or_default();
    let (inst, project) = resolve_instance(ctx, &root, branch.trim())?;
    let mut cfg = FlowConfig::from_manifest(&manifest);
    cfg.port = inst.port(cfg.port);
    if inst.slot > 0 {
        ctx.out.step(format!(
            "instance {} — slot {}, ports +{}",
            inst.name,
            inst.slot,
            inst.offset()
        ));
    }

    // Build the run list: the tunnel (if enabled) first, then the configured processes.
    let mut procs: Vec<DevProcess> = Vec::new();
    let mut tunnel_port: Option<u16> = None;
    if manifest.dev.tunnel {
        let branch = tunnel_branch(ctx, &manifest, &cfg);
        ctx.out.step(format!(
            "tunnel → {} branch {branch} on :{}",
            cfg.db, cfg.port
        ));
        procs.push(DevProcess {
            name: "db".into(),
            cmd: format!(
                "pscale connect {} {} --org {} --port {}",
                cfg.db, branch, cfg.org, cfg.port
            ),
            cwd: None,
            watch: Vec::new(),
            port: Some(cfg.port),
            env: BTreeMap::new(),
        });
        tunnel_port = Some(cfg.port);
    }
    procs.extend(manifest.dev.processes.iter().cloned().map(|mut p| {
        p.port = p.port.map(|port| inst.port(port));
        p
    }));
    // Every declared port, before the `only` filter: `{port.api}` must resolve while running `web`.
    let ports: BTreeMap<String, u16> = procs
        .iter()
        .filter_map(|p| p.port.map(|port| (p.name.clone(), port)))
        .collect();
    let proxy_target = match &manifest.dev.proxy {
        Some(name) => Some(*ports.get(name).ok_or_else(|| {
            CliError::usage(format!(
                "[dev] proxy = {name:?} names no process with a `port`"
            ))
        })?),
        None => None,
    };
    if opts.no_watch {
        for p in &mut procs {
            p.watch.clear();
        }
    }

    // Optional positional filter: `midas dev api web` runs only those (the tunnel always runs).
    if !only.is_empty() {
        procs.retain(|p| p.name == "db" || only.iter().any(|o| o == &p.name));
    }
    if procs.is_empty() {
        return Err(CliError::usage(
            "no [dev] processes configured in midas.toml (add a [dev] section with `processes`)",
        ));
    }

    // Preflight: every declared port — and leftover listeners from this project — must be
    // free before anything spawns. Fail (or, with --kill-ports, reclaim) while nothing has
    // started yet. The project scan still reports undeclared ports:
    // midian-style manifests list `api` without `port = 8080`, and a previous `midas`
    // that died hard leaves `target/debug/server` orphaned on 8080.
    let others = other_worktrees(&root);
    ensure_ports_free(ctx, &procs, opts.kill_ports, &root, &others)?;
    let mut preview = match preview::Preview::start(
        &root,
        &opts,
        procs.iter().filter_map(|p| p.port).collect(),
    ) {
        Ok(p) => Some(p),
        Err(e) if opts.job.is_some() => return Err(CliError::expected(format!("{e:#}"))),
        Err(e) => {
            ctx.out.warn(format!("preview tracking disabled ({e:#})"));
            None
        }
    };

    // Preflight: a JS process whose deps aren't installed dies with `vite: command not found` (127).
    // Install them once, up front, so `midas dev` works straight after `midas touch project`.
    ensure_js_deps(ctx, &procs, &root)?;

    // The `.localhost` front door. A proxy that can't start (port 80 taken by something else) is a
    // warning, not a failure: the host still resolves to loopback, just on the process's own port.
    let host = inst.host(&project);
    let mut route: Option<proxy::Route> = None;
    let url = match proxy_target {
        Some(target) => match proxy::ensure_running() {
            Ok(proxy_port) => {
                route = Some(proxy::Route {
                    host: host.clone(),
                    port: target,
                    pid: std::process::id(),
                    root: root.clone(),
                });
                proxy::url_for(&host, proxy_port)
            }
            Err(e) => {
                ctx.out.warn(format!(
                    "proxy unavailable ({e}) — serving {host} on :{target} directly"
                ));
                format!("http://{host}:{target}")
            }
        },
        None => String::new(),
    };
    let envs = process_envs(&manifest, &procs, &inst, &ports, &url, &host)?;
    if let Some(r) = &route {
        if let Err(e) = proxy::register(r.clone()) {
            ctx.out
                .warn(format!("could not register {host} with the proxy: {e}"));
            route = None;
        }
    }
    if !url.is_empty() {
        ctx.out.success(format!("serving {url}"));
    }

    let color = !ctx.global.no_color
        && std::env::var_os("NO_COLOR").is_none()
        && std::io::stderr().is_terminal();

    let mut migrate_failure: Option<String> = None;
    let isolated = {
        let gb = branch.trim();
        !gb.is_empty() && crate::flow::pscale::is_data_isolated(&cfg, gb)
    };
    let width = procs.iter().map(|p| p.name.len()).max().unwrap_or(3);

    // Ctrl-C, SIGTERM and SIGHUP (a closed terminal) just flip the flag; the main loop owns
    // teardown, so the process groups never outlive `midas dev` (no killing in signal context).
    let shutdown = Arc::new(AtomicBool::new(false));
    {
        let s = shutdown.clone();
        ctrlc::set_handler(move || s.store(true, Ordering::SeqCst)).map_err(CliError::tool)?;
    }

    let mut group = Group::new().map_err(CliError::tool)?;
    let mut children: Vec<(String, Child)> = Vec::new();
    let mut readers: Vec<thread::JoinHandle<()>> = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();

    // File watchers for `watch`ed processes: every relevant event sends the process index down one
    // channel; the supervise loop debounces and restarts. Watchers must outlive the loop.
    let (watch_tx, watch_rx) = mpsc::channel::<usize>();
    let mut watchers: Vec<notify::RecommendedWatcher> = Vec::new();

    for (i, p) in procs.iter().enumerate() {
        let prefix = make_prefix(&p.name, width, COLORS[i % COLORS.len()], color);
        if preview
            .as_mut()
            .and_then(preview::Preview::stop_reason)
            .is_some()
            || shutdown.load(Ordering::SeqCst)
        {
            break;
        }
        let mut child = match spawn(p, &root, &envs[i]) {
            Ok(child) => child,
            Err(e) => {
                group.teardown(&mut children);
                if let Some(r) = &route {
                    let _ = proxy::unregister(&r.host, r.pid);
                }
                return Err(CliError::tool(anyhow::anyhow!("spawn {:?}: {e}", p.name)));
            }
        };
        group.register(&child);

        if let Some(out) = child.stdout.take() {
            readers.push(pipe(out, prefix.clone(), true));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(pipe(err, prefix.clone(), false));
        }
        ctx.out.info(format!("started {}", p.name));
        prefixes.push(prefix);
        children.push((p.name.clone(), child));

        if !p.watch.is_empty() {
            match make_watcher(p, &root, i, watch_tx.clone()) {
                Ok(Some(w)) => {
                    ctx.out.step(format!(
                        "watching {} → restart {}",
                        p.watch.join(", "),
                        p.name
                    ));
                    watchers.push(w);
                }
                Ok(None) => ctx.out.warn(format!(
                    "{}: no watch path exists ({}) — running without restart",
                    p.name,
                    p.watch.join(", ")
                )),
                Err(e) => ctx.out.warn(format!(
                    "{}: watch failed ({e}) — running without restart",
                    p.name
                )),
            }
        }

        // Gate the rest of the processes on the tunnel actually listening, then bring the schema up
        // to date before the app starts — but only when data-isolated (paired pscale branch).
        if i == 0 {
            if let Some(port) = tunnel_port {
                match wait_for_port(port, Duration::from_secs(20), &shutdown, &mut preview) {
                PortWait::Ready => {
                    if manifest.dev.migrate {
                        if isolated {
                            if let Err(e) =
                                crate::cmd::migrate::apply_pending(ctx, &cfg, &root, inst.slot > 0)
                            {
                                ctx.out.warn(format!("migrate failed: {e}"));
                                migrate_failure = Some(e.to_string());
                            }
                        } else {
                            ctx.out.step(format!(
                                "skipping migrate — shared `{}` (not isolated)",
                                cfg.parent
                            ));
                            if crate::flow::git::pathspec_changed_vs(
                                &cfg.trunk,
                                crate::flow::migrate::MIGRATIONS_DIR,
                            ) {
                                ctx.out.warn(format!(
                                    "{} changed vs {} — run `midas flow isolate` then restart \
                                     (or `midas migrate apply` on an isolated branch)",
                                    crate::flow::migrate::MIGRATIONS_DIR,
                                    cfg.trunk
                                ));
                            }
                        }
                    }
                }
                PortWait::Stopping => break,
                PortWait::Timeout => ctx.out.warn(format!(
                        "tunnel port :{port} not ready after 20s — starting anyway (skipped migrations)"
                    )),
                }
            }
        }
    }

    // Supervise: announce each process as it exits (so a crash is visible, not silent); restart
    // watched processes on (debounced) file changes. Stop when Ctrl-C is pressed or — with no
    // watchers armed — every process has exited on its own. With watchers, an all-exited state
    // just waits for the next change (a compile error shouldn't end the session).
    let watching = !watchers.is_empty();
    let mut reported = vec![false; children.len()];
    let mut restart_at: Vec<Option<Instant>> = vec![None; children.len()];
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }

        // Drain change events into per-process debounce deadlines.
        while let Ok(idx) = watch_rx.try_recv() {
            if let Some(p) = &mut preview {
                p.active();
            }
            restart_at[idx] = Some(Instant::now() + DEBOUNCE);
        }

        if let Some(reason) = preview.as_mut().and_then(preview::Preview::stop_reason) {
            ctx.out.step(format!("stopping preview ({reason})"));
            break;
        }
        let mut all_done = true;
        for (idx, (name, child)) in children.iter_mut().enumerate() {
            if reported[idx] {
                continue;
            }
            #[cfg(unix)]
            {
                if !crate::agent::exec::exited(child).unwrap_or(false) {
                    all_done = false;
                    continue;
                }
                // Hold the leader unreaped through the grace period to prevent PID reuse.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
                thread::sleep(Duration::from_millis(150));
            }
            match crate::agent::exec::poll(child) {
                Ok(Some(status)) => {
                    group.unregister(child.id());
                    reported[idx] = true;
                    match status.code() {
                        Some(0) => ctx.out.info(format!("{name} exited (0)")),
                        Some(c) => ctx.out.warn(format!("{name} exited ({c})")),
                        None => ctx.out.warn(format!("{name} terminated by signal")),
                    }
                }
                _ => all_done = false,
            }
        }
        if all_done && !watching {
            break;
        }

        // Fire due restarts.
        for idx in 0..children.len() {
            let due = matches!(restart_at[idx], Some(t) if Instant::now() >= t);
            if !due {
                continue;
            }
            restart_at[idx] = None;
            let (name, child) = &mut children[idx];
            ctx.out.step(format!("{name} changed — restarting"));
            if !reported[idx] {
                crate::agent::exec::kill_tree(child);
                group.unregister(child.id());
                reported[idx] = true;
            }
            match spawn(&procs[idx], &root, &envs[idx]) {
                Ok(mut next) => {
                    group.register(&next);
                    if let Some(out) = next.stdout.take() {
                        readers.push(pipe(out, prefixes[idx].clone(), true));
                    }
                    if let Some(err) = next.stderr.take() {
                        readers.push(pipe(err, prefixes[idx].clone(), false));
                    }
                    *child = next;
                    reported[idx] = false;
                }
                Err(e) => ctx.out.error(format!("respawn {name}: {e}")),
            }
        }

        thread::sleep(Duration::from_millis(150));
    }

    if shutdown.load(Ordering::SeqCst) {
        ctx.out.step("shutting down");
    }
    if let Some(msg) = &migrate_failure {
        ctx.out.warn(format!("migrate failed earlier: {msg}"));
    }
    group.teardown(&mut children);
    if let Some(r) = &route {
        let _ = proxy::unregister(&r.host, r.pid);
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    while readers.iter().any(|r| !r.is_finished()) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// This checkout's instance and the repo's project name. Outside git, the root is slot 0.
fn resolve_instance(ctx: &Ctx, root: &Path, branch: &str) -> Result<(Instance, String), CliError> {
    match instance::Repo::at(root) {
        Ok(repo) => {
            let (inst, added) = repo.current(branch).map_err(CliError::tool)?;
            if added {
                ctx.out.info(format!(
                    "registered this worktree as instance {:?} (slot {})",
                    inst.name, inst.slot
                ));
            }
            Ok((inst, repo.project()))
        }
        Err(_) => {
            let project = root
                .file_name()
                .map(|n| crate::flow::config::slugify(&n.to_string_lossy()).replace('_', "-"))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "project".into());
            let inst = Instance {
                name: project.clone(),
                slot: 0,
                path: root.to_path_buf(),
                branch: branch.to_string(),
            };
            Ok((inst, project))
        }
    }
}

/// Env for each process, in `procs` order: `MIDAS_INSTANCE`/`MIDAS_SLOT`, `PORT` when declared,
/// then `[dev] env`, then the process's own `env` (later wins). The tunnel gets only the first two.
fn process_envs(
    manifest: &Manifest,
    procs: &[DevProcess],
    inst: &Instance,
    ports: &BTreeMap<String, u16>,
    url: &str,
    host: &str,
) -> Result<Vec<Vec<(String, String)>>, CliError> {
    let vars = TemplateVars {
        ports: ports.clone(),
        url: url.to_string(),
        host: host.to_string(),
        name: inst.name.clone(),
        slot: inst.slot,
    };
    procs
        .iter()
        .map(|p| {
            let mut env = vec![
                ("MIDAS_INSTANCE".to_string(), inst.name.clone()),
                ("MIDAS_SLOT".to_string(), inst.slot.to_string()),
            ];
            if p.name == "db" && p.cwd.is_none() && p.cmd.starts_with("pscale connect") {
                return Ok(env);
            }
            if let Some(port) = p.port {
                env.push(("PORT".into(), port.to_string()));
            }
            for (k, v) in manifest.dev.env.iter().chain(p.env.iter()) {
                let value = instance::render(v, &vars)
                    .map_err(|e| CliError::usage(format!("[dev] env {k} ({}): {e}", p.name)))?;
                env.push((k.clone(), value));
            }
            Ok(env)
        })
        .collect()
}

/// Every other checkout of this repo. Their processes are not this instance's leftovers, even
/// when a worktree sits inside this one (`.claude/worktrees/…`).
fn other_worktrees(root: &Path) -> Vec<PathBuf> {
    let Ok(out) = crate::proc::capture(
        "git",
        &[
            "-C",
            &root.to_string_lossy(),
            "worktree",
            "list",
            "--porcelain",
        ],
    ) else {
        return Vec::new();
    };
    let me = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    out.lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .map(|p| {
            let p = PathBuf::from(p);
            p.canonicalize().unwrap_or(p)
        })
        .filter(|p| *p != me)
        .collect()
}

/// Resolve the tunnel branch: explicit override, else the paired branch for the current git branch
/// (when one actually exists on pscale), else the `[flow]` parent. Missing paired branches fall
/// back silently — isolation is opt-in (`flow start` schema prompt / `--with-data` / `flow isolate`).
fn tunnel_branch(ctx: &Ctx, m: &Manifest, cfg: &FlowConfig) -> String {
    if let Some(b) = &m.dev.branch {
        return b.clone();
    }
    if let Ok(gb) = crate::proc::capture("git", &["branch", "--show-current"]) {
        let gb = gb.trim();
        if !gb.is_empty() && gb != cfg.trunk {
            let paired = pscale_branch_from_git(gb);
            if crate::flow::pscale::branch_exists(cfg, &paired) {
                return paired;
            }
            ctx.out.info(format!(
                "no paired pscale branch {paired:?} — tunnel uses shared `{}`",
                cfg.parent
            ));
        }
    }
    cfg.parent.clone()
}

/// Install JS deps before starting: any process whose cwd has a `package.json` but no `node_modules`
/// gets a `bun install` first (each unique dir once). Runs synchronously with inherited stdio so the
/// user sees install progress, and fails loudly — a missing `bun` or a failed install is a clearer
/// stop than a downstream `command not found`.
fn ensure_js_deps(ctx: &Ctx, procs: &[DevProcess], root: &Path) -> CliResult {
    let mut installed: Vec<PathBuf> = Vec::new();
    for p in procs {
        let dir: PathBuf = match &p.cwd {
            Some(c) => root.join(c),
            None => root.to_path_buf(),
        };
        if !dir.join("package.json").exists() || dir.join("node_modules").exists() {
            continue;
        }
        if installed.contains(&dir) {
            continue;
        }
        installed.push(dir.clone());

        let label = p.cwd.as_deref().unwrap_or(".");
        ctx.out
            .step(format!("installing deps in {label} (bun install)"));
        let status = Command::new("bun")
            .arg("install")
            .current_dir(&dir)
            .status()
            .map_err(|e| {
                CliError::tool(anyhow::anyhow!(
                    "bun install in {label}: {e} — is bun installed? https://bun.sh"
                ))
            })?;
        if !status.success() {
            return Err(CliError::tool(anyhow::anyhow!(
                "bun install failed in {label} ({})",
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".into())
            )));
        }
    }
    Ok(())
}

/// Fail fast when a declared `port` (or the tunnel's) already has a listener — checked before
/// anything spawns, installs, or migrates — and when a leftover from *this* project is still
/// listening, even if the process never declared `port`. The alternative failure modes are
/// strictly worse: the api panics with `AddrInUse` mid-startup, and Vite silently hops to a
/// free port while everything configured against the declared one (ORIGIN, callback URLs)
/// keeps pointing at the stale listener. Leave undeclared or unrelated listeners alone.
fn ensure_ports_free(
    ctx: &Ctx,
    procs: &[DevProcess],
    kill: bool,
    root: &Path,
    others: &[PathBuf],
) -> CliResult {
    /// One busy port's holders as `(pid, command)`; command may be empty when unresolvable.
    type Holders = Vec<(u32, String)>;
    let mut busy: Vec<(String, u16, Holders)> = Vec::new();
    for p in procs {
        let Some(port) = p.port else { continue };
        if ports::listening(port) {
            busy.push((p.name.clone(), port, ports::holders(port)));
        }
    }
    // Orphans from a previous `midas` (PPID 1, cwd/exe still under this repo) are invisible
    // to the declared-port walk when `port` was omitted — which is how midian ships today.
    let explicit_cwds = explicit_process_cwds(procs, root);
    for (port, holders) in ports::project_listeners(root, &explicit_cwds, others) {
        if busy.iter().any(|(_, p, _)| *p == port) {
            continue;
        }
        busy.push((leftover_label(procs, root, &holders), port, holders));
    }
    if busy.is_empty() {
        return Ok(());
    }

    if !kill {
        let mut msg = String::from("dev ports already in use:\n");
        for (name, port, holders) in &busy {
            msg.push_str(&format!("  :{port} ({name}) — {}\n", describe(holders)));
        }
        msg.push_str(
            "use --kill-ports for declared project listeners. Other listeners must be freed manually",
        );
        return Err(CliError::expected(msg));
    }

    for (name, port, holders) in &busy {
        if !ports::listening(*port) {
            continue;
        }
        if !preview::reclaim(root, *port)?
            && (!procs.iter().any(|p| p.port == Some(*port))
                || !ports::release_leftovers(ports::holders(*port), holders, root, others)?)
        {
            return Err(CliError::expected(format!(
                ":{port} ({name}) has no verified project owner, refusing to signal its holder"
            )));
        }
        ctx.out
            .step(format!("requested release of :{port} ({name})"));
        if !ports::wait_free(*port, Duration::from_secs(5)) {
            return Err(CliError::expected(format!(
                ":{port} ({name}) is still in use, free it by hand"
            )));
        }
    }
    Ok(())
}

/// Resolve each process's declared `cwd` against `root`. The tunnel (cwd omitted) is
/// excluded — matching against the project root would attribute every editor helper
/// (`prettierd`, …) to `db`.
fn explicit_process_cwds(procs: &[DevProcess], root: &Path) -> Vec<PathBuf> {
    procs
        .iter()
        .filter_map(|p| {
            p.cwd.as_ref().map(|c| {
                let dir = root.join(c);
                dir.canonicalize().unwrap_or(dir)
            })
        })
        .collect()
}

/// Attribute a leftover listener to the most specific `[dev]` process whose `cwd` contains
/// the holder's, so the message says `api` rather than a bare command name. Falls back to
/// the command (`server`) or `leftover`.
fn leftover_label(procs: &[DevProcess], root: &Path, holders: &[(u32, String)]) -> String {
    for (pid, cmd) in holders {
        if let Some(cwd) = ports::cwd_of(*pid) {
            if let Some(name) = most_specific_process(procs, root, &cwd) {
                return name;
            }
        }
        if !cmd.is_empty() {
            return cmd.clone();
        }
    }
    "leftover".into()
}

/// Longest process `cwd` (resolved against `root`) that contains `cwd` — so `app/api`
/// wins over the tunnel's implicit project root.
fn most_specific_process(procs: &[DevProcess], root: &Path, cwd: &Path) -> Option<String> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let mut best: Option<(String, usize)> = None;
    for p in procs {
        let dir = match &p.cwd {
            Some(c) => root.join(c),
            None => root.to_path_buf(),
        };
        let dir = dir.canonicalize().unwrap_or(dir);
        if cwd.starts_with(&dir) {
            let score = dir.as_os_str().len();
            if best.as_ref().is_none_or(|(_, s)| score > *s) {
                best = Some((p.name.clone(), score));
            }
        }
    }
    best.map(|(name, _)| name)
}

/// Render a port's holders for humans: `vite (pid 3941), node (pid 3999)` — or `holder unknown`
/// when the platform lookup came back empty (no lsof, or a process owned by another user).
fn describe(holders: &[(u32, String)]) -> String {
    if holders.is_empty() {
        return "holder unknown".into();
    }
    holders
        .iter()
        .map(|(pid, cmd)| {
            if cmd.is_empty() {
                format!("pid {pid}")
            } else {
                format!("{cmd} (pid {pid})")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Build a recursive watcher over the process's `watch` paths (resolved against its cwd), sending
/// the process index down `tx` on any mutating event. `Ok(None)` when no configured path exists.
fn make_watcher(
    p: &DevProcess,
    root: &Path,
    idx: usize,
    tx: mpsc::Sender<usize>,
) -> notify::Result<Option<notify::RecommendedWatcher>> {
    let base: PathBuf = match &p.cwd {
        Some(c) => root.join(c),
        None => root.to_path_buf(),
    };
    let paths: Vec<PathBuf> = p
        .watch
        .iter()
        .map(|w| base.join(w))
        .filter(|w| w.exists())
        .collect();
    if paths.is_empty() {
        return Ok(None);
    }
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            // Only content-affecting events; Access events would restart on every read.
            if matches!(
                event.kind,
                notify::EventKind::Create(_)
                    | notify::EventKind::Modify(_)
                    | notify::EventKind::Remove(_)
            ) {
                let _ = tx.send(idx);
            }
        }
    })?;
    for path in &paths {
        watcher.watch(path, notify::RecursiveMode::Recursive)?;
    }
    Ok(Some(watcher))
}

fn spawn(p: &DevProcess, root: &Path, env: &[(String, String)]) -> std::io::Result<Child> {
    let dir: PathBuf = match &p.cwd {
        Some(c) => root.join(c),
        None => root.to_path_buf(),
    };
    let mut cmd = shell(&p.cmd);
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    cmd.current_dir(&dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Put each child in its own teardown group, so teardown kills its whole tree (e.g. `cargo run`'s
    // child server), not just the shell.
    Group::prepare(&mut cmd);
    cmd.spawn()
}

#[cfg(unix)]
fn shell(line: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(line);
    c
}

#[cfg(not(unix))]
fn shell(line: &str) -> Command {
    let mut c = Command::new("cmd");
    c.arg("/C").arg(line);
    c
}

/// Stream a child pipe to our stdout/stderr, one prefixed line at a time.
fn pipe<R: std::io::Read + Send + 'static>(
    stream: R,
    prefix: String,
    to_stdout: bool,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        use std::io::Write;
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            // Raw child-output passthrough — not a print macro (CLI-0009): a closed pipe must not
            // panic the streamer, and the write is explicit about which channel it mirrors.
            if to_stdout {
                let _ = writeln!(std::io::stdout().lock(), "{prefix} {line}");
            } else {
                let _ = writeln!(std::io::stderr().lock(), "{prefix} {line}");
            }
        }
    })
}

fn make_prefix(name: &str, width: usize, color: &str, enabled: bool) -> String {
    let label = format!("{name:>width$}");
    if enabled {
        format!("\x1b[1;{color}m{label}\x1b[0m \x1b[2m│\x1b[0m")
    } else {
        format!("{label} │")
    }
}

enum PortWait {
    Ready,
    Timeout,
    Stopping,
}

/// Poll until the tunnel port accepts a TCP connection (or timeout / shutdown).
fn wait_for_port(
    port: u16,
    timeout: Duration,
    shutdown: &AtomicBool,
    preview: &mut Option<preview::Preview>,
) -> PortWait {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if shutdown.load(Ordering::SeqCst)
            || preview
                .as_mut()
                .and_then(preview::Preview::stop_reason)
                .is_some()
        {
            return PortWait::Stopping;
        }
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return PortWait::Ready;
        }
        thread::sleep(Duration::from_millis(200));
    }
    PortWait::Timeout
}

/// Per-platform "who is on this TCP port". `listening` is the cheap universal probe (a loopback
/// TCP connect, like `wait_for_port`); `holders` resolves the pids so the failure can name the
/// culprit. Lookup: macOS/BSD ship `lsof`; Linux reads `/proc` directly (lsof isn't always
/// installed) with `lsof` as fallback; Windows parses `netstat -ano` (always present).
mod ports {
    use std::collections::BTreeMap;
    use std::net::TcpStream;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// True when something accepts on the port — probed on both loopback families, since a
    /// listener bound only to `::1`/dual-stack still collides with a server binding v4.
    pub fn listening(port: u16) -> bool {
        TcpStream::connect(("127.0.0.1", port)).is_ok() || TcpStream::connect(("::1", port)).is_ok()
    }

    /// Poll until nothing accepts on the port anymore (or timeout).
    pub fn wait_free(port: u16, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !listening(port) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    /// Leftover listeners from a previous `midas dev` in this project: a rust binary under
    /// `target/debug` or `target/release` (the usual orphaned `cargo run` child), or a
    /// vite/bun/pscale/node whose cwd matches a `[dev]` process that declared `cwd`.
    /// Grouped by port. A `node` at the repo root (`prettierd`, editor helpers) is ignored.
    pub fn project_listeners(
        root: &Path,
        explicit_cwds: &[PathBuf],
        others: &[PathBuf],
    ) -> Vec<(u16, Vec<(u32, String)>)> {
        let mut by_port: BTreeMap<u16, Vec<(u32, String)>> = BTreeMap::new();
        for (port, pid, cmd) in all_listeners() {
            if !is_project_leftover(pid, &cmd, root, explicit_cwds, others) {
                continue;
            }
            let entry = by_port.entry(port).or_default();
            if !entry.iter().any(|(p, _)| *p == pid) {
                entry.push((pid, cmd));
            }
        }
        by_port.into_iter().collect()
    }

    /// Current working directory of `pid`, when the platform lets us read it.
    pub fn cwd_of(pid: u32) -> Option<PathBuf> {
        cwd_of_impl(pid)
    }

    /// A declared port is explicit evidence of intent. Recheck ownership
    /// immediately before signalling, and never kill a whole process group.
    pub fn release_leftovers(
        current: Vec<(u32, String)>,
        original: &[(u32, String)],
        root: &Path,
        others: &[PathBuf],
    ) -> std::io::Result<bool> {
        let owned = |pid: u32| {
            let paths = [cwd_of(pid), exe_of(pid)];
            let mut paths = paths.iter().flatten();
            !paths
                .clone()
                .any(|p| others.iter().any(|o| under_root(p, o)))
                && paths.any(|p| under_root(p, root))
        };
        if current.is_empty()
            || current.iter().any(|(pid, _)| {
                *pid <= 1
                    || *pid == std::process::id()
                    || !original.iter().any(|(p, _)| p == pid)
                    || !owned(*pid)
            })
        {
            return Ok(false);
        }
        for (pid, _) in current {
            #[cfg(unix)]
            {
                let pid = i32::try_from(pid).map_err(std::io::Error::other)?;
                if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(libc::ESRCH) {
                        return Err(err);
                    }
                }
            }
            #[cfg(windows)]
            if !Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .output()?
                .status
                .success()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[cfg(all(test, target_os = "linux"))]
    #[test]
    fn release_requires_unchanged_holders_in_this_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let mut child = Command::new("sleep")
            .arg("5")
            .current_dir(&nested)
            .spawn()
            .unwrap();
        let holders = vec![(child.id(), "sleep".to_owned())];
        let release = |original: &[(u32, String)], root: &Path, others: &[PathBuf]| {
            release_leftovers(holders.clone(), original, root, others).unwrap()
        };
        assert!(!release(&[], dir.path(), &[]));
        assert!(!release(
            &holders,
            dir.path(),
            std::slice::from_ref(&nested)
        ));
        assert!(!release(&holders, &dir.path().join("other"), &[]));
        assert!(child.try_wait().unwrap().is_none());
        assert!(release(&holders, dir.path(), &[]));
        assert!(!child.wait().unwrap().success());
    }

    fn is_project_leftover(
        pid: u32,
        cmd: &str,
        root: &Path,
        explicit_cwds: &[PathBuf],
        others: &[PathBuf],
    ) -> bool {
        // Under this checkout, and not under another worktree nested inside it.
        let mine = |p: &Path| under_root(p, root) && !others.iter().any(|o| under_root(p, o));
        if exe_of(pid).is_some_and(|e| is_rust_target(&e) && mine(&e)) {
            return true;
        }
        let Some(cwd) = cwd_of_impl(pid) else {
            return false;
        };
        match cmd {
            // Vite is `node` in lsof; require an explicit process cwd (`app/web`) so a
            // repo-root `prettierd` is not treated as a leftover.
            "node" => matches_explicit_cwd(&cwd, explicit_cwds) && mine(&cwd),
            "vite" | "bun" | "pscale" | "server" => mine(&cwd),
            _ => false,
        }
    }

    fn is_rust_target(path: &Path) -> bool {
        let s = path.to_string_lossy();
        s.contains("/target/debug/")
            || s.contains("/target/release/")
            || s.contains("\\target\\debug\\")
            || s.contains("\\target\\release\\")
    }

    fn matches_explicit_cwd(cwd: &Path, dirs: &[PathBuf]) -> bool {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        dirs.iter().any(|d| cwd.starts_with(d))
    }

    fn under_root(path: &Path, root: &Path) -> bool {
        match (path.canonicalize(), root.canonicalize()) {
            (Ok(p), Ok(r)) => p.starts_with(r),
            _ => path.starts_with(root),
        }
    }

    /// `(pid, command)` pairs listening on the port; `command` may be empty when unresolvable,
    /// and the whole list empty when the platform lookup fails (holder owned by another user, no
    /// tool available) — callers must treat empty as "busy, holder unknown", not "free".
    #[cfg(all(unix, not(target_os = "linux")))]
    pub fn holders(port: u16) -> Vec<(u32, String)> {
        lsof_holders(port)
    }

    #[cfg(target_os = "linux")]
    pub fn holders(port: u16) -> Vec<(u32, String)> {
        let res = proc_holders(port);
        if !res.is_empty() {
            return res;
        }
        lsof_holders(port)
    }

    /// `lsof -Fpc` → machine-readable output: a `p<pid>` line then a `c<command>` line per process.
    #[cfg(unix)]
    fn lsof_holders(port: u16) -> Vec<(u32, String)> {
        let Ok(out) = Command::new("lsof")
            .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpc"])
            .output()
        else {
            return Vec::new();
        };
        let mut res: Vec<(u32, String)> = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(pid) = line.strip_prefix('p') {
                if let Ok(pid) = pid.parse::<u32>() {
                    if !res.iter().any(|(p, _)| *p == pid) {
                        res.push((pid, String::new()));
                    }
                }
            } else if let Some(cmd) = line.strip_prefix('c') {
                if let Some(last) = res.last_mut() {
                    if last.1.is_empty() {
                        last.1 = cmd.to_string();
                    }
                }
            }
        }
        res
    }

    /// No external tool on Linux: `/proc/net/tcp{,6}` maps the listening port to socket inodes,
    /// then each same-user `/proc/<pid>/fd` is scanned for those `socket:[inode]` links.
    #[cfg(target_os = "linux")]
    fn proc_holders(port: u16) -> Vec<(u32, String)> {
        let mut inodes: Vec<String> = Vec::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(table) else {
                continue;
            };
            for line in text.lines().skip(1) {
                // `sl local_address rem_address st … inode …`; st 0A = LISTEN, port is hex.
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 10 || cols[3] != "0A" {
                    continue;
                }
                let Some((_, hex_port)) = cols[1].rsplit_once(':') else {
                    continue;
                };
                if u16::from_str_radix(hex_port, 16) == Ok(port) {
                    inodes.push(cols[9].to_string());
                }
            }
        }
        if inodes.is_empty() {
            return Vec::new();
        }

        let mut res: Vec<(u32, String)> = Vec::new();
        let Ok(proc_dir) = std::fs::read_dir("/proc") else {
            return res;
        };
        for entry in proc_dir.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
                continue; // not ours to inspect
            };
            let holds = fds.flatten().any(|fd| {
                std::fs::read_link(fd.path()).is_ok_and(|t| {
                    let t = t.to_string_lossy();
                    inodes.iter().any(|i| t == format!("socket:[{i}]"))
                })
            });
            if holds {
                let cmd = std::fs::read_to_string(entry.path().join("comm"))
                    .map(|c| c.trim().to_string())
                    .unwrap_or_default();
                res.push((pid, cmd));
            }
        }
        res
    }

    #[cfg(windows)]
    pub fn holders(port: u16) -> Vec<(u32, String)> {
        // `netstat -ano -p TCP` lines: `TCP 0.0.0.0:8080 0.0.0.0:0 LISTENING 1234` (the local
        // address may also be `[::]:8080`). No command name without another lookup; pid suffices.
        let Ok(out) = Command::new("netstat").args(["-ano", "-p", "TCP"]).output() else {
            return Vec::new();
        };
        let suffix = format!(":{port}");
        let mut res: Vec<(u32, String)> = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 5
                && cols[0] == "TCP"
                && cols[1].ends_with(&suffix)
                && cols[3] == "LISTENING"
            {
                if let Ok(pid) = cols[4].parse::<u32>() {
                    if !res.iter().any(|(p, _)| *p == pid) {
                        res.push((pid, String::new()));
                    }
                }
            }
        }
        res
    }

    /// Every TCP LISTEN socket as `(port, pid, command)`. Empty when the platform lookup fails.
    #[cfg(all(unix, not(target_os = "linux")))]
    fn all_listeners() -> Vec<(u16, u32, String)> {
        lsof_all_listeners()
    }

    #[cfg(target_os = "linux")]
    fn all_listeners() -> Vec<(u16, u32, String)> {
        let res = proc_all_listeners();
        if !res.is_empty() {
            return res;
        }
        lsof_all_listeners()
    }

    #[cfg(windows)]
    fn all_listeners() -> Vec<(u16, u32, String)> {
        netstat_all_listeners()
    }

    /// `lsof -Fpcn` over every listening TCP socket (no port filter).
    #[cfg(unix)]
    fn lsof_all_listeners() -> Vec<(u16, u32, String)> {
        let Ok(out) = Command::new("lsof")
            .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"])
            .output()
        else {
            return Vec::new();
        };
        parse_lsof_pcn(&String::from_utf8_lossy(&out.stdout))
    }

    /// Parse `lsof -Fpcn`: `p<pid>`, `c<command>`, `n<addr:port>` (possibly several `n` per pid).
    #[cfg(unix)]
    fn parse_lsof_pcn(text: &str) -> Vec<(u16, u32, String)> {
        let mut res = Vec::new();
        let mut pid: Option<u32> = None;
        let mut cmd = String::new();
        for line in text.lines() {
            if let Some(p) = line.strip_prefix('p') {
                pid = p.parse().ok();
                cmd.clear();
            } else if let Some(c) = line.strip_prefix('c') {
                cmd = c.to_string();
            } else if let Some(name) = line.strip_prefix('n') {
                if let (Some(pid), Some(port)) = (pid, lsof_name_port(name)) {
                    if !res.iter().any(|(po, pi, _)| *po == port && *pi == pid) {
                        res.push((port, pid, cmd.clone()));
                    }
                }
            }
        }
        res
    }

    #[cfg(unix)]
    fn lsof_name_port(name: &str) -> Option<u16> {
        name.rsplit_once(':')?.1.parse().ok()
    }

    /// Invert `proc_holders`: inode → port, then every same-user pid holding those sockets.
    #[cfg(target_os = "linux")]
    fn proc_all_listeners() -> Vec<(u16, u32, String)> {
        let mut inode_port: Vec<(String, u16)> = Vec::new();
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(table) else {
                continue;
            };
            for line in text.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 10 || cols[3] != "0A" {
                    continue;
                }
                let Some((_, hex_port)) = cols[1].rsplit_once(':') else {
                    continue;
                };
                if let Ok(port) = u16::from_str_radix(hex_port, 16) {
                    inode_port.push((cols[9].to_string(), port));
                }
            }
        }
        if inode_port.is_empty() {
            return Vec::new();
        }

        let mut res: Vec<(u16, u32, String)> = Vec::new();
        let Ok(proc_dir) = std::fs::read_dir("/proc") else {
            return res;
        };
        for entry in proc_dir.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
                continue;
            };
            let held: Vec<u16> = fds
                .flatten()
                .filter_map(|fd| {
                    let t = std::fs::read_link(fd.path()).ok()?;
                    let t = t.to_string_lossy();
                    inode_port
                        .iter()
                        .find_map(|(i, port)| (t == format!("socket:[{i}]")).then_some(*port))
                })
                .collect();
            if held.is_empty() {
                continue;
            }
            let cmd = std::fs::read_to_string(entry.path().join("comm"))
                .map(|c| c.trim().to_string())
                .unwrap_or_default();
            for port in held {
                if !res.iter().any(|(po, pi, _)| *po == port && *pi == pid) {
                    res.push((port, pid, cmd.clone()));
                }
            }
        }
        res
    }

    #[cfg(windows)]
    fn netstat_all_listeners() -> Vec<(u16, u32, String)> {
        let Ok(out) = Command::new("netstat").args(["-ano", "-p", "TCP"]).output() else {
            return Vec::new();
        };
        let mut res = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 5 || cols[0] != "TCP" || cols[3] != "LISTENING" {
                continue;
            }
            let Some(port) = cols[1].rsplit_once(':').and_then(|(_, p)| p.parse().ok()) else {
                continue;
            };
            if let Ok(pid) = cols[4].parse::<u32>() {
                if !res.iter().any(|(po, pi, _)| *po == port && *pi == pid) {
                    res.push((port, pid, String::new()));
                }
            }
        }
        res
    }

    #[cfg(target_os = "linux")]
    fn cwd_of_impl(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn cwd_of_impl(pid: u32) -> Option<PathBuf> {
        let out = Command::new("lsof")
            .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
            .output()
            .ok()?;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some(path) = line.strip_prefix('n') {
                return Some(PathBuf::from(path));
            }
        }
        None
    }

    #[cfg(windows)]
    fn cwd_of_impl(_pid: u32) -> Option<PathBuf> {
        None
    }

    #[cfg(target_os = "linux")]
    fn exe_of(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }

    #[cfg(target_os = "macos")]
    fn exe_of(pid: u32) -> Option<PathBuf> {
        let mut buf = [0i8; 4096];
        let n = unsafe { proc_pidpath(pid as i32, buf.as_mut_ptr(), buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n as usize) };
        Some(PathBuf::from(std::str::from_utf8(bytes).ok()?))
    }

    #[cfg(all(unix, not(target_os = "linux"), not(target_os = "macos")))]
    fn exe_of(_pid: u32) -> Option<PathBuf> {
        None
    }

    #[cfg(windows)]
    fn exe_of(pid: u32) -> Option<PathBuf> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut size = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut size);
            CloseHandle(h);
            if ok == 0 {
                return None;
            }
            Some(PathBuf::from(String::from_utf16_lossy(
                &buf[..size as usize],
            )))
        }
    }

    #[cfg(target_os = "macos")]
    extern "C" {
        fn proc_pidpath(pid: i32, buffer: *mut libc::c_char, buffersize: u32) -> i32;
    }
}

/// Per-platform teardown of each child and its descendants. On Unix every child leads its own
/// process group and we signal the group — SIGTERM, a grace window, then SIGKILL any survivors. On
/// Windows every child is assigned to one Job Object with kill-on-close, so terminating the job
/// kills the whole tree at once (and an abrupt exit of `midas` does too).
mod procgroup {
    use std::process::{Child, Command};

    #[cfg(unix)]
    pub struct Group {
        pids: Vec<i32>,
    }

    #[cfg(unix)]
    impl Group {
        pub fn new() -> std::io::Result<Self> {
            Ok(Self { pids: Vec::new() })
        }

        /// Make the spawned child lead its own process group.
        pub fn prepare(cmd: &mut Command) {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        /// Record the child's pid (which is also its process-group id).
        pub fn register(&mut self, child: &Child) {
            self.pids.push(child.id() as i32);
        }

        /// Forget a reaped child's pid so teardown never signals a group id the OS may have
        /// recycled (the watch-restart path replaces children mid-run).
        pub fn unregister(&mut self, pid: u32) {
            self.pids.retain(|&p| p != pid as i32);
        }

        /// SIGTERM every group, wait briefly for a clean exit, then SIGKILL any survivors and reap.
        pub fn teardown(&self, children: &mut [(String, Child)]) {
            self.signal(libc::SIGTERM);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                if children
                    .iter_mut()
                    .filter(|(_, c)| self.pids.contains(&(c.id() as i32)))
                    .all(|(_, c)| crate::agent::exec::exited(c).unwrap_or(false))
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            self.signal(libc::SIGKILL);
            for (_, c) in children.iter_mut() {
                let _ = c.wait();
            }
        }

        fn signal(&self, sig: i32) {
            for &pid in &self.pids {
                // Negative pid → signal the whole process group led by `pid`.
                unsafe { libc::kill(-pid, sig) };
            }
        }
    }

    #[cfg(windows)]
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};

    #[cfg(windows)]
    pub struct Group {
        job: HANDLE,
    }

    #[cfg(windows)]
    impl Group {
        pub fn new() -> std::io::Result<Self> {
            use windows_sys::Win32::System::JobObjects::{
                CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            };
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(std::io::Error::last_os_error());
                }
                // Kill every process in the job when its last handle closes, so even an abrupt exit
                // of `midas` (panic, force-kill) tears the tree down instead of orphaning it.
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    let err = std::io::Error::last_os_error();
                    CloseHandle(job);
                    return Err(err);
                }
                Ok(Self { job })
            }
        }

        /// No pre-spawn setup needed on Windows.
        pub fn prepare(_cmd: &mut Command) {}

        /// No-op on Windows: job membership isn't revocable, and terminating a job that contains
        /// an already-dead process is harmless.
        pub fn unregister(&mut self, _pid: u32) {}

        /// Assign the child to the job; descendants it spawns inherit the job, so tearing the job
        /// down kills the whole tree. Done right after spawn — before the shell has launched its
        /// command — so the race against early grandchildren is negligible, and kill-on-close
        /// covers any that slip through.
        pub fn register(&mut self, child: &Child) {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
            unsafe { AssignProcessToJobObject(self.job, child.as_raw_handle() as HANDLE) };
        }

        /// Terminate every process in the job (the whole tree) at once, then reap.
        pub fn teardown(&self, children: &mut [(String, Child)]) {
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            unsafe { TerminateJobObject(self.job, 1) };
            for (_, c) in children.iter_mut() {
                let _ = c.wait();
            }
        }
    }

    #[cfg(windows)]
    impl Drop for Group {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.job) };
        }
    }
}

#[cfg(test)]
#[test]
fn interrupted_tunnel_wait_is_not_a_timeout() {
    assert!(matches!(
        wait_for_port(
            0,
            Duration::from_secs(20),
            &AtomicBool::new(true),
            &mut None
        ),
        PortWait::Stopping
    ));
    assert!(matches!(
        wait_for_port(0, Duration::ZERO, &AtomicBool::new(false), &mut None),
        PortWait::Timeout
    ));
}
