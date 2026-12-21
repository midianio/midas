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

pub(super) fn task(s: &Sandbox, args: &[&str]) -> Value {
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
    task(&s, &["add", "--swa", "SWA-1", "tests", "--blocked-by", "1"]);
    task(
        &s,
        &[
            "add",
            "--swa",
            "SWA-1",
            "docs",
            "--blocked-by",
            "2",
            "--blocked-by",
            "1",
        ],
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
        .args([
            "add",
            "--swa",
            "SWA-1",
            "broken",
            "--blocked-by",
            "1",
            "--blocked-by",
            "99",
        ])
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
    task(&s, &["add", "--swa", "SWA-1", "shared"]);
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
    task(&s, &["add", "--swa", "SWA-1", "short"]);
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
    assert_eq!(update("heartbeat", "1")["generation"], 1);
    assert!(ready(&s).is_empty());
    state_sql(&s, "UPDATE tasks SET expires_at=unixepoch()");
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
        vec!["add", "--swa", "SWA-1", "  "],
        vec!["add", "bad", "--swa", "MID-22"],
        vec!["add", "--swa", "SWA-1", "bad", "--allow", "../"],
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
    let saved = task(
        &s,
        &["add", "--swa", "SWA-3", "--brief", path.to_str().unwrap()],
    );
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
    task(&s, &["add", "--swa", "SWA-1", "other"]);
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
    task(&s, &["add", "--swa", "SWA-1", "one"]);
    task(&s, &["add", "--swa", "SWA-1", "two"]);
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
    task(&s, &["add", "--swa", "SWA-1", "orphan"]);
    task(
        &s,
        &["claim", "1", "--owner", "gone", "--lease-seconds", "1"],
    );
    std::thread::sleep(std::time::Duration::from_millis(1050));
    assert_eq!(ready(&s), [1]);
    assert_eq!(task(&s, &["claim", "1", "--owner", "new"])["generation"], 2);
}

#[test]
fn task_job_enters_review_until_acceptance_of_the_verified_commit() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    task(
        &s,
        &[
            "add",
            "deliver parser",
            "--swa",
            "SWA-37",
            "--branch",
            "feat/task",
            "--allow",
            "src/",
        ],
    );
    task(
        &s,
        &["add", "--swa", "SWA-1", "follow-up", "--blocked-by", "1"],
    );
    cmd(&s)
        .args(["start", "--task", "2", "--branch", "feat/blocked"])
        .assert()
        .code(2);
    assert!(!s.project.join(".git/refs/heads/feat/blocked").exists());
    let job = result(&s, &["start", "--task", "1", "-a", "claude"], 0);
    let id = job["id"].as_str().unwrap();
    assert_eq!(job["task"]["id"], 1);
    assert_eq!(job["task"]["generation"], 1);
    assert_eq!(job["brief"]["swa"], "SWA-37");
    assert_eq!(job["brief"]["goal"], "deliver parser");
    assert_eq!(job["branch"], "feat/task");
    assert_eq!(job["checks"][0]["exit_code"], 0);
    assert!(job["review"]
        .as_str()
        .unwrap()
        .contains("MIDAS_REVIEW: PASS"));
    assert!(ready(&s).is_empty());
    let review = task(&s, &["show", "1"]);
    assert_eq!(review["status"], "review");
    task(&s, &["add", "--swa", "SWA-1", "another prerequisite"]);
    command(&s).args(["block-on", "1", "3"]).assert().code(2);
    task(&s, &["claim", "3", "--owner", "worker"]);
    task(
        &s,
        &["close", "3", "--owner", "worker", "--generation", "1"],
    );
    assert_eq!(review["job_id"], id);
    assert!(review["owner"].is_null());
    cmd(&s).args(["accept", id]).assert().code(2);
    command(&s)
        .args(["claim", "1", "--owner", "other"])
        .assert()
        .code(2);
    cmd(&s).args(["start", "--task", "1"]).assert().code(2);
    assert_eq!(task(&s, &["show", "1"]), review);
    let wt = checkout(&job);
    git(&wt, &["add", "src/result"], None);
    git(&wt, &["commit", "-qm", "human"], None);
    // A later failure inside outcome publication must roll back task closure too.
    state_sql(&s,"CREATE TRIGGER fail_outcome BEFORE INSERT ON outcomes BEGIN SELECT RAISE(ABORT, 'rollback'); END;");
    cmd(&s).args(["accept", id]).assert().code(1);
    assert_eq!(task(&s, &["show", "1"]), review);
    assert_eq!(result(&s, &["status", id], 0)["status"], "ready-for-review");
    state_sql(&s, "DROP TRIGGER fail_outcome");
    result(&s, &["accept", id], 0);
    let closed = task(&s, &["show", "1"]);
    assert_eq!(closed["status"], "closed");
    assert_eq!(closed["job_id"], id);
    assert_eq!(ready(&s), [2]);
}

