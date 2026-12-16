//! Every checkout, provider executable, quota file and state database is disposable.
use super::*;
use serde_json::Value;

const VERIFY: &str = r#"
[agents.verify.default]
commands=["echo verified; test -f src/result"]
[agents.verify.custom]
commands=["echo custom"]
"#;

fn fixture(policy: &str) -> Sandbox {
    let s = Sandbox::new();
    for id in ["codex", "grok", "claude", "agy"] {
        s.fake(id, "exit 88");
    }
    s.fake("claude",r#"cat > "$HOME/brief"; mkdir -p src; echo result >src/result; echo done; echo progress >&2"#);
    s.fake(
        "codex",
        r#"cat > "$HOME/review"; echo 'MIDAS_REVIEW: PASS'"#,
    );
    s.local(&["claude", "codex"], &[]);
    git(&s.project, &["init", "-q", "-b", "main"], None);
    git(&s.project, &["config", "user.name", "test"], None);
    git(
        &s.project,
        &["config", "user.email", "test@example.org"],
        None,
    );
    write(
        &s.project,
        "midas.toml",
        &format!("[flow]\ntrunk='main'\n{policy}"),
    );
    write(
        &s.project,
        ".gitignore",
        "midas.local.toml\n.env\n.env.local\n",
    );
    write(&s.project, "old", "old\n");
    git(
        &s.project,
        &["add", "midas.toml", ".gitignore", "old"],
        None,
    );
    git(&s.project, &["commit", "-qm", "base"], None);
    s
}

fn cmd(s: &Sandbox) -> Command {
    let mut c = s.midas();
    c.env("XDG_STATE_HOME", s.home.join("state"))
        .env("XDG_CONFIG_HOME", s.home.join("config"))
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args(["job", "--json"]);
    c
}

fn result(s: &Sandbox, args: &[&str], code: i32) -> Value {
    let out = cmd(s).args(args).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    json(&out)
}

fn start(s: &Sandbox, code: i32) -> Value {
    result(
        s,
        &[
            "start",
            "SWA-123",
            "--goal",
            "implement the fix",
            "--allow",
            "src/",
            "--branch",
            "feat/work",
            "--agent",
            "claude",
        ],
        code,
    )
}

fn dir(s: &Sandbox, v: &Value) -> PathBuf {
    s.home
        .join("state/midas/jobs")
        .join(v["id"].as_str().unwrap())
}
fn checkout(v: &Value) -> PathBuf {
    PathBuf::from(v["worktree"].as_str().unwrap())
}

#[test]
fn offline_start_registers_checkout_streams_and_reviews_the_uncommitted_patch() {
    let s = fixture(&format!(
        "{VERIFY}\n[agents.review]\nrequired=true\nlenses=['testing']"
    ));
    let v = start(&s, 0);
    assert_eq!(v["status"], "ready-for-review");
    assert_eq!(v["brief"]["swa"], "SWA-123");
    assert_eq!(v["base_sha"], git_sha(&s.project));
    assert_eq!(v["checks"][0]["exit_code"], 0);
    assert_eq!(v["changed_paths"], serde_json::json!(["src/result"]));
    assert_eq!(v["scope_drift"], serde_json::json!([]));
    assert_eq!(git_sha(&checkout(&v)), git_sha(&s.project));
    assert!(!s.project.join("src").exists());
    let reg = fs::read_to_string(s.project.join(".git/midas-instances.json")).unwrap();
    assert!(reg.contains("feat/work"));
    assert!(s.log().contains("--permission-mode auto"));
    assert!(s.log().contains("codex exec -s read-only"));
    assert!(!s.log().contains("implement the fix"));
    let input = fs::read_to_string(s.home.join("review")).unwrap();
    assert!(input.contains("+result") && input.contains("testing") && input.contains("SWA-123"));
    let d = dir(&s, &v);
    assert_eq!(d.metadata().unwrap().permissions().mode() & 0o077, 0);
    for file in [
        "manifest.json",
        "brief.json",
        "checks.json",
        "changes.patch",
        "events.jsonl",
        "output.log",
        "report.md",
        "attempt-1/review/manifest.json",
    ] {
        assert!(d.join(file).is_file(), "{file}");
    }
    assert!(!d.join("outcome.json").exists());
    let id = v["id"].as_str().unwrap();
    let logs = result(&s, &["logs", id], 0);
    for part in ["done", "progress", "verified"] {
        assert!(logs["log"].as_str().unwrap().contains(part));
    }
    assert_eq!(result(&s, &["status", id], 0), v);
    assert_eq!(result(&s, &["status"], 0)[0], v);
    assert_eq!(result(&s, &["report", id], 0), v);
    let index = std::process::Command::new("git")
        .current_dir(checkout(&v))
        .args(["diff", "--cached", "--name-only"])
        .output()
        .unwrap();
    assert!(index.status.success() && index.stdout.is_empty());
}

#[test]
fn existing_checkout_is_reused_and_branch_policy_cannot_replace_base_checks() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    let wt = s.home.join("existing");
    git(
        &s.project,
        &["worktree", "add", "-qb", "feat/work", wt.to_str().unwrap()],
        None,
    );
    write(&wt,"midas.toml","[flow]\ntrunk='feat/work'\n[agents.verify.default]\ncommands=['touch unwanted']\n[agents.review]\nrequired=false");
    git(&wt, &["commit", "-qam", "branch policy"], None);
    let v = start(&s, 0);
    assert_eq!(checkout(&v), wt.canonicalize().unwrap());
    assert_eq!(v["policy_sha"], git_sha(&s.project));
    assert_ne!(v["base_sha"], v["policy_sha"]);
    assert_eq!(
        v["checks"][0]["command"],
        "echo verified; test -f src/result"
    );
    assert!(v["review"].is_string());
    assert!(!wt.join("unwanted").exists());
    assert!(!s.project.join(".git/midas-instances.json").exists());
    cmd(&s)
        .args([
            "start",
            "SWA-1",
            "--goal",
            "again",
            "--allow",
            "**",
            "--branch",
            "feat/work",
        ])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("dirty"));
    assert_eq!(s.log().lines().count(), 2);
}

