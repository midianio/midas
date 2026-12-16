use super::*;
use serde_json::json;

fn command(s: &Sandbox) -> Command {
    let mut c = s.midas();
    c.env("XDG_STATE_HOME", s.home.join("state"))
        .env("XDG_CONFIG_HOME", s.home.join("config"))
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args(["task", "--json"]);
    c
}

fn task(s: &Sandbox, args: &[&str]) -> Value {
    let out = command(s).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    super::json(&out)
}

fn ready(s: &Sandbox) -> Vec<i64> {
    task(s, &["ready"])
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_i64().unwrap())
        .collect()
}

#[test]
fn task_graph_is_atomic_and_only_closed_blockers_unlock_dependents() {
    let s = fixture("");
    assert!(ready(&s).is_empty());
    let first = task(
        &s,
        &[
            "add",
            "parser",
            "--swa",
            "SWA-123",
            "--allow",
            "src/",
            "--branch",
            "feat/parser",
        ],
    );
    assert_eq!(first["brief"]["swa"], "SWA-123");
    assert_eq!(first["brief"]["allowed_paths"], json!(["src/"]));
    assert_eq!(first, task(&s, &["show", "1"]));
    task(&s, &["add", "tests", "--blocked-by", "1"]);
    task(
        &s,
        &["add", "docs", "--blocked-by", "2", "--blocked-by", "1"],
    );
    assert_eq!(
        task(&s, &["block-on", "3", "1"])["blocked_by"],
        json!([1, 2])
    );
    for args in [["block-on", "1", "3"], ["block-on", "2", "2"]] {
        command(&s)
            .args(args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains("cycle"));
    }
    command(&s)
        .args(["add", "broken", "--blocked-by", "1", "--blocked-by", "99"])
        .assert()
        .code(2);
    command(&s).args(["show", "4"]).assert().code(2);
    assert_eq!(ready(&s), [1]);
    command(&s)
        .args(["claim", "2", "--owner", "a"])
        .assert()
        .code(2);
    let claim = task(&s, &["claim", "1", "--owner", "a"]);
    assert_eq!(claim["generation"], 1);
    assert_eq!(claim["lease_seconds"], 300);
    assert!(ready(&s).is_empty());
    command(&s).args(["block-on", "1", "2"]).assert().code(2);
    command(&s)
        .args(["close", "1", "--owner", "b", "--generation", "1"])
        .assert()
        .code(2);
    let closed = task(&s, &["close", "1", "--owner", "a", "--generation", "1"]);
    assert_eq!(closed["status"], "closed");
    assert!(closed["owner"].is_null());
    assert_eq!(ready(&s), [2]);
    assert_eq!(task(&s, &["show", "3"])["unresolved"], json!([2]));
    command(&s)
        .args(["claim", "1", "--owner", "a"])
        .assert()
        .code(2);
    task(&s, &["claim", "2", "--owner", "b"]);
    task(&s, &["close", "2", "--owner", "b", "--generation", "1"]);
    assert_eq!(ready(&s), [3]);
    assert!(s.log().is_empty());
}

#[test]
fn two_processes_racing_for_one_task_have_one_winner() {
    let s = fixture("");
    task(&s, &["add", "shared"]);
    let barrier = std::sync::Barrier::new(2);
    let race = |name: &str| {
        let mut cmd = command(&s);
        cmd.args(["claim", "1", "--owner", name]);
        barrier.wait();
        cmd.output().unwrap()
    };
    std::thread::scope(|scope| {
        let a = scope.spawn(|| race("worker-a"));
        let b = race("worker-b");
        let a = a.join().unwrap();
        let (winner, loser) = if a.status.success() { (a, b) } else { (b, a) };
        assert!(winner.status.success(), "{winner:?}");
        assert_eq!(loser.status.code(), Some(2), "{loser:?}");
        assert_eq!(super::json(&winner), task(&s, &["show", "1"]));
    });
    assert!(ready(&s).is_empty());
}

