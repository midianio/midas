//! `midas proxy` — the `.localhost` front door for parallel instances. One proxy per machine
//! listens on port 80 (no sudo on macOS, which allows wildcard binds below 1024 for user processes;
//! Linux does not by default — set `MIDAS_PROXY_PORT`, or `midas dev` serves each host on its own
//! port) and forwards each connection by its `Host` header to the port a running
//! `midas dev` registered for it. Connections are spliced raw after the first request head, so
//! WebSocket upgrades (Vite HMR) pass through untouched. Only loopback peers are served.

use crate::core::exit::{CliError, CliResult};
use crate::core::Ctx;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: u16 = 80;
const HEALTH_PATH: &str = "/__midas/proxy";
const MAX_HEAD: usize = 32 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Route {
    pub host: String,
    pub port: u16,
    /// The `midas dev` that owns the route; a dead owner's routes are ignored and pruned.
    pub pid: u32,
    #[serde(default)]
    pub root: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct RouteFile {
    #[serde(default)]
    routes: Vec<Route>,
}

/// `$MIDAS_HOME`, else `~/.midas` — machine-level state shared by every project.
pub fn midas_home() -> PathBuf {
    if let Some(h) = std::env::var_os("MIDAS_HOME") {
        return PathBuf::from(h);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".midas")
}

/// `$MIDAS_PROXY_PORT`, else 80.
pub fn proxy_port() -> u16 {
    std::env::var("MIDAS_PROXY_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

fn routes_path() -> PathBuf {
    midas_home().join("routes.json")
}

fn read_routes() -> Vec<Route> {
    std::fs::read_to_string(routes_path())
        .ok()
        .and_then(|s| serde_json::from_str::<RouteFile>(&s).ok())
        .map(|f| f.routes)
        .unwrap_or_default()
}

fn write_routes(routes: Vec<Route>) -> anyhow::Result<()> {
    std::fs::create_dir_all(midas_home())?;
    let mut text = serde_json::to_string_pretty(&RouteFile { routes })?;
    text.push('\n');
    // Write-then-rename so the proxy never reads a half-written file.
    let tmp = routes_path().with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(tmp, routes_path())?;
    Ok(())
}

fn live(routes: Vec<Route>) -> Vec<Route> {
    routes.into_iter().filter(|r| pid_alive(r.pid)).collect()
}

/// Point `host` at `port` for as long as `pid` lives (replacing any earlier owner of the host).
pub fn register(route: Route) -> anyhow::Result<()> {
    let mut routes: Vec<Route> = live(read_routes())
        .into_iter()
        .filter(|r| r.host != route.host)
        .collect();
    routes.push(route);
    routes.sort_by(|a, b| a.host.cmp(&b.host));
    write_routes(routes)
}

pub fn unregister(host: &str, pid: u32) -> anyhow::Result<()> {
    let routes = live(read_routes())
        .into_iter()
        .filter(|r| !(r.host == host && r.pid == pid))
        .collect();
    write_routes(routes)
}

/// Live routes, for `midas flow instances` and the proxy's own lookups.
pub fn routes() -> Vec<Route> {
    live(read_routes())
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // Signal 0 probes existence; EPERM still means the pid exists (owned by someone else).
    let alive = unsafe { libc::kill(pid as i32, 0) } == 0;
    alive || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

/// True when a midas proxy answers its health path on `port`.
pub fn is_midas_proxy(port: u16) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    ) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
    let req = format!("GET {HEALTH_PATH} HTTP/1.0\r\nHost: midas\r\n\r\n");
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = s.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).contains("midas-proxy")
}

/// Make sure a proxy is serving `proxy_port()`, starting a detached one if nothing listens there.
/// It outlives this `midas dev` on purpose: other instances share it.
pub fn ensure_running() -> anyhow::Result<u16> {
    let port = proxy_port();
    if is_midas_proxy(port) {
        return Ok(port);
    }
    if TcpStream::connect(("127.0.0.1", port)).is_ok() {
        anyhow::bail!(":{port} is in use by something other than midas proxy");
    }
    std::fs::create_dir_all(midas_home())?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(midas_home().join("proxy.log"))?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["proxy", "--port", &port.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log);
    detach(&mut cmd);
    cmd.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if is_midas_proxy(port) {
            return Ok(port);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    anyhow::bail!(
        "midas proxy did not come up on :{port} — see {}",
        midas_home().join("proxy.log").display()
    )
}

/// Own process group, so the Ctrl-C that stops one `midas dev` doesn't take the shared proxy down.
#[cfg(unix)]
fn detach(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(windows)]
fn detach(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

/// The URL an instance is served at: `http://host` on 80, else with the port.
pub fn url_for(host: &str, port: u16) -> String {
    if port == 80 {
        format!("http://{host}")
    } else {
        format!("http://{host}:{port}")
    }
}

pub fn run(ctx: &Ctx, port: Option<u16>) -> CliResult {
    let port = port.unwrap_or_else(proxy_port);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(CliError::tool)?;
    rt.block_on(async move {
        let listeners = bind(port).await.map_err(|e| {
            CliError::tool(anyhow::anyhow!(
                "bind :{port}: {e} — pass --port (or set MIDAS_PROXY_PORT) to use another"
            ))
        })?;
        ctx.out
            .info(format!("midas proxy on :{port} (loopback clients only)"));
        let loops: Vec<_> = listeners
            .into_iter()
            .map(|l| tokio::spawn(accept(l)))
            .collect();
        for l in loops {
            let _ = l.await;
        }
        Ok(())
    })
}

async fn accept(listener: tokio::net::TcpListener) {
    loop {
        let Ok((sock, peer)) = listener.accept().await else {
            continue;
        };
        if !is_loopback(peer.ip()) {
            drop(sock);
            continue;
        }
        tokio::spawn(serve(sock));
    }
}

/// Both wildcards, kept wherever they bind: `[::]` is dual-stack on macOS and Linux (the IPv4 bind
/// then fails and is dropped) but IPv6-only on Windows. Wildcard because that is what the OS lets a
/// non-root user bind below 1024.
async fn bind(port: u16) -> std::io::Result<Vec<tokio::net::TcpListener>> {
    let mut bound = Vec::new();
    let mut last_err = None;
    for addr in ["::", "0.0.0.0"] {
        match tokio::net::TcpListener::bind((addr, port)).await {
            Ok(l) => bound.push(l),
            Err(e) => last_err = Some(e),
        }
    }
    match (bound.is_empty(), last_err) {
        (true, Some(e)) => Err(e),
        _ => Ok(bound),
    }
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

async fn serve(mut client: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut head = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let read_head = async {
        loop {
            let n = client.read(&mut chunk).await?;
            if n == 0 {
                return Ok::<bool, std::io::Error>(false);
            }
            head.extend_from_slice(&chunk[..n]);
            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(true);
            }
            if head.len() > MAX_HEAD {
                return Ok(false);
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(10), read_head).await {
        Ok(Ok(true)) => {}
        _ => return,
    }
    let (path, host) = parse_head(&head);
    if path.as_deref() == Some(HEALTH_PATH) {
        let _ = client.write_all(&response(200, "midas-proxy\n")).await;
        return;
    }
    let Ok(routes) = tokio::task::spawn_blocking(routes).await else {
        return;
    };
    let Some(route) = host.as_deref().and_then(|h| lookup(&routes, h)) else {
        let _ = client
            .write_all(&response(404, &not_found(host.as_deref(), &routes)))
            .await;
        return;
    };
    let port = route.port;
    if !route.root.as_os_str().is_empty() && record_activity(route, Instant::now()) {
        let route = route.clone();
        tokio::task::spawn_blocking(move || super::dev::preview::request(&route.root, route.pid));
    }
    let Ok(mut upstream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else {
        let body = format!(
            "{} is registered on :{port} but nothing is listening — is its dev server still starting?\n",
            host.unwrap_or_default()
        );
        let _ = client.write_all(&response(502, &body)).await;
        return;
    };
    if upstream.write_all(&head).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

/// The request path and the `Host` header (lowercased, port stripped).
fn parse_head(head: &[u8]) -> (Option<String>, Option<String>) {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let path = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .map(str::to_string);
    let host = lines
        .take_while(|l| !l.is_empty())
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case("host").then(|| v.trim())
        })
        .map(|h| strip_port(h).to_ascii_lowercase());
    (path, host)
}

fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host
            .split(']')
            .next()
            .map(|h| &host[..h.len() + 1])
            .unwrap_or(host);
    }
    host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host)
}

/// Exact host match, else the longest registered host the request host ends with — so
/// `api.maps.midian.localhost` still reaches the `maps` instance.
fn lookup<'a>(routes: &'a [Route], host: &str) -> Option<&'a Route> {
    if let Some(r) = routes.iter().find(|r| r.host == host) {
        return Some(r);
    }
    routes
        .iter()
        .filter(|r| host.ends_with(&format!(".{}", r.host)))
        .max_by_key(|r| r.host.len())
}