#[test]
fn private_index_includes_staged_deletions_binary_and_untracked_scope_drift() {
    let s = fixture("[agents.verify.default]\ncommands=['touch ran']");
    s.fake(
        "claude",
        r#"git rm -q old; mkdir src; printf '\0\1' > src/result; echo extra > "stray file""#,
    );
    let v = start(&s, 2);
    assert_eq!(v["scope_drift"], serde_json::json!(["old", "stray file"]));
    let patch = fs::read_to_string(dir(&s, &v).join("changes.patch")).unwrap();
    assert!(patch.contains("GIT binary patch") && patch.contains("deleted file"));
    assert_eq!(v["checks"], serde_json::json!([]));
    assert!(!checkout(&v).join("ran").exists());
    assert_eq!(v["status"], "failed");
}

#[test]
fn permission_primary_nested_state_and_offline_brief_validation_precede_execution() {
    let s = fixture(VERIFY);
    cmd(&s)
        .args(["start", "SWA-8"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("offline"));
    let args = ["start", "SWA-1", "--goal", "write", "--allow", "**"];
    cmd(&s)
        .args(args)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("primary"));
    cmd(&s)
        .args(args)
        .args(["--branch", "feat/write", "--permission", "full", "--yes"])
        .assert()
        .code(3);
    cmd(&s)
        .args(args)
        .env("MIDAS_AGENT_DEPTH", "1")
        .assert()
        .code(2);
    cmd(&s)
        .args(args)
        .args(["--branch", "feat/write", "--verify", "absent"])
        .assert()
        .code(3);
    cmd(&s)
        .args(args)
        .args(["--branch", "feat/write"])
        .env("XDG_STATE_HOME", &s.project)
        .assert()
        .code(3);
    cmd(&s)
        .args(args)
        .args(["--branch", "-wrong"])
        .assert()
        .failure();
    write(&s.home, "bad.json", r#"{"goal":"fix","commands":["bad"]}"#);
    cmd(&s)
        .arg("start")
        .arg(s.home.join("bad.json"))
        .assert()
        .code(3);
    assert!(s.log().is_empty());
    assert!(!s.project.join("midas").exists());
    assert!(!s.home.join("state").exists());
}

#[test]
fn failed_verification_and_missing_review_approval_block_readiness() {
    let s=fixture("[agents.verify.default]\ncommands=['exit 7','touch later']\n[agents.review]\nrequired=true");
    let v = start(&s, 2);
    assert_eq!(v["checks"][0]["exit_code"], 7);
    assert!(!checkout(&v).join("later").exists());
    assert_eq!(s.log().lines().count(), 1);
    for reviewer in [
        "echo findings",
        "echo 'MIDAS_REVIEW: FAIL'",
        "touch violation; echo 'MIDAS_REVIEW: PASS'",
        "exit 9",
    ] {
        let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
        s.fake("codex", reviewer);
        let v = start(&s, 2);
        assert_eq!(v["status"], "failed");
        assert!(v["reason"].as_str().unwrap().contains("review"));
    }
}

#[test]
fn file_brief_and_named_verification_use_read_only_flags_in_primary() {
    let s = fixture(VERIFY);
    write(
        &s.home,
        "job.json",
        r#"{"goal":"inspect","acceptance":["explain it"],"non_goals":["edits"],"verification":"custom"}"#,
    );
    s.fake("claude", "cat");
    let v = result(
        &s,
        &[
            "start",
            s.home.join("job.json").to_str().unwrap(),
            "--permission",
            "read-only",
            "-a",
            "claude",
        ],
        0,
    );
    assert_eq!(checkout(&v), s.project.canonicalize().unwrap());
    assert_eq!(v["checks"][0]["command"], "echo custom");
    assert!(s.log().contains("--permission-mode plan"));
    assert!(v["answer"].as_str().unwrap().contains("explain it"));
}

#[test]
fn auth_and_rate_limits_checkpoint_without_automatic_fallback() {
    for (error, status) in [
        ("please log in", "blocked: auth"),
        ("rate limit exceeded", "limited"),
    ] {
        let s = fixture(VERIFY);
        s.fake(
            "claude",
            &format!("mkdir src; echo partial >src/result; echo '{error}' >&2; exit 1"),
        );
        let v = start(&s, 2);
        assert_eq!(v["status"], status);
        assert!(v["reason"].as_str().unwrap().contains(error));
        assert_eq!(s.log().lines().count(), 1);
        assert!(fs::read_to_string(dir(&s, &v).join("handoff.md"))
            .unwrap()
            .contains(error));
        assert!(fs::read_to_string(dir(&s, &v).join("changes.patch"))
            .unwrap()
            .contains("+partial"));
        assert_eq!(v["checks"], serde_json::json!([]));
    }
}

#[test]
fn collector_auth_and_reserve_are_preflight_blocks_even_when_forced() {
    let s = fixture(VERIFY);
    write(
        &s.usage,
        "claude.json",
        r#"{"ready":false,"usageStatusText":"waiting for auth"}"#,
    );
    let v = start(&s, 2);
    assert_eq!(v["status"], "blocked: auth");
    assert!(v["reason"].as_str().unwrap().contains("waiting for auth"));
    s.usage_file("claude", 0.95);
    assert_eq!(start(&s, 2)["status"], "limited");
    assert!(s.log().is_empty());
}

#[test]
fn explicit_full_requires_confirmation_and_base_permission_on_local_branch() {
    let s = fixture(&format!("{VERIFY}\n[agents.permissions]\nmax='full'"));
    git(&s.project, &["branch", "feat/local"], None);
    let args = [
        "start",
        "SWA-2",
        "--goal",
        "edit",
        "--allow",
        "src/**",
        "--permission",
        "full",
        "--branch",
        "feat/local",
        "-a",
        "claude",
    ];
    cmd(&s)
        .args(args)
        .assert()
        .code(3)
        .stderr(predicate::str::contains("--yes"));
    assert!(s.log().is_empty());
    cmd(&s).args(args).arg("--yes").assert().success();
    assert!(s.log().contains("--dangerously-skip-permissions"));
}

#[test]
fn verification_cannot_change_the_reviewed_tree_or_hide_index_drift() {
    let s = fixture("[agents.verify.default]\ncommands=['test -f $HOME/fixed || echo changed >>src/result', 'touch $HOME/later']");
    let v = start(&s, 2);
    assert!(v["reason"].as_str().unwrap().contains("changed"));
    assert!(!s.home.join("later").exists());
    let id = v["id"].as_str().unwrap();
    cmd(&s).args(["resume", id]).assert().code(2);
    write(&s.home, "fixed", "");
    s.fake("claude", "grep changed src/result");
    let next = result(&s, &["resume", id, "--adopt-changes"], 0);
    assert_eq!(next["attempt"], 2);
    let d = dir(&s, &v);
    assert!(!fs::read_to_string(d.join("attempt-1/changes.patch"))
        .unwrap()
        .contains("+changed"));
    assert!(fs::read_to_string(d.join(format!(
        "attempt-1/adopted-{}.patch",
        next["result_tree"].as_str().unwrap()
    )))
    .unwrap()
    .contains("+changed"));
    assert!(fs::read_to_string(d.join("events.jsonl"))
        .unwrap()
        .contains("adopted"));
    let s = fixture(VERIFY);
    s.fake(
        "claude",
        "mkdir src; touch src/result; echo staged >old; git add old; echo old >old",
    );
    let v = start(&s, 2);
    assert_eq!(v["scope_drift"], serde_json::json!(["old"]));
}

#[test]
fn resume_keeps_previous_evidence_and_hands_off_only_when_requested() {
    let s = fixture(VERIFY);
    s.fake(
        "claude",
        "mkdir src; echo first >src/result; echo 'rate limit reached' >&2; exit 2",
    );
    let v = start(&s, 2);
    let id = v["id"].as_str().unwrap();
    cmd(&s).args(["accept", id]).assert().code(2);
    s.fake("codex",r#"set -e; cat > "$HOME/resume"; grep first src/result; echo second >>src/result; echo completed"#);
    let next = result(&s, &["resume", id, "--agent", "codex"], 0);
    assert_eq!(next["attempt"], 2);
    assert_eq!(next["agent"], "codex");
    assert_eq!(next["worktree"], v["worktree"]);
    assert_eq!(next["brief"], v["brief"]);
    assert_eq!(next["status"], "ready-for-review");
    let d = dir(&s, &v);
    assert!(d.join("attempt-1/handoff.md").is_file() && !d.join("handoff.md").exists());
    let patch = fs::read_to_string(d.join("changes.patch")).unwrap();
    assert!(patch.contains("+first") && patch.contains("+second"));
    assert!(!fs::read_to_string(d.join("attempt-1/changes.patch"))
        .unwrap()
        .contains("+second"));
    assert!(fs::read_to_string(s.home.join("resume"))
        .unwrap()
        .contains("rate limit reached"));
    let lines = fs::read_to_string(d.join("events.jsonl")).unwrap();
    let events = lines
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect::<Vec<_>>();
    assert!(events
        .windows(2)
        .all(|pair| pair[0]["id"].as_u64() < pair[1]["id"].as_u64()));
    assert_eq!(events.iter().filter(|e| e["type"] == "started").count(), 2);
    cmd(&s).args(["resume", id]).assert().code(2);
    assert_eq!(s.log().lines().count(), 2);
}

#[test]
fn resume_refuses_new_edits_and_a_moved_branch() {
    let s = fixture(VERIFY);
    s.fake("claude", "echo 'please sign in' >&2; exit 1");
    let v = start(&s, 2);
    let id = v["id"].as_str().unwrap();
    let wt = checkout(&v);
    write(&wt, "human", "important");
    cmd(&s)
        .args(["resume", id])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("checkpoint"));
    git(&wt, &["add", "human"], None);
    git(&wt, &["commit", "-qm", "human"], None);
    cmd(&s)
        .args(["resume", id])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("HEAD changed"));
    assert_eq!(s.log().lines().count(), 1);
}