#[test]
fn failed_task_attempt_releases_resume_reclaims_and_human_rejection_reopens() {
    let s = fixture("");
    task(&s, &["add", "--swa", "SWA-1", "inspect"]);
    s.fake("codex", "echo 'please log in' >&2; exit 1");
    let failed = result(&s, &["start", "--task", "1", "-a", "codex"], 2);
    let id = failed["id"].as_str().unwrap();
    assert_eq!(failed["permission"], "read-only");
    assert_eq!(failed["status"], "blocked: auth");
    assert_eq!(ready(&s), [1]);
    task(&s, &["claim", "1", "--owner", "second"]);
    cmd(&s).args(["resume", id]).assert().code(2);
    assert_eq!(s.log().lines().count(), 1);
    task(
        &s,
        &["release", "1", "--owner", "second", "--generation", "2"],
    );
    s.fake("codex", "echo finished");
    let resumed = result(&s, &["resume", id], 0);
    assert_eq!(resumed["attempt"], 2);
    assert_eq!(resumed["task"]["generation"], 3);
    result(
        &s,
        &["accept", id, "--reject", "--reason", "needs changes"],
        0,
    );
    assert_eq!(ready(&s), [1]);
    assert_eq!(
        task(&s, &["claim", "1", "--owner", "next"])["generation"],
        4
    );
}

fn waiting_job() -> Sandbox {
    let s = fixture("");
    task(&s, &["add", "--swa", "SWA-1", "read"]);
    s.fake(
        "codex",
        r#"touch "$HOME/started"
for i in $(seq 1 300); do test -e "$HOME/finish" && { echo inspected; exit 0; }; sleep 0.05; done; exit 1"#,
    );
    s
}

#[test]
fn task_job_heartbeats_and_manual_commands_cannot_bypass_its_supervisor() {
    let s = waiting_job();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| result(&s, &["start", "--task", "1", "-a", "codex"], 2));
        wait_for_file(&s.home.join("started"));
        let initial = task(&s, &["show", "1"]);
        let job = initial["job_id"].as_str().unwrap();
        assert_eq!(initial["owner"], job);
        assert_eq!(initial["lease_seconds"], 60);
        assert!(ready(&s).is_empty());
        for verb in ["heartbeat", "release", "close"] {
            command(&s)
                .args([verb, "1", "--owner", job, "--generation", "1"])
                .assert()
                .code(2);
        }
        let started = std::time::Instant::now();
        while task(&s, &["show", "1"])["expires_at"] == initial["expires_at"] {
            assert!(
                started.elapsed().as_secs() < 10,
                "heartbeat never extended the lease"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let cancelled = result(&s, &["cancel", job], 0);
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(running.join().unwrap(), cancelled);
    });
    assert_eq!(ready(&s), [1]);
}