fn response(status: u16, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Bad Gateway",
    };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn not_found(host: Option<&str>, routes: &[Route]) -> String {
    let mut body = format!(
        "midas proxy: no running instance for {:?}\n\n",
        host.unwrap_or("")
    );
    if routes.is_empty() {
        body.push_str("Nothing is registered. Start one with `midas dev`.\n");
    } else {
        body.push_str("Running:\n");
        for r in routes {
            body.push_str(&format!(
                "  {}  →  :{}\n",
                url_for(&r.host, proxy_port()),
                r.port
            ));
        }
    }
    body
}

fn record_activity(route: &Route, now: Instant) -> bool {
    use std::{
        collections::HashMap,
        sync::{LazyLock, Mutex},
    };
    static RECENT: LazyLock<Mutex<HashMap<(String, u32), Instant>>> =
        LazyLock::new(Default::default);
    let mut recent = RECENT.lock().unwrap();
    recent.retain(|_, t| now.saturating_duration_since(*t) < Duration::from_millis(500));
    let key = (route.host.clone(), route.pid);
    if recent.contains_key(&key) {
        return false;
    }
    recent.insert(key, now);
    true
}

#[test]
fn proxy_activity_is_throttled_per_route() {
    let mut r = Route {
        host: "test".into(),
        port: 0,
        pid: 1,
        root: PathBuf::new(),
    };
    let now = Instant::now();
    assert!(record_activity(&r, now));
    assert!(!record_activity(&r, now));
    r.pid = 2;
    assert!(record_activity(&r, now));
    assert!(record_activity(&r, now + Duration::from_secs(1)));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(host: &str, port: u16) -> Route {
        Route {
            host: host.into(),
            port,
            pid: 1,
            root: PathBuf::new(),
        }
    }

    #[test]
    fn parses_path_and_host() {
        let head =
            b"GET /app?x=1 HTTP/1.1\r\nUser-Agent: t\r\nHOST: Maps.Midian.localhost:80\r\n\r\n";
        let (path, host) = parse_head(head);
        assert_eq!(path.as_deref(), Some("/app?x=1"));
        assert_eq!(host.as_deref(), Some("maps.midian.localhost"));
    }

    #[test]
    fn strips_ports_including_ipv6() {
        assert_eq!(strip_port("a.localhost:5173"), "a.localhost");
        assert_eq!(strip_port("a.localhost"), "a.localhost");
        assert_eq!(strip_port("[::1]:80"), "[::1]");
    }

    #[test]
    fn lookup_prefers_exact_then_longest_suffix() {
        let routes = vec![
            route("midian.localhost", 5173),
            route("maps.midian.localhost", 5183),
        ];
        assert_eq!(
            lookup(&routes, "midian.localhost").map(|r| r.port),
            Some(5173)
        );
        assert_eq!(
            lookup(&routes, "maps.midian.localhost").map(|r| r.port),
            Some(5183)
        );
        assert_eq!(
            lookup(&routes, "api.maps.midian.localhost").map(|r| r.port),
            Some(5183)
        );
        assert_eq!(lookup(&routes, "other.localhost"), None);
        assert_eq!(lookup(&routes, "xmidian.localhost"), None);
    }

    #[test]
    fn loopback_only() {
        assert!(is_loopback("127.0.0.1".parse().unwrap()));
        assert!(is_loopback("::1".parse().unwrap()));
        assert!(is_loopback("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback("192.168.1.10".parse().unwrap()));
    }

    #[test]
    fn url_omits_port_80() {
        assert_eq!(url_for("a.localhost", 80), "http://a.localhost");
        assert_eq!(url_for("a.localhost", 8000), "http://a.localhost:8000");
    }
}