#[test]
fn acceptance_is_one_time_and_bound_to_the_exact_human_commit() {
    let s = fixture(VERIFY);
    let v = start(&s, 0);
    let id = v["id"].as_str().unwrap();
    let wt = checkout(&v);
    cmd(&s).args(["accept", id]).assert().code(2);
    assert_eq!(git_sha(&wt), v["base_sha"]);
    git(&wt, &["add", "src/result"], None);
    git(&wt, &["commit", "-qm", "human"], None);
    let sha = git_sha(&wt);
    cmd(&s)
        .args(["accept", id, "--commit", &sha[..7]])
        .assert()
        .code(2);
    git(
        &s.project,
        &["worktree", "remove", wt.to_str().unwrap()],
        None,
    );
    let accepted = result(
        &s,
        &["accept", id, "--commit", &sha, "--reason", "reviewed"],
        0,
    );
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(accepted["outcome"]["revision"], sha);
    assert_eq!(accepted["outcome"]["accepted"], true);
    assert!(dir(&s, &v).join("outcome.json").is_file());
    assert_eq!(result(&s, &["report", id], 0), accepted);
    cmd(&s)
        .args(["accept", id, "--reject", "--reason", "different"])
        .assert()
        .code(2);
    cmd(&s).args(["resume", id]).assert().code(2);
}