#[test]
fn expired_live_job_survives_removal_and_dependency_edits() {
    let s = waiting_job();
    task(&s, &["add", "--swa", "SWA-1", "prerequisite"]);
    task(&s, &["claim", "2", "--owner", "worker"]);
    task(
        &s,
        &["close", "2", "--owner", "worker", "--generation", "1"],
    );
    task(&s, &["block-on", "1", "2"]);
    task(&s, &["add", "--swa", "SWA-1", "other"]);
    std::thread::scope(|scope| {
        let running = scope.spawn(|| result(&s, &["start", "--task", "1", "-a", "codex"], 0));
        wait_for_file(&s.home.join("started"));
        for args in [
            vec!["remove", "1"],
            vec!["link", "1", "--swa", "SWA-4", "--force"],
            vec!["unblock", "1", "2"],
            vec!["block-on", "1", "3"],
        ] {
            state_sql(&s, "UPDATE tasks SET expires_at=0 WHERE id=1");
            command(&s)
                .args(args)
                .assert()
                .code(2)
                .stderr(predicate::str::contains("live job"));
        }
        state_sql(
            &s,
            "UPDATE tasks SET expires_at=0,brief=json_remove(brief,'$.swa') WHERE id=1",
        );
        assert_eq!(task(&s, &["unlinked"]), json!([]));
        write(&s.home, "finish", "");
        assert_eq!(running.join().unwrap()["status"], "ready-for-review");
        let task = task(&s, &["show", "1"]);
        assert_eq!(task["blocked_by"], json!([2]));
        assert_eq!(task["status"], "review");
    });
}

#[test]
fn replaced_job_cannot_publish_a_late_success_or_release_the_new_claim() {
    let s = waiting_job();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| result(&s, &["start", "--task", "1", "-a", "codex"], 2));
        wait_for_file(&s.home.join("started"));
        state_sql(&s, "UPDATE tasks SET expires_at=unixepoch()-1");
        let replacement = task(&s, &["claim", "1", "--owner", "new"]);
        assert_eq!(replacement["generation"], 2);
        write(&s.home, "finish", "");
        let ended = running.join().unwrap();
        assert_eq!(ended["status"], "failed");
        assert!(ended["reason"]
            .as_str()
            .unwrap()
            .contains("claim was replaced"));
        assert!(dir(&s, &ended).join("handoff.md").is_file());
        cmd(&s)
            .args(["accept", ended["id"].as_str().unwrap()])
            .assert()
            .code(2);
        assert_eq!(task(&s, &["show", "1"]), replacement);
    });
}

#[test]
fn claim_rolls_back_if_job_publication_fails_and_invalid_sources_never_launch() {
    let s = fixture("");
    task(&s, &["add", "--swa", "SWA-1", "inspect"]);
    for args in [
        vec!["start", "--task", "1", "other"],
        vec!["start", "--task", "1", "--goal", "other"],
        vec!["queue", "add", "--task", "1"],
        vec!["start", "--task", "1", "--permission", "workspace-write"],
    ] {
        cmd(&s).args(args).assert().failure();
    }
    state_sql(&s,"CREATE TRIGGER fail_start BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'rollback'); END;");
    cmd(&s)
        .args(["start", "--task", "1", "-a", "codex"])
        .assert()
        .code(1);
    assert_eq!(result(&s, &["status"], 0), json!([]));
    assert_eq!(ready(&s), [1]);
    assert_eq!(task(&s, &["show", "1"])["generation"], 0);
    assert!(s.log().is_empty());
}

#[test]
fn configured_siblings_share_one_task_generation() {
    let mut s = fixture("");
    let clone = s.home.join("worker");
    git(
        &s.project,
        &["clone", "--local", "-q", ".", clone.to_str().unwrap()],
        None,
    );
    let config = format!(
        "[jobs]\nsibling_clones=['{}','{}']\n",
        clone.display(),
        s.project.display()
    );
    for primary in [&clone, &s.project] {
        write(primary, "midas.local.toml", &config);
    }
    task(&s, &["add", "--swa", "SWA-1", "shared"]);
    let original = std::mem::replace(&mut s.project, clone);
    task(&s, &["claim", "1", "--owner", "worker"]);
    s.project = original;
    assert!(ready(&s).is_empty());
    assert_eq!(task(&s, &["show", "1"])["owner"], "worker");
}

#[test]
fn heartbeat_loss_interrupts_a_still_running_job_and_fences_its_cleanup() {
    let s = waiting_job();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| result(&s, &["start", "--task", "1", "-a", "codex"], 2));
        wait_for_file(&s.home.join("started"));
        state_sql(&s, "UPDATE tasks SET expires_at=unixepoch()-1");
        let replacement = task(&s, &["claim", "1", "--owner", "new"]);
        let ended = running.join().unwrap();
        assert_eq!(ended["status"], "failed");
        assert!(ended["reason"]
            .as_str()
            .unwrap()
            .contains("heartbeat failed"));
        assert_eq!(task(&s, &["show", "1"]), replacement);
    });
}