#[test]
fn expiry_and_release_fence_every_late_update_even_with_the_same_owner() {
    let s = fixture("");
    task(&s, &["add", "short"]);
    let claim = || task(&s, &["claim", "1", "--owner", "a", "--lease-seconds", "90"]);
    assert_eq!(claim()["generation"], 1);
    state_sql(&s, "UPDATE tasks SET expires_at=unixepoch()+30");
    let short = task(&s, &["show", "1"]);
    let update = |action, generation| {
        task(
            &s,
            &[action, "1", "--owner", "a", "--generation", generation],
        )
    };
    let renewed = update("heartbeat", "1");
    assert!(renewed["expires_at"].as_i64().unwrap() >= short["expires_at"].as_i64().unwrap() + 60);
    state_sql(&s, "UPDATE tasks SET expires_at=unixepoch()");
    assert_eq!(ready(&s), [1]);
    assert!(task(&s, &["show", "1"])["owner"].is_null());
    let stale = || {
        for verb in ["heartbeat", "release", "close"] {
            command(&s)
                .args([verb, "1", "--owner", "a", "--generation", "1"])
                .assert()
                .code(2);
        }
    };
    stale();
    let replacement = claim();
    assert_eq!(replacement["generation"], 2);
    stale();
    assert_eq!(replacement, task(&s, &["show", "1"]));
    update("release", "2");
    assert_eq!(ready(&s), [1]);
    assert_eq!(claim()["generation"], 3);
    update("close", "3");
    assert!(ready(&s).is_empty());
}

#[test]
fn task_project_and_brief_validation_prevent_cross_project_edits() {
    let mut s = fixture("");
    for args in [
        vec!["add", "  "],
        vec!["add", "bad", "--swa", "MID-22"],
        vec!["add", "bad", "--allow", "../"],
        vec!["claim", "1", "--owner", " "],
    ] {
        command(&s).args(args).assert().code(3);
    }
    for seconds in ["0", "86401"] {
        command(&s)
            .args(["claim", "1", "--owner", "a", "--lease-seconds", seconds])
            .assert()
            .failure();
    }
    write(
        &s.home,
        "task.json",
        r#"{"goal":"offline","swa":"SWA-3","acceptance":["passed"]}"#,
    );
    let path = s.home.join("task.json");
    command(&s)
        .args(["add", "--brief", path.to_str().unwrap(), "--swa", "SWA-4"])
        .assert()
        .code(3);
    let saved = task(&s, &["add", "--brief", path.to_str().unwrap()]);
    fs::remove_file(path).unwrap();
    assert_eq!(saved["brief"]["acceptance"], json!(["passed"]));
    command(&s)
        .env("MIDAS_AGENT_DEPTH", "1")
        .args(["claim", "1", "--owner", "child"])
        .assert()
        .code(2);
    let wt = s.home.join("linked");
    git(
        &s.project,
        &[
            "worktree",
            "add",
            "-qb",
            "feat/linked",
            wt.to_str().unwrap(),
        ],
        None,
    );
    s.project = wt;
    assert_eq!(task(&s, &["show", "1"]), saved);
    let sub = s.project.join("sub");
    fs::create_dir(&sub).unwrap();
    fs::create_dir(s._keep.path().join("project/sub")).unwrap();
    s.project = sub;
    assert!(ready(&s).is_empty());
    task(&s, &["add", "other"]);
    for args in [
        vec!["show", "1"],
        vec!["block-on", "2", "1"],
        vec!["claim", "1", "--owner", "a"],
    ] {
        command(&s).args(args).assert().code(2);
    }
    assert_eq!(ready(&s), [2]);
}

#[test]
fn racing_reciprocal_edges_cannot_commit_a_cycle() {
    let s = fixture("");
    task(&s, &["add", "one"]);
    task(&s, &["add", "two"]);
    let barrier = std::sync::Barrier::new(2);
    let race = |from, to| {
        barrier.wait();
        command(&s)
            .args(["block-on", from, to])
            .output()
            .unwrap()
            .status
            .code()
            .unwrap()
    };
    std::thread::scope(|scope| {
        let a = scope.spawn(|| race("1", "2"));
        let mut codes = [race("2", "1"), a.join().unwrap()];
        codes.sort();
        assert_eq!(codes, [0, 2]);
    });
    assert_eq!(ready(&s).len(), 1);
}

#[test]
fn a_worker_that_exits_without_releasing_returns_to_ready_without_cleanup() {
    let s = fixture("");
    task(&s, &["add", "orphan"]);
    task(
        &s,
        &["claim", "1", "--owner", "gone", "--lease-seconds", "1"],
    );
    std::thread::sleep(std::time::Duration::from_millis(1050));
    assert_eq!(ready(&s), [1]);
    assert_eq!(task(&s, &["claim", "1", "--owner", "new"])["generation"], 2);
}