#[test]
fn a_different_tree_is_never_accepted_and_rejection_preserves_the_patch() {
    let s = fixture(VERIFY);
    let v = start(&s, 0);
    let wt = checkout(&v);
    write(&wt, "src/result", "different");
    git(&wt, &["add", "src/result"], None);
    git(&wt, &["commit", "-qm", "other"], None);
    cmd(&s)
        .args(["accept", v["id"].as_str().unwrap()])
        .assert()
        .code(2);
    let id = v["id"].as_str().unwrap();
    let rejected = result(&s, &["accept", id, "--reject", "--reason", "incorrect"], 0);
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["outcome"]["accepted"], false);
    assert_eq!(rejected["outcome"]["revision"], git_sha(&wt));
    assert!(checkout(&v).join("src/result").is_file());
}

#[test]
fn cancellation_streams_before_exit_kills_the_owned_group_and_can_resume() {
    let s = fixture(&format!("{VERIFY}\n[agents.routing]\ntimeout_seconds=10"));
    s.fake("claude",r#"mkdir src; echo partial >src/result; echo live-output; (trap '' TERM; sleep 1; touch "$HOME/leak") & wait"#);
    std::thread::scope(|scope| {
        let start = scope.spawn(|| start(&s, 2));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        let live = loop {
            let jobs = result(&s, &["status"], 0);
            if let Some(job) = jobs[0].as_object() {
                let id = job["id"].as_str().unwrap();
                if result(&s, &["logs", id], 0)["log"]
                    .as_str()
                    .unwrap()
                    .contains("live-output")
                {
                    break jobs[0].clone();
                }
            }
            assert!(std::time::Instant::now() < deadline, "job never streamed");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let id = live["id"].as_str().unwrap();
        assert_eq!(live["status"], "running");
        cmd(&s).args(["resume", id]).assert().code(2);
        cmd(&s)
            .args([
                "start",
                "SWA-3",
                "--goal",
                "duplicate",
                "--allow",
                "src/",
                "--branch",
                "feat/work",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("owns this checkout"));
        let cancelled = result(&s, &["cancel", id], 0);
        assert_eq!(cancelled["status"], "cancelled");
        assert_eq!(cancelled, start.join().unwrap());
        cmd(&s).args(["cancel", id]).assert().code(2);
        s.fake("claude", "echo resumed >>src/result; echo done");
        assert_eq!(result(&s, &["resume", id], 0)["attempt"], 2);
        std::thread::sleep(std::time::Duration::from_millis(1050));
        assert!(!s.home.join("leak").exists());
    });
}

#[test]
fn timeout_keeps_partial_changes_and_never_calls_a_second_provider() {
    let s = fixture(&format!("{VERIFY}\n[agents.routing]\ntimeout_seconds=1"));
    s.fake("claude", "mkdir src; echo work >src/result; sleep 15");
    let v = start(&s, 2);
    assert!(v["reason"].as_str().unwrap().contains("timed out"));
    assert_eq!(v["status"], "failed");
    assert_eq!(s.log().lines().count(), 1);
    assert!(dir(&s, &v).join("changes.patch").is_file());
}

#[test]
fn reviewer_and_verification_auth_evidence_blocks_readiness() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    write(
        &s.usage,
        "codex.json",
        r#"{"ready":false,"usageStatusText":"not logged in"}"#,
    );
    let v = start(&s, 2);
    assert_eq!(v["status"], "blocked: auth");
    assert!(v["reason"].as_str().unwrap().contains("reviewer codex"));
    assert_eq!(s.log().lines().count(), 1);
    let s = fixture("[agents.verify.default]\ncommands=['echo login required >&2; exit 1']");
    let v = start(&s, 2);
    assert_eq!(v["status"], "failed");
    assert!(v["reason"]
        .as_str()
        .unwrap()
        .contains("possible auth issue: login required"));
    assert_eq!(v["checks"][0]["exit_code"], 1);
}

#[test]
fn known_local_worker_checkout_wins_without_creating_a_duplicate() {
    let s = fixture(VERIFY);
    fs::create_dir_all(s.home.join("Projects")).unwrap();
    std::os::unix::fs::symlink(&s.project, s.home.join("Projects/midian")).unwrap();
    let worker = s
        .home
        .join(".linear/local-coding-worker/repositories/midianio/midian");
    fs::create_dir_all(worker.parent().unwrap()).unwrap();
    git(
        &s.project,
        &["clone", "-q", "--local", ".", worker.to_str().unwrap()],
        None,
    );
    fs::copy(
        s.project.join("midas.local.toml"),
        worker.join("midas.local.toml"),
    )
    .unwrap();
    let local = s.project.join("midas.local.toml");
    fs::write(
        &local,
        format!(
            "{}\n[jobs]\nsibling_clones = ['{}','{}']",
            fs::read_to_string(&local).unwrap(),
            worker.display(),
            s.project.display()
        ),
    )
    .unwrap();
    let wt = s.home.join("worker-checkout");
    git(
        &worker,
        &["worktree", "add", "-qb", "feat/work", wt.to_str().unwrap()],
        None,
    );
    let v = start(&s, 0);
    assert_eq!(checkout(&v), wt.canonicalize().unwrap());
    assert!(!s.project.join(".git/midas-instances.json").exists());
}

#[test]
fn required_review_excludes_all_contributors_and_stays_inside_job_state() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    s.fake(
        "claude",
        "mkdir src; echo limited >src/result; echo 'quota exceeded' >&2; exit 9",
    );
    let v = start(&s, 2);
    s.fake("codex", "echo finished >>src/result; echo done");
    let v = result(
        &s,
        &["resume", v["id"].as_str().unwrap(), "--agent", "codex"],
        2,
    );
    assert!(v["reason"]
        .as_str()
        .unwrap()
        .contains("no eligible read-only agents"));
    assert_eq!(s.log().lines().count(), 2);
    assert!(!s.home.join("state/midas/councils").exists());
}

#[test]
fn a_staged_edit_with_no_net_working_change_is_not_a_reviewable_patch() {
    let s = fixture(VERIFY);
    s.fake("claude", "echo staging > old; git add old; echo old > old");
    let v = start(&s, 2);
    assert!(v["reason"].as_str().unwrap().contains("no changes"));
}

#[test]
fn ignored_inputs_block_execution_and_resume_until_restored() {
    for name in [".env", ".env.local", "midas.local.toml"] {
        let s = fixture(VERIFY);
        s.fake(
            "claude",
            &format!("mkdir src; touch src/result; echo bad > {name}"),
        );
        let v = start(&s, 2);
        assert!(v["reason"].as_str().unwrap().contains("protected"));
        assert_eq!(v["checks"], serde_json::json!([]));
        let id = v["id"].as_str().unwrap();
        cmd(&s)
            .args(["resume", id])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("protected"));
        fs::remove_file(checkout(&v).join(name)).unwrap();
        s.fake("claude", "echo resumed");
        assert_eq!(result(&s, &["resume", id], 0)["attempt"], 2);
    }
}