#[test]
fn manual_claim_during_job_setup_wins_before_publication() {
    let s = fixture(VERIFY);
    task(
        &s,
        &[
            "add",
            "--swa",
            "SWA-1",
            "write",
            "--branch",
            "feat/race",
            "--allow",
            "src/",
        ],
    );
    executable(
        &s,
        "git",
        r#"case "$*" in
    *check-ref-format*)
        touch "$HOME/checked"
        for i in $(seq 1 160); do test -e "$HOME/go" && break; sleep 0.05; done ;;
esac
PATH="${PATH#*:}" exec git "$@""#,
    );
    std::thread::scope(|scope| {
        let job = scope.spawn(|| {
            cmd(&s)
                .args(["start", "--task", "1", "-a", "codex"])
                .output()
                .unwrap()
        });
        wait_for_file(&s.home.join("checked"));
        let manual = task(&s, &["claim", "1", "--owner", "winner"]);
        write(&s.home, "go", "");
        let rejection = job.join().unwrap();
        assert_eq!(rejection.status.code(), Some(2), "{rejection:?}");
        assert_eq!(manual, task(&s, &["show", "1"]));
    });
    assert_rolled_back(&s, "race");
    assert!(s.log().is_empty());
    assert_eq!(result(&s, &["status"], 0), json!([]));
}

#[test]
fn task_human_output_includes_the_claim_token_and_full_saved_scope() {
    let s = fixture("");
    task(
        &s,
        &[
            "add", "fix", "--swa", "SWA-34", "--branch", "feat/fix", "--allow", "src/",
        ],
    );
    let human = || {
        let mut command = s.midas();
        command
            .env("XDG_STATE_HOME", s.home.join("state"))
            .arg("task");
        command
    };
    human()
        .args(["claim", "1", "--owner", "worker-a"])
        .assert()
        .success()
        .stdout(predicate::str::contains("worker-a · generation 1"));
    human()
        .args(["show", "1"])
        .assert()
        .success()
        .stdout(predicate::str::contains("SWA-34"))
        .stdout(predicate::str::contains("src/"))
        .stdout(predicate::str::contains("feat/fix"));
}

#[test]
fn discarded_branch_can_be_rejected_but_never_accepted() {
    let s = fixture("");
    task(
        &s,
        &[
            "add",
            "--swa",
            "SWA-1",
            "inspect",
            "--branch",
            "feat/discard",
        ],
    );
    let job = result(&s, &["start", "--task", "1", "-a", "codex"], 0);
    let id = job["id"].as_str().unwrap();
    git(
        &s.project,
        &["worktree", "remove", checkout(&job).to_str().unwrap()],
        None,
    );
    git(&s.project, &["branch", "-D", "feat/discard"], None);
    cmd(&s).args(["accept", id]).assert().code(2);
    cmd(&s)
        .args([
            "accept",
            id,
            "--reject",
            "--reason",
            "discarded",
            "--commit",
            "unknown",
        ])
        .assert()
        .code(2);
    let rejected = result(&s, &["accept", id, "--reject", "--reason", "discarded"], 0);
    assert_eq!(rejected["outcome"]["revision"], "unknown");
    assert_eq!(ready(&s), [1]);
}

#[test]
fn expired_worker_cannot_finish_after_a_dependency_edit_or_resume_after_close() {
    let s = fixture("");
    task(&s, &["add", "--swa", "SWA-1", "inspect"]);
    task(&s, &["add", "--swa", "SWA-1", "prerequisite"]);
    s.fake("codex", "exit 1");
    let failed = result(&s, &["start", "--task", "1", "-a", "codex"], 2);
    let id = failed["id"].as_str().unwrap();
    task(&s, &["claim", "1", "--owner", "a"]);
    state_sql(&s, "UPDATE tasks SET expires_at=0 WHERE id=1");
    task(&s, &["block-on", "1", "2"]);
    command(&s)
        .args(["close", "1", "--owner", "a", "--generation", "2"])
        .assert()
        .code(2);
    cmd(&s).args(["resume", id]).assert().code(2);
    for n in ["2", "1"] {
        let gen = task(&s, &["claim", n, "--owner", "a"])["generation"].to_string();
        task(&s, &["close", n, "--owner", "a", "--generation", &gen]);
    }
    cmd(&s).args(["resume", id]).assert().code(2);
    assert_eq!(s.log().lines().count(), 1);
}

#[test]
fn transient_renewal_error_retries_and_unreplaced_late_handoff_succeeds() {
    let s = waiting_job();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| result(&s, &["start", "--task", "1", "-a", "codex"], 0));
        wait_for_file(&s.home.join("started"));
        state_sql(
            &s,
            "UPDATE tasks SET expires_at=0;
            CREATE TRIGGER busy BEFORE UPDATE OF expires_at ON tasks WHEN NEW.expires_at IS NOT NULL
            BEGIN SELECT RAISE(ABORT,'transient error'); END;",
        );
        std::thread::sleep(std::time::Duration::from_millis(6000));
        assert!(!running.is_finished());
        state_sql(&s, "DROP TRIGGER busy");
        for _ in 0..65 {
            if ready(&s).is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(ready(&s).is_empty());
        state_sql(&s, "UPDATE tasks SET expires_at=0");
        write(&s.home, "finish", "");
        assert_eq!(running.join().unwrap()["status"], "ready-for-review");
        assert_eq!(task(&s, &["show", "1"])["status"], "review");
    });
}

#[test]
fn invalid_briefs_are_visible_removable_and_never_claimed() {
    let s = fixture("");
    task(&s, &["add", "--swa", "SWA-1", "bad"]);
    task(&s, &["add", "--swa", "SWA-1", "good"]);
    task(
        &s,
        &["add", "--swa", "SWA-1", "depends", "--blocked-by", "1"],
    );
    for doc in ["{", r#"{"goal":" "}"#] {
        state_sql(&s, &format!("UPDATE tasks SET brief='{doc}' WHERE id=1"));
        let list = task(&s, &["ready"]);
        assert_eq!(list[0], task(&s, &["show", "1"]));
        assert!(list[0]["reason"]
            .as_str()
            .unwrap()
            .contains("invalid task brief"));
        assert!(list[0]["brief"].is_null());
        assert_eq!(list[1]["brief"]["goal"], "good");
        command(&s)
            .args(["claim", "1", "--owner", "a"])
            .assert()
            .code(2);
        command(&s).args(["remove", "1"]).assert().code(2);
    }
    assert_eq!(task(&s, &["unblock", "3", "1"])["unresolved"], json!([]));
    assert_eq!(task(&s, &["remove", "1"])["removed"], 1);
    assert_eq!(ready(&s), [2, 3]);
    task(&s, &["claim", "3", "--owner", "a"]);
    command(&s).args(["remove", "3"]).assert().code(2);
    command(&s).args(["unblock", "3", "2"]).assert().code(2);
    let job = result(&s, &["start", "--task", "2", "-a", "codex"], 0);
    assert_eq!(job["status"], "ready-for-review");
    command(&s).args(["remove", "2"]).assert().code(2);
    task(
        &s,
        &["add", "--swa", "SWA-1", "abandon", "--blocked-by", "2"],
    );
    assert_eq!(task(&s, &["remove", "4"])["removed"], 4);
}

#[test]
fn grouping_and_reordering_clones_preserves_project_and_names_missing_paths() {
    let mut s = fixture("");
    let saved = task(&s, &["add", "--swa", "SWA-1", "keep"]);
    let clone = s.home.join("worker");
    git(
        &s.project,
        &["clone", "--local", "-q", ".", clone.to_str().unwrap()],
        None,
    );
    for (first, second) in [(&clone, &s.project), (&s.project, &clone)] {
        write(
            &s.project,
            "midas.local.toml",
            &format!(
                "[jobs]\nsibling_clones=['{}','{}']",
                first.display(),
                second.display()
            ),
        );
        assert_eq!(task(&s, &["show", "1"]), saved);
    }
    write(
        &s.project,
        "midas.local.toml",
        &format!(
            "[jobs]\nsibling_clones=['/missing-worker','{}']",
            s.project.display()
        ),
    );
    command(&s)
        .arg("ready")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("/missing-worker"));
    s.project = clone;
    assert_eq!(task(&s, &["show", "1"]), saved);
}