#[test]
fn ignored_checkout_config_never_routes_jobs_even_on_resume() {
    let s = fixture(VERIFY);
    let wt = s.home.join("existing");
    git(
        &s.project,
        &["worktree", "add", "-qb", "feat/work", wt.to_str().unwrap()],
        None,
    );
    write(&wt, "midas.local.toml", "[agents.claude]\nenabled=false");
    s.fake("claude", "mkdir src; touch src/result; exit 1");
    let v = start(&s, 2);
    s.fake("claude", "echo resumed");
    assert_eq!(
        result(&s, &["resume", v["id"].as_str().unwrap()], 0)["attempt"],
        2
    );
}

#[test]
fn routing_failure_creates_no_branch_or_slot() {
    let s = fixture(VERIFY);
    s.local(&[], &[]);
    cmd(&s)
        .args([
            "start",
            "SWA-1",
            "--goal",
            "edit",
            "--allow",
            "**",
            "--branch",
            "feat/work",
        ])
        .assert()
        .code(2);
    assert!(!s.project.join(".git/midas-instances.json").exists());
    assert!(!s.project.join(".git/refs/heads/feat/work").exists());
}

#[test]
fn nested_policy_is_pinned_and_reloaded_on_resume() {
    let mut s = fixture(VERIFY);
    fs::create_dir(s.project.join("sub")).unwrap();
    git(&s.project, &["mv", "midas.toml", "sub/midas.toml"], None);
    git(&s.project, &["commit", "-qm", "nested manifest"], None);
    s.project = s.project.join("sub");
    s.fake("claude", "mkdir src; touch src/result; exit 1");
    let v = start(&s, 2);
    s.fake("claude", "echo done");
    let next = result(&s, &["resume", v["id"].as_str().unwrap()], 0);
    assert_eq!(next["project"], "sub");
    assert_eq!(next["checks"][0]["exit_code"], 0);
}