#[cfg(unix)]
#[test]
fn same_filesystem_rename_retains_tasks_with_git_directory_birth_time() {
    let mut s = fixture("");
    if s.project
        .join(".git")
        .metadata()
        .unwrap()
        .created()
        .is_err()
    {
        return;
    }
    task(&s, &["add", "--swa", "SWA-1", "move"]);
    let moved = s._keep.path().join("renamed");
    fs::rename(&s.project, &moved).unwrap();
    s.project = moved;
    assert_eq!(ready(&s), [1]);
}

#[test]
fn a_ticket_is_required_even_for_json_and_legacy_tasks_can_be_repaired() {
    let s = fixture("");
    write(&s.home, "saved.json", r#"{"goal":"old","swa":"SWA-8"}"#);
    let path = s.home.join("saved.json");
    for args in [
        vec!["add", "missing"],
        vec!["add", "--brief", path.to_str().unwrap()],
        vec!["add", "invalid", "--swa", "SWA-0"],
        vec!["add", "invalid", "--swa", "SWA-1x"],
    ] {
        command(&s)
            .args(args)
            .assert()
            .code(3)
            .stderr(predicate::str::contains("--swa"));
    }
    assert!(ready(&s).is_empty());
    task(
        &s,
        &["add", "--brief", path.to_str().unwrap(), "--swa", "SWA-8"],
    );
    task(&s, &["add", "next", "--swa", "SWA-8", "--blocked-by", "1"]);
    state_sql(
        &s,
        "UPDATE tasks SET brief=json_remove(brief,'$.swa') WHERE id=1;
        UPDATE tasks SET brief=json_set(brief,'$.swa','MID-4') WHERE id=2",
    );
    let list = task(&s, &["unlinked"]);
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0], task(&s, &["ready"])[0]);
    assert_eq!(list[0]["brief"]["goal"], "old");
    assert!(list[0]["reason"]
        .as_str()
        .unwrap()
        .contains("needs a SWA link"));
    command(&s)
        .args(["claim", "1", "--owner", "worker"])
        .assert()
        .code(2);
    cmd(&s).args(["start", "--task", "1"]).assert().code(2);
    assert!(s.log().is_empty());
    command(&s)
        .args(["link", "1", "--swa", "bad"])
        .assert()
        .code(3);
    for id in ["1", "2"] {
        let repaired = task(&s, &["link", id, "--swa", "SWA-9"]);
        assert_eq!(repaired["brief"]["swa"], "SWA-9");
        assert_eq!(repaired["generation"], 0);
        command(&s)
            .args(["link", id, "--swa", "SWA-10"])
            .assert()
            .code(2);
    }
    assert_eq!(task(&s, &["unlinked"]), json!([]));
    assert_eq!(ready(&s), [1]);
    assert_eq!(
        task(&s, &["claim", "1", "--owner", "worker"])["generation"],
        1
    );
}

#[test]
fn resume_requires_the_task_link_and_picks_up_legacy_repairs() {
    let s = fixture("[agents.verify.default]\ncommands=['test -f \"$HOME/pass\"']");
    task(&s, &["add", "inspect", "--swa", "SWA-1"]);
    let job = result(&s, &["start", "--task", "1", "-a", "codex"], 2);
    let id = job["id"].as_str().unwrap();
    state_sql(
        &s,
        "UPDATE tasks SET brief=json_remove(brief,'$.swa');
        UPDATE jobs SET document=json_remove(document,'$.brief.swa')",
    );
    cmd(&s)
        .args(["resume", id])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("needs a SWA link"));
    task(&s, &["link", "1", "--swa", "SWA-9"]);
    write(&s.home, "pass", "");
    assert_eq!(result(&s, &["resume", id], 0)["brief"]["swa"], "SWA-9");
}

#[test]
fn unlinked_only_suggests_repairs_that_can_run_now() {
    let s = fixture("");
    for goal in ["closed", "review", "claimed", "expired", "blocked"] {
        task(&s, &["add", goal, "--swa", "SWA-1"]);
    }
    task(&s, &["block-on", "5", "3"]);
    for id in ["3", "4"] {
        task(&s, &["claim", id, "--owner", "worker"]);
    }
    state_sql(
        &s,
        "UPDATE tasks SET brief=json_remove(brief,'$.swa');
        UPDATE tasks SET status='closed' WHERE id=1;
        UPDATE tasks SET status='review' WHERE id=2;
        UPDATE tasks SET expires_at=0 WHERE id=4",
    );
    let list = task(&s, &["unlinked"]);
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["id"], 4);
    assert_eq!(list[1]["id"], 5);
    for id in ["1", "2", "3"] {
        let shown = task(&s, &["show", id]);
        assert!(!shown["reason"]
            .as_str()
            .unwrap()
            .contains("midas task link"));
        command(&s)
            .args(["link", id, "--swa", "SWA-2", "--force"])
            .assert()
            .code(2);
    }
    for id in ["4", "5"] {
        task(&s, &["link", id, "--swa", "SWA-2"]);
    }
    assert_eq!(task(&s, &["unlinked"]), json!([]));
}

#[test]
fn forced_relink_corrects_a_typo_without_changing_the_graph_or_bypassing_claims() {
    let s = fixture("");
    task(&s, &["add", "first", "--swa", "SWA-1"]);
    let mut expected = task(
        &s,
        &["add", "second", "--swa", "SWA-124", "--blocked-by", "1"],
    );
    command(&s)
        .args(["link", "2", "--swa", "SWA-123"])
        .assert()
        .code(2);
    command(&s)
        .args(["link", "2", "--swa", "SWA-0", "--force"])
        .assert()
        .code(3);
    expected["brief"]["swa"] = json!("SWA-123");
    assert_eq!(
        task(&s, &["link", "2", "--swa", "SWA-123", "--force"]),
        expected
    );
    task(&s, &["claim", "1", "--owner", "worker"]);
    command(&s)
        .args(["link", "1", "--swa", "SWA-9", "--force"])
        .assert()
        .code(2);
    assert_eq!(task(&s, &["show", "1"])["brief"]["swa"], "SWA-1");
}

#[test]
fn expired_closed_job_leaves_the_task_summary_and_dependencies_intact() {
    let s = fixture("");
    task(&s, &["add", "inspect", "--swa", "SWA-1"]);
    task(&s, &["add", "next", "--swa", "SWA-2", "--blocked-by", "1"]);
    let job = result(&s, &["start", "--task", "1", "-a", "codex"], 0);
    let id = job["id"].as_str().unwrap();
    result(&s, &["accept", id], 0);
    let closed = task(&s, &["show", "1"]);
    assert_eq!(closed["status"], "closed");
    assert_eq!(closed["job_id"], id);
    state_sql(&s, "UPDATE jobs SET updated=unixepoch('now','-31 days')");
    let owner = fs::File::open(dir(&s, &job).join("owner.lock")).unwrap();
    owner.lock().unwrap();
    let enqueue = || result(&s, &["queue", "add", "SWA-3", "--goal", "later"], 0);
    enqueue();
    assert!(dir(&s, &job).exists());
    drop(owner);
    enqueue();
    assert!(!dir(&s, &job).exists());
    assert_eq!(result(&s, &["status"], 0), json!([]));
    assert_eq!(task(&s, &["show", "1"]), closed);
    assert_eq!(task(&s, &["ready"])[0]["blocked_by"], json!([1]));
}

#[test]
fn failed_job_survives_an_open_task_and_expires_only_after_removal() {
    let s = fixture("[agents.verify.default]\ncommands=['false']");
    task(&s, &["add", "inspect", "--swa", "SWA-1"]);
    let job = result(&s, &["start", "--task", "1", "-a", "codex"], 2);
    assert_eq!(job["status"], "failed");
    let id = job["id"].as_str().unwrap();
    state_sql(&s, "UPDATE jobs SET updated=0");
    let resumed = result(&s, &["resume", id], 2);
    assert_eq!(resumed["attempt"], 2);
    state_sql(&s, "UPDATE jobs SET updated=0");
    task(&s, &["remove", "1"]);
    result(&s, &["queue", "add", "SWA-2", "--goal", "later"], 0);
    assert!(!dir(&s, &job).exists());
    assert_eq!(result(&s, &["status"], 0), json!([]));
}