#[test]
fn snapshots_stay_in_attempt_objects_and_missing_exports_do_not_break_listing() {
    let s = fixture(VERIFY);
    let v = start(&s, 0);
    let hash = v["result_tree"].as_str().unwrap();
    let path = format!("objects/{}/{}", &hash[..2], &hash[2..]);
    let d = dir(&s, &v);
    assert!(d.join("attempt-1").join(&path).is_file());
    assert!(!s.project.join(".git").join(path).exists());
    fs::remove_dir_all(d).unwrap();
    let jobs = result(&s, &["status"], 0);
    assert!(jobs[0]["reason"]
        .as_str()
        .unwrap()
        .contains("missing job directory"));
}

#[test]
fn concurrent_starts_share_one_new_checkout_and_slot() {
    let s = fixture(VERIFY);
    let run = || {
        cmd(&s)
            .args([
                "start",
                "SWA-3",
                "--goal",
                "edit",
                "--agent",
                "claude",
                "--allow",
                "src/",
                "--branch",
                "feat/work",
            ])
            .output()
            .unwrap()
            .status
            .success()
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(run);
        let second = run();
        assert_ne!(first.join().unwrap(), second);
    });
    assert_eq!(s.log().lines().count(), 1);
    let reg: Value =
        serde_json::from_slice(&fs::read(s.project.join(".git/midas-instances.json")).unwrap())
            .unwrap();
    assert_eq!(reg["instances"].as_array().unwrap().len(), 1);
}
