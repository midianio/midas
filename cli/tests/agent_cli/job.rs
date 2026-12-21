//! Every checkout, provider executable, quota file and state database is disposable.
mod context;
mod stats;
mod task;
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
    write(
        &s.home,
        "meminfo",
        "MemTotal: 20000000 kB\nMemAvailable: 12000000 kB",
    );
    write(&s.home, "loadavg", "0.01 0.02 0.04");
    for tool in ["systemctl", "systemd-run"] {
        executable(&s, tool, "exit 1");
    }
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

fn human_cmd(s: &Sandbox) -> Command {
    let mut c = s.midas();
    c.env("MIDAS_TEST_PROC_ROOT", &s.home)
        .env("XDG_STATE_HOME", s.home.join("state"))
        .env("XDG_CONFIG_HOME", s.home.join("config"))
        .env("GIT_ALLOW_PROTOCOL", "file")
        .arg("job");
    c
}

fn cmd(s: &Sandbox) -> Command {
    let mut c = human_cmd(s);
    c.arg("--json");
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
fn inline_goal_without_scope_defaults_to_read_only_and_prints_review_commands() {
    let s = fixture("");
    s.fake("claude", "cat");
    let out = human_cmd(&s)
        .args(["start", "--goal", "Explain the parser"])
        .assert()
        .success();
    let job = &result(&s, &["status"], 0)[0];
    let id = job["id"].as_str().unwrap();
    assert_eq!(job["permission"], "read-only");
    assert_eq!(job["brief"]["goal"], "Explain the parser");
    assert_eq!(job["brief"]["allowed_paths"], serde_json::json!([]));
    assert!(job["brief"]["swa"].is_null());
    assert_eq!(checkout(job), s.project.canonicalize().unwrap());
    out.stdout(predicate::str::contains(
        job["worktree"].as_str().unwrap().to_owned(),
    ))
    .stdout(predicate::str::contains(format!("midas job report {id}")))
    .stdout(predicate::str::contains(format!("midas job accept {id}")))
    .stdout(predicate::str::contains("handoff.md").not());
}

#[test]
fn inline_goals_preserve_explicit_permissions_and_writing_safeguards() {
    let s = fixture(VERIFY);
    let args = ["start", "--goal", "fix", "--permission", "workspace-write"];
    cmd(&s)
        .args(args)
        .args(["--allow", "src/"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("primary"));
    cmd(&s)
        .args(args)
        .args(["--branch", "feat/work"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("--allow"));
    for invalid in [
        vec!["start", "--goal", "  "],
        vec!["start", "--goal", "x", "--allow", "../"],
        vec!["start", "brief.json", "--goal", "x"],
    ] {
        cmd(&s).args(invalid).assert().code(3);
    }
    assert!(s.log().is_empty());
    let read = result(
        &s,
        &[
            "start",
            "--goal",
            "inspect",
            "--allow",
            "src/",
            "--permission",
            "read-only",
            "--verify",
            "custom",
            "-a",
            "codex",
        ],
        0,
    );
    assert_eq!(read["permission"], "read-only");
    assert_eq!(checkout(&read), s.project.canonicalize().unwrap());
    let write = cmd(&s)
        .args(args)
        .args(["--allow", "src/", "--allow", "tests/*.rs"])
        .args(["--branch", "feat/work", "-a", "claude"])
        .assert()
        .success();
    let job = json(write.get_output());
    let id = job["id"].as_str().unwrap();
    write.stderr(predicate::str::contains(format!("midas job accept {id}")));
    assert_eq!(job["permission"], "workspace-write");
    assert!(job["brief"]["swa"].is_null());
    assert_eq!(
        job["brief"]["allowed_paths"],
        serde_json::json!(["src/", "tests/*.rs"])
    );
    assert_eq!(job["changed_paths"], serde_json::json!(["src/result"]));
    assert_ne!(checkout(&job), s.project.canonicalize().unwrap());
    assert_eq!(job["checks"][0]["exit_code"], 0);
}

#[test]
fn stopped_job_prints_handoff_and_resume_then_requires_a_human_commit() {
    let s = fixture(VERIFY);
    s.fake("claude", "mkdir src; touch src/result; exit 1");
    let stopped = human_cmd(&s)
        .args([
            "start",
            "--goal",
            "fix",
            "--allow",
            "src/",
            "--branch",
            "feat/work",
            "-a",
            "claude",
        ])
        .assert()
        .code(2);
    let job = &result(&s, &["status"], 0)[0];
    let id = job["id"].as_str().unwrap();
    let path = job["worktree"].as_str().unwrap();
    stopped
        .stdout(predicate::str::contains(path.to_owned()))
        .stdout(predicate::str::contains(
            dir(&s, job).join("handoff.md").display().to_string(),
        ))
        .stdout(predicate::str::contains(format!("midas job resume {id}")));
    cmd(&s)
        .args(["accept", id])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("failed"))
        .stderr(predicate::str::contains(path.to_owned()));
    s.fake("claude", "echo done");
    human_cmd(&s)
        .args(["resume", id])
        .assert()
        .success()
        .stdout(predicate::str::contains(path.to_owned()))
        .stdout(predicate::str::contains("Commit the reviewed changes"))
        .stdout(predicate::str::contains(format!("midas job accept {id}")))
        .stdout(predicate::str::contains("handoff.md").not());
    for action in ["accept", "resume"] {
        cmd(&s)
            .args([action, id])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("ready-for-review"))
            .stderr(predicate::str::contains(path.to_owned()));
    }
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

fn read_only_job(s: &Sandbox, code: i32) -> Value {
    result(
        s,
        &[
            "start",
            "SWA-10",
            "--goal",
            "inspect",
            "--permission",
            "read-only",
            "-a",
            "claude",
        ],
        code,
    )
}

#[test]
fn read_only_violation_is_diagnostic_and_resume_requires_a_clean_index_and_tree() {
    let s = fixture("");
    s.fake(
        "claude",
        "echo staged >old; git add old; echo violation >old; echo done",
    );
    let job = read_only_job(&s, 2);
    assert_eq!(job["status"], "failed");
    assert!(job["reason"].as_str().unwrap().contains("read-only job"));
    assert!(job["result_tree"].is_null() && job["patch_sha256"].is_null());
    let attempt = dir(&s, &job).join("attempt-1");
    assert!(fs::read_to_string(attempt.join("violation.patch"))
        .unwrap()
        .contains("+violation"));
    assert!(fs::read_to_string(attempt.join("violation-index.patch"))
        .unwrap()
        .contains("+staged"));
    let id = job["id"].as_str().unwrap();
    s.fake("claude", "echo inspected");
    cmd(&s).args(["resume", id]).assert().code(2);
    git(
        &s.project,
        &["restore", "--source=HEAD", "--worktree", "old"],
        None,
    );
    cmd(&s).args(["resume", id]).assert().code(2);
    assert_eq!(s.log().lines().count(), 1);
    git(&s.project, &["restore", "--staged", "old"], None);
    let resumed = result(&s, &["resume", id], 0);
    assert_eq!(resumed["answer"].as_str().unwrap().trim(), "inspected");
    assert_eq!(resumed["status"], "ready-for-review");
    assert!(attempt.join("violation.patch").is_file());
}

#[test]
fn empty_or_undecodable_read_only_answers_fail_before_verification() {
    for script in ["exit 0", "echo '{bad json'", r#"echo '{"result":"  "}'"#] {
        let s = fixture("[agents.verify.default]\ncommands=['touch $HOME/verified']");
        s.fake("claude", script);
        let job = read_only_job(&s, 2);
        assert_eq!(job["status"], "failed");
        assert!(job["reason"].as_str().unwrap().contains("empty answer"));
        assert!(!s.home.join("verified").exists());
    }
}

#[test]
fn review_refuses_patch_tampered_with_by_verification() {
    let s = fixture(
        r#"[agents.verify.default]
commands=['echo forged > "$HOME/state/midas/jobs/$MIDAS_JOB_ID/attempt-$MIDAS_JOB_ATTEMPT/changes.patch"']
[agents.review]
required=true"#,
    );
    let job = start(&s, 2);
    assert_eq!(job["status"], "failed");
    assert!(job["reason"].as_str().unwrap().contains("digest mismatch"));
    cmd(&s)
        .args(["resume", job["id"].as_str().unwrap()])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("digest mismatch"));
    assert!(!s.home.join("review").exists());
    assert_eq!(s.log().lines().count(), 1);
}

#[test]
fn review_authenticates_raw_non_utf8_patch_before_lossy_decoding() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    s.fake(
        "claude",
        r"mkdir src; printf 'caf\351\n' >src/result; echo done",
    );
    let job = start(&s, 0);
    assert_eq!(job["status"], "ready-for-review");
    let patch = fs::read(dir(&s, &job).join("attempt-1/changes.patch")).unwrap();
    assert!(patch.contains(&0xe9));
    assert!(fs::read_to_string(s.home.join("review"))
        .unwrap()
        .contains("+caf�"));
}

#[test]
fn limited_reviewer_resumes_without_reinvoking_writer_or_verification() {
    let s = fixture("[agents.verify.default]\ncommands=['echo check >>$HOME/verified']\n[agents.review]\nrequired=true");
    s.usage_file("codex", 0.81);
    let job = start(&s, 2);
    assert_eq!(job["status"], "limited");
    assert!(job["pending_review_index"].is_string());
    assert_eq!(job["checks"][0]["exit_code"], 0);
    let id = job["id"].as_str().unwrap();
    let wt = checkout(&job);
    git(&wt, &["add", "src/result"], None);
    cmd(&s)
        .args(["resume", id])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("index changed"));
    git(&wt, &["restore", "--staged", "src/result"], None);
    let patch = dir(&s, &job).join("attempt-1/changes.patch");
    let bytes = fs::read(&patch).unwrap();
    let mut tampered = bytes.clone();
    tampered[0] ^= 1;
    fs::write(&patch, tampered).unwrap();
    cmd(&s)
        .args(["resume", id])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("digest mismatch"));
    fs::write(&patch, &bytes).unwrap();
    s.usage_file("claude", 1.0);
    s.usage_file("codex", 0.10);
    let next = result(&s, &["resume", id], 0);
    assert_eq!(next["status"], "ready-for-review");
    assert_eq!(next["attempt"], 2);
    assert!(next["pending_review_index"].is_null());
    for field in [
        "answer",
        "agent",
        "contributors",
        "checks",
        "result_tree",
        "patch_sha256",
        "changed_paths",
    ] {
        assert_eq!(next[field], job[field], "{field}");
    }
    assert_eq!(next["usage"].as_array().unwrap().len(), 2);
    assert_eq!(next["usage"][1]["role"], "review");
    assert_eq!(
        fs::read(dir(&s, &job).join("attempt-2/changes.patch")).unwrap(),
        bytes
    );
    assert_eq!(
        fs::read_to_string(s.home.join("verified")).unwrap(),
        "check\n"
    );
    assert_eq!(s.log().matches("claude -p").count(), 1);
    assert_eq!(s.log().matches("codex exec").count(), 1);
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
        .stderr(predicate::str::contains("checkpoint"))
        .stderr(predicate::str::contains("blocked: auth"))
        .stderr(predicate::str::contains(wt.display().to_string()));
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
    s.fake("claude",r#"mkdir src; echo partial >src/result; echo live-output >&2; (trap '' TERM; sleep 1; touch "$HOME/leak") & wait"#);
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
        cmd(&s)
            .args(["resume", id])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(format!(
                "job is running · {id} (PID "
            )));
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
            .stderr(predicate::str::contains(format!(
                "owns this checkout · {id} (PID "
            )));
        let cancel = cmd(&s)
            .args(["cancel", id])
            .assert()
            .success()
            .stderr(predicate::str::contains(format!("midas job resume {id}")));
        let cancelled = json(cancel.get_output());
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

fn executable(s: &Sandbox, tool: &str, script: &str) {
    let path = s.bin.join(tool);
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(target_os = "linux")]
fn fake_systemd(s: &Sandbox) {
    s.no_systemd
        .store(false, std::sync::atomic::Ordering::Relaxed);
    executable(
        s,
        "systemctl",
        r#"
echo "$*" >> "$HOME/ctl"
test "$1" = --user || exit 88
case "$2" in
  set-property) test "$3" = --runtime && case "$4" in midas-p*.slice) exit 0;; *) exit 1;; esac ;;
  show) if test -e "$HOME/foreign"; then echo unrelated; elif test -f "$HOME/$5"; then cat "$HOME/$5"; if test -e "$HOME/oom"; then echo oom-kill; fi; else echo not-found; fi ;;
  stop) test ! -e "$HOME/fail-stop" && test -e "$HOME/$3" && rm "$HOME/$3" ;;
  *) exit 90 ;;
esac"#,
    );
    executable(
        s,
        "systemd-run",
        r#"
echo "$*" >> "$HOME/units"
test "$1" = --user || exit 88
while test "$#" -gt 0; do
  case "$1" in
    --unit=*) unit=${1#--unit=} ;;
    --description=*) label=${1#--description=} ;;
    --) shift; break ;;
  esac
  shift
done
echo "$label" > "$HOME/$unit"
exec "$@"
"#,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn scopes_cover_writer_heavy_checks_and_reviewer_with_effective_memory_limits() {
    let s = fixture(
        r#"
[agents.verify.default]
heavy=true
commands=['test "$MIDAS_JOB_ATTEMPT" = 1 && test -n "$MIDAS_JOB_ID"', 'echo "$HOME"']
[agents.review]
required=true
[agents.resources]
memory_high="2G"
memory_max="5G"
slice_memory_max="10G"
"#,
    );
    fake_systemd(&s);
    let path = s.project.join("midas.local.toml");
    fs::write(
        &path,
        format!(
            "{}\n[resources]\nmemory_high='3G'\nmemory_max='4G'\nslice_memory_max='8G'",
            fs::read_to_string(&path).unwrap()
        ),
    )
    .unwrap();
    let v = start(&s, 0);
    let scopes = fs::read_to_string(s.home.join("units")).unwrap();
    let ctl = fs::read_to_string(s.home.join("ctl")).unwrap();
    assert!(ctl
        .starts_with("--user set-property --runtime midas-p8589934592.slice MemoryMax=8589934592"));
    assert_eq!(scopes.lines().count(), 4);
    assert_eq!(ctl.matches("--user stop ").count(), 4);
    assert_eq!(v["units"].as_array().unwrap().len(), 4);
    for (i, line) in scopes.lines().enumerate() {
        let name = v["units"][i]["name"].as_str().unwrap();
        assert!(name.starts_with(&format!("midas-{}-1-", v["id"].as_str().unwrap())));
        assert!(line.contains("--scope") && line.contains("--slice=midas-p8589934592.slice"));
        assert!(line.contains("--property=TimeoutStopSec=5s"));
        assert!(line.contains("--property=MemoryHigh=2147483648"));
        assert!(line.contains("--property=MemoryMax=4294967296"));
        assert!(line.contains(name) && ctl.contains(&format!("--user stop {name}")));
    }
    assert!(fs::read_to_string(s.home.join("brief"))
        .unwrap()
        .contains("implement the fix"));
    assert!(s.log().contains("codex exec -s read-only"));
    assert!(fs::read_to_string(dir(&s, &v).join("output.log"))
        .unwrap()
        .contains(s.home.to_str().unwrap()));
}

#[cfg(target_os = "linux")]
#[test]
fn scoped_failures_do_not_replay_and_foreign_labels_never_stop() {
    let s = fixture(VERIFY);
    fake_systemd(&s);
    s.fake("claude", "echo partial > old; exit 1");
    let v = start(&s, 2);
    assert_eq!(s.log().lines().count(), 1);
    assert_eq!(v["status"], "failed");
    assert!(fs::read_to_string(s.home.join("ctl"))
        .unwrap()
        .contains("--user stop midas-"));

    let s = fixture(VERIFY);
    fake_systemd(&s);
    write(&s.home, "foreign", "");
    let v = start(&s, 2);
    assert!(v["warnings"][0].as_str().unwrap().contains("unowned"));
    assert!(!fs::read_to_string(s.home.join("ctl"))
        .unwrap()
        .contains(" stop "));
}

#[cfg(target_os = "linux")]
#[test]
fn failed_launcher_falls_back_once_and_light_checks_stay_plain() {
    for setup in [true, false] {
        let s = fixture(VERIFY);
        if setup {
            fake_systemd(&s);
            executable(&s, "systemd-run", "echo failed >> \"$HOME/units\"; exit 1");
        }
        let out = cmd(&s)
            .args([
                "start",
                "SWA-1",
                "--goal",
                "fix",
                "--allow",
                "src/",
                "--branch",
                "feat/work",
                "-a",
                "claude",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("without memory limits"));
        assert_eq!(s.log().lines().count(), 1);
        assert_eq!(json(&out)["checks"][0]["exit_code"], 0);
        if setup {
            assert_eq!(
                fs::read_to_string(s.home.join("units"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
    }
}

fn start_branch(s: &Sandbox, branch: &str) -> Value {
    result(
        s,
        &[
            "start", "SWA-1", "--goal", "fix", "--allow", "src/", "--branch", branch, "-a",
            "claude",
        ],
        0,
    )
}

#[test]
fn heavy_profiles_serialize_without_serializing_agents() {
    let s = fixture(
        r#"
[agents.verify.default]
heavy=true
commands=['mkdir "$HOME/build" && sleep 0.25', 'rmdir "$HOME/build"']
[agents.resources]
max_parallel_jobs=1
"#,
    );
    s.fake(
        "claude",
        r#"
mkdir src; echo work >src/result
touch "$HOME/agent-$MIDAS_JOB_ID"
for i in $(seq 1 120); do
  set -- "$HOME"/agent-J*
  test "$#" = 2 && exit 0
  sleep 0.05
done
exit 1"#,
    );
    std::thread::scope(|scope| {
        let a = scope.spawn(|| start_branch(&s, "feat/one"));
        let b = start_branch(&s, "feat/two");
        for v in [a.join().unwrap(), b] {
            assert_eq!(v["checks"].as_array().unwrap().len(), 2);
            assert!(fs::read_to_string(dir(&s, &v).join("events.jsonl"))
                .unwrap()
                .contains("queued"));
        }
    });
}

#[test]
fn heavy_wait_can_be_cancelled_without_launching_a_build() {
    let s = fixture("[agents.verify.default]\nheavy=true\ncommands=['touch $HOME/unwanted']");
    result(&s, &["status"], 0);
    let file = fs::File::create(s.home.join("state/midas/heavy.lock")).unwrap();
    file.lock().unwrap();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| start(&s, 2));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            let jobs = result(&s, &["status"], 0);
            if jobs[0]["reason"] == "waiting for heavy verification" {
                result(&s, &["cancel", jobs[0]["id"].as_str().unwrap()], 0);
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        assert_eq!(running.join().unwrap()["status"], "cancelled");
    });
    assert!(!s.home.join("unwanted").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_during_verification_or_review_stops_only_owned_scopes() {
    for review in [true, false] {
        let s = fixture(if review {
            "[agents.verify.default]\ncommands=['true']\n[agents.review]\nrequired=true"
        } else {
            "[agents.verify.default]\nheavy=true\ncommands=['touch $HOME/active; sleep 12']"
        });
        fake_systemd(&s);
        if review {
            s.fake("codex", "touch $HOME/active; sleep 12");
        }
        std::thread::scope(|scope| {
            let running = scope.spawn(|| start(&s, 2));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            while !s.home.join("active").exists() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            let jobs = result(&s, &["status"], 0);
            let v = result(&s, &["cancel", jobs[0]["id"].as_str().unwrap()], 0);
            assert_eq!(v["status"], "cancelled");
            assert_eq!(v, running.join().unwrap());
            let ctl = fs::read_to_string(s.home.join("ctl")).unwrap();
            assert_eq!(ctl.matches("--user stop ").count(), 2);
            assert!(!ctl.contains("stop midas.slice"));
            if review {
                s.fake("codex", "cat >/dev/null; echo 'MIDAS_REVIEW: PASS'");
                let next = result(&s, &["resume", v["id"].as_str().unwrap()], 0);
                assert_eq!(next["checks"], v["checks"]);
                assert_eq!(s.log().matches("claude -p").count(), 1);
            }
        });
    }
}

fn dev_command(s: &Sandbox, root: &Path) -> std::process::Command {
    let mut c = midas_process();
    c.env_clear()
        .current_dir(root)
        .env("PATH", s.path())
        .env("HOME", &s.home)
        .env("XDG_STATE_HOME", s.home.join("state"))
        .env("XDG_CONFIG_HOME", s.home.join("config"))
        .env("TMPDIR", &s.home)
        .env("GIT_CEILING_DIRECTORIES", s._keep.path())
        .args(["--no-color", "dev"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    c
}

fn wait_for_file(path: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "missing {}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[test]
fn preview_pin_and_unpin_control_live_sessions_and_logs_do_not_defeat_idle() {
    let s = fixture(
        r#"
[dev]
processes=[{name="fake",cmd="touch $HOME/started; for i in $(seq 1 60); do echo noise; sleep 0.1; done"}]
"#,
    );
    let dev = || dev_command(&s, &s.project);
    assert_eq!(
        dev().arg("--pin-running").output().unwrap().status.code(),
        Some(2)
    );
    let mut child = dev().args(["--idle-seconds", "1"]).spawn().unwrap();
    wait_for_file(&s.home.join("started"));
    let pin = dev().args(["--pin-running", "--json"]).output().unwrap();
    assert!(pin.status.success(), "{pin:?}");
    assert_eq!(json(&pin)["pinned"], true);
    std::thread::sleep(std::time::Duration::from_millis(1350));
    assert!(child.try_wait().unwrap().is_none());
    let unpin = dev().args(["--unpin-running", "--json"]).output().unwrap();
    assert_eq!(json(&unpin)["pinned"], false);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stderr).contains("idle timeout"),
        "{out:?}"
    );
    assert_eq!(
        dev().arg("--unpin-running").output().unwrap().status.code(),
        Some(2)
    );
}

#[test]
fn job_handoff_stops_attached_pinned_previews_only() {
    for status in ["ready-for-review", "failed", "cancelled"] {
        let s = fixture(&format!(
            r#"{VERIFY}
[dev]
processes=[{{name="fake",cmd="touch $HOME/preview; sleep 10"}}]
"#
        ));
        s.fake(
            "claude",
            &format!(
                r#"
mkdir src; touch src/result; touch "$HOME/waiting"
for i in $(seq 1 200); do
  if test -e "$HOME/release"; then exit {}; fi
  sleep 0.05
done
exit 9"#,
                if status == "failed" { 1 } else { 0 }
            ),
        );
        std::thread::scope(|scope| {
            let job = scope.spawn(|| start(&s, if status == "ready-for-review" { 0 } else { 2 }));
            wait_for_file(&s.home.join("waiting"));
            let jobs = result(&s, &["status"], 0);
            let id = jobs[0]["id"].as_str().unwrap();
            let wt = checkout(&jobs[0]);
            assert!(!dev_command(&s, &s.project)
                .args(["--job", id])
                .output()
                .unwrap()
                .status
                .success());
            let attached = dev_command(&s, &wt)
                .args(["--job", id, "--pin"])
                .spawn()
                .unwrap();
            wait_for_file(&s.home.join("preview"));
            let mut separate = if status == "ready-for-review" {
                fs::remove_file(s.home.join("preview")).unwrap();
                let child = dev_command(&s, &wt)
                    .args(["--idle-seconds", "2"])
                    .spawn()
                    .unwrap();
                wait_for_file(&s.home.join("preview"));
                Some(child)
            } else {
                None
            };
            if status == "cancelled" {
                result(&s, &["cancel", id], 0);
            } else {
                write(&s.home, "release", "");
            }
            assert_eq!(job.join().unwrap()["status"], status);
            let out = attached.wait_with_output().unwrap();
            assert!(
                out.status.success()
                    && String::from_utf8_lossy(&out.stderr).contains("job handoff"),
                "{out:?}"
            );
            if let Some(mut child) = separate.take() {
                assert!(child.try_wait().unwrap().is_none());
                assert!(dev_command(&s, &wt)
                    .arg("--unpin-running")
                    .output()
                    .unwrap()
                    .status
                    .success());
                let out = child.wait_with_output().unwrap();
                assert!(String::from_utf8_lossy(&out.stderr).contains("idle timeout"));
            }
            assert!(!dev_command(&s, &wt)
                .args(["--job", id])
                .output()
                .unwrap()
                .status
                .success());
        });
    }
}

#[test]
fn background_dev_inherits_the_attempt_and_survives_agent_group_cleanup_until_handoff() {
    for scoped in [false, cfg!(target_os = "linux")] {
        let s = fixture(
            r#"[agents.verify.default]
commands=['test ! -e "$HOME/units" || ls "$HOME"/*.scope']
[dev]
processes=[{name="fake",cmd="touch $HOME/preview; sleep 8"}]
"#,
        );
        #[cfg(target_os = "linux")]
        if scoped {
            fake_systemd(&s);
        }
        let bin = assert_cmd::cargo::cargo_bin("midas");
        s.fake(
            "claude",
            &format!(
                r#"
mkdir src; touch src/result
'{}' dev --pin >"$HOME/dev.log" 2>&1 &
for i in $(seq 1 120); do
  test -e "$HOME/preview" && exit 0
  sleep 0.05
done
exit 8"#,
                bin.display()
            ),
        );
        let v = start(&s, 0);
        assert_eq!(v["status"], "ready-for-review");
        let log = fs::read_to_string(s.home.join("dev.log")).unwrap();
        assert!(log.contains("job handoff"), "{log}");
        if scoped {
            assert!(v["units"][0]["name"].is_string());
        }
    }
}

#[test]
fn preview_exit_hooks_cannot_change_a_verified_result() {
    let s = fixture(&format!(
        r#"{VERIFY}
[dev]
processes=[{{name="fake",cmd="trap 'echo changed >>src/result; exit 0' TERM; touch $HOME/preview; sleep 7"}}]
"#
    ));
    let bin = assert_cmd::cargo::cargo_bin("midas");
    s.fake(
        "claude",
        &format!(
            r#"
mkdir src; touch src/result
'{}' dev --pin >"$HOME/dev.log" 2>&1 &
for i in $(seq 1 120); do
  test -e "$HOME/preview" && exit 0
  sleep 0.05
done
exit 8"#,
            bin.display()
        ),
    );
    let v = start(&s, 2);
    assert!(v["reason"]
        .as_str()
        .unwrap()
        .contains("changed since the checkpoint"));
}

// The outer midas supervisor starts the disposable job process. The fake checks
// its direct parent against that exact child before sending the test signal.
#[cfg(target_os = "linux")]
#[test]
fn interrupt_and_crash_recovery_keep_the_attempt_and_clean_registered_scopes() {
    for (signal, fail_stop) in [("INT", false), ("KILL", false), ("KILL", true)] {
        let s = fixture(&format!(
            r#"{VERIFY}
[dev]
processes=[{{name="supervisor",cmd="echo $$ >$HOME/supervisor; exec midas-test job start --task 1 -a claude"}}]
"#
        ));
        task::task(
            &s,
            &[
                "add",
                "edit",
                "--swa",
                "SWA-1",
                "--branch",
                "feat/work",
                "--allow",
                "src/",
            ],
        );
        std::os::unix::fs::symlink(
            assert_cmd::cargo::cargo_bin("midas"),
            s.bin.join("midas-test"),
        )
        .unwrap();
        fake_systemd(&s);
        s.fake(
            "claude",
            &format!(
                r#"
mkdir src; echo interrupted >src/result
test "$PPID" = "$(cat "$HOME/supervisor")" || exit 93
kill -{signal} "$PPID"
sleep 2"#
            ),
        );
        if fail_stop {
            write(&s.home, "fail-stop", "");
        }
        let out = dev_command(&s, &s.project).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        if signal == "INT" {
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("supervisor exited (130)"),
                "{out:?}"
            );
        }
        if signal == "KILL" {
            let before = task::task(&s, &["show", "1"]);
            assert!(before["expires_at"].is_number());
            assert!(before["job_id"].is_string());
            if fail_stop {
                result(
                    &s,
                    &["queue", "add", "SWA-2", "--goal", "later", "-a", "codex"],
                    0,
                );
                let deferred = result(&s, &["queue", "run-due"], 0);
                assert!(deferred["reason"].as_str().unwrap().contains("active"));
            } else {
                s.usage_file("claude", 0.80);
                let budget = json(
                    &s.midas()
                        .env("XDG_STATE_HOME", s.home.join("state"))
                        .args(["budget", "--json"])
                        .output()
                        .unwrap(),
                );
                assert_eq!(budget["plans"][0]["windows"][0]["in_flight"], 0.0);
            }
            let jobdir = fs::read_dir(s.home.join("state/midas/jobs"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let manifest: Value =
                serde_json::from_slice(&fs::read(jobdir.join("manifest.json")).unwrap()).unwrap();
            assert_eq!(manifest["status"], "interrupted");
            assert_eq!(
                task::task(&s, &["show", "1"])["job_id"].is_string(),
                fail_stop
            );
        }
        let jobs = result(&s, &["status"], 0);
        let v = &jobs[0];
        assert_eq!(v["status"], "interrupted", "{out:?}");
        assert_eq!(v["task"]["generation"], 1);
        if !fail_stop {
            assert_eq!(task::task(&s, &["ready"])[0]["id"], 1);
        }
        assert_eq!(v["result_tree"].is_null(), signal == "KILL");
        let first_unit = v["units"][0]["name"].as_str().unwrap();
        assert!(fs::read_to_string(s.home.join("ctl"))
            .unwrap()
            .contains(&format!("--user stop {first_unit}")));
        assert_eq!(s.home.join(first_unit).exists(), fail_stop);
        if fail_stop {
            assert!(v["warnings"][0]
                .as_str()
                .unwrap()
                .contains("could not stop"));
            assert_eq!(v["cleanup_pending"][0], first_unit);
            let id = v["id"].as_str().unwrap();
            state_sql(&s, "UPDATE tasks SET expires_at=0");
            assert_eq!(task::task(&s, &["ready"]), serde_json::json!([]));
            assert_eq!(task::task(&s, &["show", "1"])["job_id"], id);
            for args in [
                vec!["resume", id],
                vec!["start", "--task", "1", "-a", "claude"],
            ] {
                cmd(&s)
                    .args(args)
                    .assert()
                    .code(2)
                    .stderr(predicate::str::contains(first_unit));
            }
            for args in [
                vec!["claim", "1", "--owner", "other"],
                vec!["release", "1", "--owner", id, "--generation", "1"],
                vec!["remove", "1"],
            ] {
                s.midas()
                    .env("XDG_STATE_HOME", s.home.join("state"))
                    .arg("task")
                    .args(args)
                    .assert()
                    .code(2)
                    .stderr(predicate::str::contains(first_unit));
            }
            assert_eq!(s.log().lines().count(), 1);
            fs::remove_file(s.home.join("fail-stop")).unwrap();
        }
        s.fake(
            "claude",
            "grep interrupted src/result && echo resumed >>src/result",
        );
        let next = result(&s, &["resume", v["id"].as_str().unwrap()], 0);
        assert_eq!(next["attempt"], 2);
        assert_eq!(next["task"]["generation"], 2);
        let d = dir(&s, v);
        assert!(fs::read_to_string(d.join("attempt-1/changes.patch"))
            .unwrap()
            .contains("+interrupted"));
        assert_eq!(
            fs::read_to_string(d.join("events.jsonl"))
                .unwrap()
                .contains("\"recovered\""),
            signal == "KILL"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn different_policies_use_isolated_slices_and_restore_each_cap() {
    let s = fixture(&format!(
        "{VERIFY}\n[agents.resources]\nslice_memory_max='4G'"
    ));
    fake_systemd(&s);
    s.fake(
        "claude",
        r#"
mkdir src; touch src/result
case "$PWD" in
  *-first)
    touch "$HOME/first"
    for i in $(seq 1 160); do
      test -e "$HOME/release" && exit 0
      sleep 0.05
    done
    exit 9 ;;
esac"#,
    );
    std::thread::scope(|scope| {
        let first = scope.spawn(|| start_branch(&s, "feat/first"));
        wait_for_file(&s.home.join("first"));
        start_branch(&s, "feat/same");
        assert!(!fs::read_to_string(s.home.join("ctl"))
            .unwrap()
            .contains("infinity"));
        write(
            &s.project,
            "midas.toml",
            &format!("[flow]\ntrunk='main'\n{VERIFY}\n[agents.resources]\nslice_memory_max='8G'"),
        );
        git(&s.project, &["commit", "-qam", "raise budget"], None);
        let second = start_branch(&s, "feat/second");
        assert_eq!(second["limits"]["slice_memory_max"], 8u64 << 30);
        write(&s.home, "release", "");
        first.join().unwrap();
    });
    start_branch(&s, "feat/third");
    let ctl = fs::read_to_string(s.home.join("ctl")).unwrap();
    let caps: Vec<_> = ctl
        .lines()
        .filter_map(|line| line.strip_prefix("--user set-property --runtime "))
        .collect();
    assert_eq!(
        caps,
        [
            "midas-p4294967296.slice MemoryMax=4294967296",
            "midas-p4294967296.slice MemoryMax=4294967296",
            "midas-p8589934592.slice MemoryMax=8589934592",
            "midas-p8589934592.slice MemoryMax=infinity",
            "midas-p4294967296.slice MemoryMax=infinity",
            "midas-p8589934592.slice MemoryMax=8589934592",
            "midas-p8589934592.slice MemoryMax=infinity"
        ]
    );
}

#[test]
fn failed_registration_rolls_back_only_a_new_branch() {
    for existing in [false, true] {
        let s = fixture(VERIFY);
        if existing {
            git(&s.project, &["branch", "feat/work"], None);
        }
        // Make the registry unreadable only after checkout, leaving the worktree clean.
        let hook = s.project.join(".git/hooks/post-checkout");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\nmkdir '{}/.git/midas-instances.json'\n",
                s.project.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let out = cmd(&s)
            .args([
                "start",
                "SWA-1",
                "--goal",
                "fix",
                "--allow",
                "src/",
                "--branch",
                "feat/work",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{out:?}");
        assert!(s.project.join(".git/midas-instances.json").is_dir());
        assert!(!s._keep.path().join("project-feat-work").exists());
        assert_eq!(
            s.project.join(".git/refs/heads/feat/work").exists(),
            existing
        );
    }
}

#[test]
fn human_preview_without_ports_honors_explicit_timeout_and_pin_is_a_process_name() {
    let s = fixture(
        r#"[dev]
processes=[{name="pin",cmd="sleep 1.3; echo completed"},{name="unpin",cmd="exit 9"}]"#,
    );
    let out = dev_command(&s, &s.project).arg("pin").output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains("completed"),
        "{out:?}"
    );
    let timed = dev_command(&s, &s.project)
        .args(["pin", "--idle-seconds", "1"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&timed.stderr).contains("idle timeout"));
    assert!(!err.contains("started unpin"));
    for key in ["MIDAS_JOB_ID", "XDG_STATE_HOME"] {
        let out = dev_command(&s, &s.project)
            .env(key, &s.project)
            .arg("unpin")
            .output()
            .unwrap();
        assert!(
            out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("tracking disabled"),
            "{out:?}"
        );
    }
    assert!(!dev_command(&s, &s.project)
        .args(["--job", "Jdead"])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn exited_launcher_gives_its_helper_a_term_grace_and_dead_sessions_are_pruned() {
    let s = fixture(
        r#"[dev]
processes=[{name="fake",cmd="(trap 'touch $HOME/terminated; exit 0' TERM; touch $HOME/ready; sleep 5) & while ! test -e $HOME/ready; do sleep 0.01; done; exit 0"}]"#,
    );
    let out = dev_command(&s, &s.project).output().unwrap();
    assert!(
        out.status.success() && s.home.join("terminated").exists(),
        "{out:?}"
    );
    let base = fs::read_dir(s.home.join("state/midas/previews"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let dead = base.join("midas-dev-dead");
    write(&dead, "owner.lock", "");
    write(&dead, "ready", "");
    dev_command(&s, &s.project)
        .arg("--pin-running")
        .output()
        .unwrap();
    assert!(!dead.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn established_declared_port_keeps_preview_alive_until_disconnect() {
    use std::net::{TcpListener, TcpStream};
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let s = fixture(&format!(
        r#"[dev]
processes=[{{name="fake",port={},cmd="touch $HOME/ready; sleep 6"}}]"#,
        addr.port()
    ));
    let mut child = dev_command(&s, &s.project)
        .args(["--idle-seconds", "1"])
        .spawn()
        .unwrap();
    wait_for_file(&s.home.join("ready"));
    let socket = TcpListener::bind(addr).unwrap();
    let client = TcpStream::connect(addr).unwrap();
    let pair = socket.accept().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none());
    drop((pair, client, socket));
    let out = child.wait_with_output().unwrap();
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("idle timeout"),
        "{out:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn scope_stop_errors_are_events_and_oom_is_diagnosed() {
    for oom in [false, true] {
        let s = fixture("[agents.verify.default]\nheavy=true\ncommands=['true']");
        fake_systemd(&s);
        write(&s.home, "fail-stop", "");
        if oom {
            write(&s.home, "oom", "");
            s.fake("claude", "exit 137");
        }
        let v = start(&s, 2);
        assert_eq!(v["status"], "failed");
        let scope = v["units"][0]["name"].as_str().unwrap();
        assert_eq!(v["cleanup_pending"][0], scope);
        assert!(v["reason"].as_str().unwrap().contains(scope));
        cmd(&s)
            .args(["resume", v["id"].as_str().unwrap()])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(scope));
        cmd(&s)
            .args([
                "start",
                "SWA-9",
                "--goal",
                "another",
                "--branch",
                "feat/work",
                "--allow",
                "src/",
                "-a",
                "claude",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(scope));
        assert_eq!(s.log().lines().count(), 1);
        assert_eq!(v["reason"].as_str().unwrap().contains("oom_kill"), oom);
        assert!(v["warnings"][0]
            .as_str()
            .unwrap()
            .contains("could not stop"));
        assert!(fs::read_to_string(dir(&s, &v).join("events.jsonl"))
            .unwrap()
            .contains("cleanup-warning"));
        let id = v["id"].as_str().unwrap();
        assert_eq!(result(&s, &["status", id], 0), v);
        if !oom {
            // The first scope was collected. The second must retain its original step number.
            let second = v["units"][1]["name"].as_str().unwrap();
            fs::remove_file(s.home.join(scope)).unwrap();
            let partial = result(&s, &["status", id], 0);
            assert_eq!(partial["cleanup_pending"], serde_json::json!([second]));
        }
        fs::remove_file(s.home.join("fail-stop")).unwrap();
        if oom {
            fs::remove_file(s.home.join("oom")).unwrap();
        }
        s.fake("claude", "mkdir -p src; echo fixed >src/result");
        let next = result(&s, &["resume", id], 0);
        assert_eq!(next["attempt"], 2);
        assert!(next["cleanup_pending"].is_null());
        assert!(!s.home.join(scope).exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn no_systemd_switch_prevents_even_the_fake_manager_from_running() {
    let s = fixture(VERIFY);
    fake_systemd(&s);
    s.no_systemd
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(start(&s, 0)["units"], serde_json::json!([]));
    assert!(!s.home.join("ctl").exists());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "opt in on a disposable systemd user manager with memory delegation"]
fn real_user_manager_applies_scope_limits_and_stops_residuals() {
    let s=fixture(&format!("{VERIFY}\n[agents.resources]\nmemory_high='128M'\nmemory_max='256M'\nslice_memory_max='512M'"));
    for name in ["systemctl", "systemd-run"] {
        std::os::unix::fs::symlink(
            format!("/usr/bin/{name}"),
            s.bin.join(format!("{name}-real")),
        )
        .unwrap();
        fs::rename(s.bin.join(format!("{name}-real")), s.bin.join(name)).unwrap();
    }
    s.fake(
        "claude",
        r#"
set -e
cg=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)
test "$(cat "$cg/memory.max")" = 268435456
test "$(cat "$cg/memory.high")" = 134217728
test "$(cat "$cg/../memory.max")" = 536870912
setsid sh -c 'trap "" TERM; sleep 30' </dev/null >/dev/null 2>&1 &
mkdir src; touch src/result"#,
    );
    let mut c = cmd(&s);
    c.env_remove("MIDAS_NO_SYSTEMD");
    for key in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
        if let Some(v) = std::env::var_os(key) {
            c.env(key, v);
        }
    }
    let out = c
        .args([
            "start",
            "SWA-1",
            "--goal",
            "scope",
            "--branch",
            "feat/scope",
            "--allow",
            "src/",
            "-a",
            "claude",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let job = json(&out);
    assert_eq!(job["warnings"], serde_json::json!([]));
    let status = std::process::Command::new("/usr/bin/systemctl")
        .args([
            "--user",
            "is-active",
            job["units"][0]["name"].as_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!status.status.success());
}

#[test]
fn structured_writer_and_review_usage_preserve_only_final_messages() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    s.fake("claude",r#"cat >/dev/null
mkdir src; touch src/result
echo '{"type":"result","result":"writer summary","usage":{"input_tokens":23,"output_tokens":11,"cache_read_input_tokens":7,"cache_creation_input_tokens":4}}'"#);
    s.fake("codex",r#"cat >/dev/null
while [ "$#" -gt 0 ]; do
  if [ "$1" = -o ]; then echo 'MIDAS_REVIEW: PASS' > "$2"; fi
  shift
done
echo '{"type":"item.completed","item":{"type":"agent_message","text":"not the final file"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":56,"cached_input_tokens":10,"output_tokens":8}}'"#);
    let v = start(&s, 0);
    assert!(s.log().contains("--output-format json"));
    assert!(s.log().contains("--json -"));
    assert_eq!(v["answer"], "writer summary");
    assert!(v["review"]
        .as_str()
        .unwrap()
        .ends_with("MIDAS_REVIEW: PASS\n"));
    assert_eq!(v["usage"][0]["tokens"]["cache_creation_input_tokens"], 4);
    assert_eq!(v["usage"][0]["tokens"]["cached_input_tokens"], 7);
    assert_eq!(v["usage"][1]["tokens"]["input_tokens"], 56);
    assert_eq!(v["usage"][1]["tokens"]["output_tokens"], 8);
    assert_eq!(v["usage"][1]["role"], "review");
    assert_eq!(v, result(&s, &["report", v["id"].as_str().unwrap()], 0));
}

#[test]
fn usage_survives_resume_and_unreported_tokens_are_unknown() {
    let s = fixture(VERIFY);
    s.fake(
        "claude",
        r#"echo '{"result":"stopped","usage":{"input_tokens":9,"output_tokens":2}}'; exit 1"#,
    );
    let v = start(&s, 2);
    s.fake("claude", "mkdir src; touch src/result; echo done");
    let next = result(&s, &["resume", v["id"].as_str().unwrap()], 0);
    assert_eq!(next["usage"][0]["tokens"]["input_tokens"], 9);
    assert_eq!(next["usage"][1]["tokens"], "unknown");
    assert_eq!(next["usage"][1]["attempt"], 2);
}

#[test]
fn status_collects_only_when_requested_and_keeps_cached_data_on_failure() {
    let s = fixture("");
    s.usage_file("claude", 0.4);
    s.usage_file("codex", 0.6);
    s.fake(
        "omarchy-agent-usage-claude",
        r#"test "$1" = --force || exit 1
echo '{"limits":[{"label":"Session","percent":0.2}]}'"#,
    );
    s.fake("omarchy-agent-usage-codex", "exit 2");
    for name in ["grok", "agy"] {
        s.fake(&format!("omarchy-agent-usage-{name}"), "exit 99");
    }
    let status = |refresh: bool| {
        let mut c = s.midas();
        c.args(["agent", "status", "--json"]);
        if refresh {
            c.arg("--refresh");
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        json(&out)
    };
    assert_eq!(status(false)["agents"][0]["windows"][0]["used"], 0.4);
    assert!(s.log().is_empty());
    let v = status(true);
    assert_eq!(v["agents"][0]["windows"][0]["used"], 0.2);
    assert_eq!(v["agents"][1]["windows"][0]["used"], 0.6);
    assert!(v["warnings"].to_string().contains("codex failed"));
    assert_eq!(s.log().lines().count(), 2);
}

#[test]
fn budget_reports_windows_scopes_resets_and_reserves_without_collecting() {
    let s = fixture("");
    s.local(&["claude"], &[("claude", "plan='Team'\nreserve=0.20")]);
    write(
        &s.usage,
        "claude.json",
        r#"{"limits":[{"label":"Fable Weekly","percent":0.75,"resetsAt":"2099-01-01T00:00:00Z"},{"label":"Session","percent":0.91,"resetsAt":"2020-01-01T00:00:00Z"}]}"#,
    );
    s.fake("omarchy-agent-usage-claude", "exit 99");
    let out = s.midas().args(["budget", "--json"]).output().unwrap();
    let v = json(&out);
    let plan = &v["plans"][0];
    assert_eq!(plan["plan"], "Team");
    assert_eq!(plan["stale"], true);
    let w = &plan["windows"][0];
    assert_eq!(w["scope"]["model"], "fable");
    assert_eq!(w["reserve"], 0.2);
    assert_eq!(w["unused"], 0.25);
    assert_eq!(w["resets_at"], 4070908800_i64);
    assert_eq!(plan["windows"][1]["used"], 0.0);
    assert_eq!(v["plans"][1]["reserve"], 0.15);
    assert_eq!(v["plans"][2]["reserve"], 0.0);
    s.midas()
        .arg("budget")
        .assert()
        .success()
        .stdout(predicate::str::contains("2099-01-01 00:00:00 UTC"))
        .stdout(predicate::str::contains("25.0% unused"));
    assert!(s.log().is_empty());
}

#[test]
fn parallel_admission_holds_headroom_until_finish_and_resume_rechecks() {
    let s = fixture(VERIFY);
    s.usage_file("claude", 0.80);
    s.fake(
        "claude",
        r#"mkdir -p src; touch src/result "$HOME/admitted"
for i in $(seq 1 160); do test -e "$HOME/release" && exit 0; sleep 0.05; done; exit 1"#,
    );
    std::thread::scope(|scope| {
        let a = scope.spawn(|| start_branch(&s, "feat/first"));
        wait_for_file(&s.home.join("admitted"));
        let v = json(
            &s.midas()
                .env("XDG_STATE_HOME", s.home.join("state"))
                .args(["budget", "--json"])
                .output()
                .unwrap(),
        );
        assert_eq!(v["plans"][0]["windows"][0]["in_flight"], 0.05);
        let b = start(&s, 2);
        assert_eq!(b["status"], "limited");
        assert!(b["reason"].as_str().unwrap().contains("5.0% in flight"));
        let id = b["id"].as_str().unwrap();
        assert_eq!(
            result(&s, &["resume", id, "--agent", "claude"], 2)["status"],
            "limited"
        );
        assert_eq!(s.log().lines().count(), 1);
        write(&s.home, "release", "");
        let first = a.join().unwrap();
        let blocked = result(&s, &["resume", id, "--agent", "claude"], 2);
        assert!(blocked["reason"]
            .as_str()
            .unwrap()
            .contains("5.0% pending refresh"));
        assert_eq!(s.log().lines().count(), 1);
        let finished = first["usage"][0]["finished_at"].as_u64().unwrap();
        while std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            <= finished
        {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        s.usage_file("claude", 0.80);
        assert_eq!(
            result(&s, &["resume", id, "--agent", "claude"], 0)["status"],
            "ready-for-review"
        );
    });
}

#[test]
fn model_specific_estimate_and_independent_reviewer_cannot_cross_reserve() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    write(
        &s.usage,
        "claude.json",
        r#"{"limits":[{"label":"Fable Weekly","percent":0.82}]}"#,
    );
    s.local(&["claude", "codex"], &[("claude", "model='fable'")]);
    assert_eq!(start(&s, 2)["status"], "limited");
    assert!(s.log().is_empty());
    s.local(&["claude", "codex"], &[("claude", "model='opus'")]);
    s.usage_file("codex", 0.81);
    let v = start(&s, 2);
    assert_eq!(v["status"], "limited");
    assert!(v["reason"].as_str().unwrap().contains("reviewer codex"));
    assert_eq!(s.log().lines().count(), 1);
}

#[test]
fn queue_snapshots_a_validated_brief_and_rejects_unattended_full_access() {
    let s = fixture("");
    let path = s.home.join("brief.json");
    write(&s.home, "brief.json", r#"{"goal":"inspect the parser"}"#);
    let entry = result(&s, &["queue", "add", path.to_str().unwrap()], 0);
    fs::remove_file(path).unwrap();
    assert_eq!(entry["permission"], "read-only");
    assert_eq!(entry["brief"]["branch"], "main");
    assert_eq!(result(&s, &["queue", "list"], 0)[0], entry);
    let id = entry["id"].to_string();
    cmd(&s)
        .args([
            "queue",
            "add",
            "SWA-2",
            "--goal",
            "test",
            "--permission",
            "full",
        ])
        .assert()
        .code(3);
    cmd(&s)
        .args([
            "queue",
            "add",
            "SWA-2",
            "--goal",
            "test",
            "--permission",
            "workspace-write",
        ])
        .assert()
        .code(2);
    assert_eq!(result(&s, &["queue", "run-due"], 0)["ran"], false);
    assert_eq!(
        result(&s, &["queue", "remove", &id], 0)["removed"],
        entry["id"]
    );
    cmd(&s).args(["queue", "remove", &id]).assert().code(2);
    assert_eq!(result(&s, &["queue", "list"], 0), serde_json::json!([]));
    assert!(s.log().is_empty());
}

#[cfg(target_os = "linux")]
fn usage_snapshot(s: &Sandbox, agent: &str, offset: i64, used: f64) -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let date = std::process::Command::new("date")
        .current_dir(&s.project)
        .args([
            "-u",
            "-d",
            &format!("@{}", now + offset),
            "+%Y-%m-%dT%H:%M:%SZ",
        ])
        .output()
        .unwrap();
    assert!(date.status.success());
    let reset = String::from_utf8(date.stdout).unwrap();
    let v = serde_json::json!({"ready":true,"limitsFetchedAt":now*1000,"limits":[{"label":"Session","percent":used,"resetsAt":reset.trim()}]});
    write(&s.usage, &format!("{agent}.json"), &v.to_string());
    v
}

#[cfg(target_os = "linux")]
#[test]
fn queue_refuses_unusable_snapshots_other_models_and_a_second_tight_window() {
    let s = fixture("");
    s.local(&["claude"], &[("claude", "model='opus'")]);
    result(
        &s,
        &[
            "queue",
            "add",
            "SWA-1",
            "--goal",
            "review",
            "--branch",
            "feat/later",
        ],
        0,
    );
    let run = || result(&s, &["queue", "run-due"], 0);
    for (offset, used) in [(-10, 0.0), (7 * 3600, 0.1), (1200, 0.71)] {
        usage_snapshot(&s, "claude", offset, used);
        assert_eq!(run()["ran"], false);
    }
    let v = usage_snapshot(&s, "claude", 1800, 0.1);
    for bad in [
        "stale",
        "missing",
        "future",
        "retry",
        "not_ready",
        "unknown",
        "model",
        "tight",
        "long",
        "invalid",
        "expired",
    ] {
        let mut value = v.clone();
        if matches!(bad, "tight" | "long" | "invalid" | "expired") {
            value["limits"].as_array_mut().unwrap().push(Value::Null);
        }
        match bad {
            "stale" => value["limitsStale"] = true.into(),
            "missing" => value["limitsFetchedAt"] = Value::Null,
            "future" => {
                value["limitsFetchedAt"] =
                    (v["limitsFetchedAt"].as_i64().unwrap() + 86400000).into()
            }
            "retry" => value["retryAdvised"] = true.into(),
            "not_ready" => value["ready"] = false.into(),
            "unknown" => value["limits"][0]["resetsAt"] = Value::Null,
            "model" => value["limits"][0]["label"] = "Fable Weekly".into(),
            "long" => {
                value["limits"][1] = serde_json::json!({"label":"Weekly","percent":0.5,"resetsAt":"2099-01-01T00:00:00Z"})
            }
            "tight" => {
                value["limits"][1] = serde_json::json!({"label":"Weekly","percent":0.79,"resetsAt":"2099-01-01T00:00:00Z"})
            }
            "expired" => {
                value["limits"][1] = serde_json::json!({"label":"Weekly","percent":0.2,"resetsAt":"2020-01-01T00:00:00Z"})
            }
            _ => value["limits"][1] = serde_json::json!({"label":"Weekly","percent":"bad"}),
        }
        write(&s.usage, "claude.json", &value.to_string());
        assert_eq!(run()["ran"], false, "{bad}");
    }
    assert_eq!(
        result(&s, &["queue", "list"], 0).as_array().unwrap().len(),
        1
    );
    assert!(!s.project.join(".git/refs/heads/feat/later").exists());
    assert!(s.log().is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn human_queue_output_explains_skips_on_deferral_and_dispatch() {
    let s = fixture("");
    result(
        &s,
        &["queue", "add", "SWA-1", "--goal", "wait", "-a", "claude"],
        0,
    );
    let run = || {
        human_cmd(&s)
            .args(["queue", "run-due", "--quiet"])
            .assert()
            .success()
    };
    let skipped = "Skipped queue item 1 · no eligible reset window with fresh spare allowance";
    run()
        .stdout(predicate::str::contains("Deferred"))
        .stdout(predicate::str::contains(skipped));
    usage_snapshot(&s, "codex", 1800, 0.25);
    result(
        &s,
        &["queue", "add", "SWA-2", "--goal", "run", "-a", "codex"],
        0,
    );
    run()
        .stdout(predicate::str::contains("ready-for-review"))
        .stdout(predicate::str::contains(skipped));
}

#[cfg(target_os = "linux")]
#[test]
fn queue_selects_only_a_due_provider_runs_once_and_waits_for_new_limits() {
    let s = fixture("");
    s.fake("codex", "cat >$HOME/prompt; sleep 0.4; echo opinion");
    s.usage_file("claude", 0.01);
    usage_snapshot(&s, "codex", 90 * 60, 0.42);
    let first = result(
        &s,
        &["queue", "add", "SWA-1", "--goal", "first", "-a", "claude"],
        0,
    );
    let second = result(
        &s,
        &["queue", "add", "SWA-2", "--goal", "second opinion"],
        0,
    );
    result(&s, &["queue", "add", "SWA-3", "--goal", "later"], 0);
    let run = || result(&s, &["queue", "run-due"], 0);
    let v = std::thread::scope(|scope| {
        let job = scope.spawn(run);
        wait_for_file(&s.home.join("prompt"));
        assert_eq!(run()["ran"], false);
        job.join().unwrap()
    });
    assert_eq!(v["queue_id"], second["id"]);
    assert_eq!(v["agent"], "codex");
    assert_eq!(v["permission"], "read-only");
    assert_eq!(v["status"], "ready-for-review");
    assert_eq!(run()["ran"], false);
    let pending = result(&s, &["queue", "list"], 0);
    assert_eq!(pending[0], first);
    assert_eq!(pending.as_array().unwrap().len(), 2);
    assert_eq!(s.log().lines().count(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn queue_respects_live_foreground_work_across_branches() {
    let s = fixture("");
    usage_snapshot(&s, "codex", 1800, 0.25);
    result(
        &s,
        &["queue", "add", "SWA-2", "--goal", "opinion", "-a", "codex"],
        0,
    );
    s.fake("claude",r#"touch "$HOME/active"; for i in $(seq 1 150); do test -e "$HOME/release" && { echo inspected; exit 0; }; sleep 0.05; done; exit 1"#);
    std::thread::scope(|scope| {
        let fg = scope.spawn(|| {
            result(
                &s,
                &[
                    "start",
                    "SWA-1",
                    "--goal",
                    "review",
                    "--branch",
                    "feat/other",
                    "-a",
                    "claude",
                    "--permission",
                    "read-only",
                ],
                0,
            )
        });
        wait_for_file(&s.home.join("active"));
        let deferred = result(&s, &["queue", "run-due"], 0);
        write(&s.home, "release", "");
        fg.join().unwrap();
        assert!(deferred["reason"].as_str().unwrap().contains("active"));
    });
    assert_eq!(s.log().lines().count(), 1);
    assert_eq!(result(&s, &["queue", "run-due"], 0)["agent"], "codex");
}

#[cfg(target_os = "linux")]
#[test]
fn queued_writes_keep_verification_and_block_review_without_fresh_headroom() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    usage_snapshot(&s, "claude", 1000, 0.1);
    let added = result(
        &s,
        &[
            "queue",
            "add",
            "SWA-5",
            "--goal",
            "write tests",
            "--branch",
            "feat/test",
            "--allow",
            "src/",
            "--permission",
            "workspace-write",
        ],
        0,
    );
    assert!(!s.project.join(".git/refs/heads/feat/test").exists());
    let job = result(&s, &["queue", "run-due"], 2);
    assert_eq!(job["queue_id"], added["id"]);
    assert_eq!(job["checks"][0]["exit_code"], 0);
    assert_eq!(job["status"], "limited");
    assert!(job["reason"]
        .as_str()
        .unwrap()
        .contains("fresh backfill headroom"));
    assert_eq!(s.log().lines().count(), 1);
    assert_eq!(result(&s, &["queue", "list"], 0), serde_json::json!([]));
    assert!(dir(&s, &job).join("handoff.md").is_file());
}

#[test]
fn grok_and_agy_job_json_preserves_messages_and_only_provider_reported_counts() {
    for (provider, body, count) in [
        (
            "grok",
            r#"{"text":"final summary","usage":{"input_tokens":14,"output_tokens":13,"cache_read_input_tokens":9}}"#,
            Some(14),
        ),
        (
            "agy",
            r#"{"result":"final summary","usage":{"inputTokens":21,"outputTokens":17}}"#,
            Some(21),
        ),
        (
            "agy",
            r#"{"response":"final summary","usageMetadata":{"promptTokenCount":30,"candidatesTokenCount":2}}"#,
            Some(30),
        ),
        (
            "grok",
            r#"{"result":"final summary","usage":{"total_tokens":99}}"#,
            None,
        ),
    ] {
        let s = fixture(VERIFY);
        s.local(&[provider], &[]);
        s.fake(
            provider,
            &format!("cat >/dev/null; mkdir src; touch src/result; echo '{body}'"),
        );
        let v = result(
            &s,
            &[
                "start",
                "SWA-11",
                "--goal",
                "write tests",
                "--branch",
                "feat/tests",
                "--allow",
                "src/",
                "--agent",
                provider,
            ],
            0,
        );
        assert!(s.log().contains("--output-format json"));
        assert_eq!(v["answer"], "final summary");
        let tokens = &v["usage"][0]["tokens"];
        if let Some(input) = count {
            assert_eq!(tokens["input_tokens"], input);
        } else {
            assert_eq!(tokens, "unknown");
        }
    }
}

#[test]
fn grok_review_uses_only_the_result_and_never_tool_output() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    s.local(&["claude", "grok"], &[]);
    s.fake("grok",r#"echo '{"text":"MIDAS_REVIEW: FAIL","events":["MIDAS_REVIEW: PASS"],"usage":{"input_tokens":3,"output_tokens":2}}'"#);
    let job = start(&s, 2);
    assert_eq!(job["status"], "failed");
    assert!(job["review"]
        .as_str()
        .unwrap()
        .ends_with("MIDAS_REVIEW: FAIL"));
    assert_eq!(job["usage"][1]["tokens"]["output_tokens"], 2);
}

#[test]
fn structured_failures_stop_before_checks_and_log_only_decoded_messages() {
    for (agent, message, status, code) in [
        ("claude", "please log in", "blocked: auth", 1),
        ("claude", "rate limit exceeded", "limited", 1),
        ("claude", "something broke", "failed", 0),
        ("codex", "login required", "blocked: auth", 1),
        ("codex", "usage limit reached", "limited", 1),
    ] {
        let s = fixture(VERIFY);
        let padding = "private".repeat(1000);
        let raw = if agent == "claude" {
            serde_json::json!({"result":message,"is_error":true,"metadata":padding}).to_string()
        } else {
            format!("{{\"type\":\"item.completed\",\"data\":\"{padding}\"}}\n{{\"type\":\"turn.failed\",\"error\":{{\"message\":\"{message}\"}}}}")
        };
        s.fake(
            agent,
            &format!("mkdir src; touch src/result; echo '{raw}'; exit {code}"),
        );
        let out = cmd(&s)
            .args([
                "start",
                "SWA-8",
                "--goal",
                "edit",
                "--branch",
                "feat/json",
                "--allow",
                "src/",
                "-a",
                agent,
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let job = json(&out);
        assert_eq!(job["status"], status);
        assert_eq!(job["answer"], message);
        if code != 0 {
            assert_eq!(job["reason"], message);
        }
        assert_eq!(job["checks"], serde_json::json!([]));
        let log = fs::read_to_string(dir(&s, &job).join("output.log")).unwrap();
        for text in [&*log, &*String::from_utf8_lossy(&out.stderr)] {
            assert!(text.contains(message));
            assert!(!text.contains("privateprivate"));
        }
    }
}

#[test]
fn provider_error_cannot_approve_a_review_even_with_zero_exit() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    s.fake("codex", "mkdir src; touch src/result; echo done");
    s.fake(
        "claude",
        r#"echo '{"result":"MIDAS_REVIEW: PASS","is_error":true}'"#,
    );
    let job = result(
        &s,
        &[
            "start",
            "SWA-8",
            "--goal",
            "edit",
            "--allow",
            "src/",
            "--branch",
            "feat/fail",
            "-a",
            "codex",
        ],
        2,
    );
    assert_eq!(job["status"], "failed");
    assert!(job["reason"]
        .as_str()
        .unwrap()
        .contains("review incomplete"));
}

#[test]
fn slow_checkout_does_not_hold_the_registry_lock() {
    let s = fixture(VERIFY);
    let hook = s.project.join(".git/hooks/post-checkout");
    fs::write(
        &hook,
        r#"#!/bin/sh
case "$PWD" in
  *-feat-slow)
    touch "$HOME/slow"
    for i in $(seq 1 160); do test -e "$HOME/go" && exit 0; sleep 0.05; done
    exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    std::thread::scope(|scope| {
        let slow = scope.spawn(|| start_branch(&s, "feat/slow"));
        wait_for_file(&s.home.join("slow"));
        start_branch(&s, "feat/fast");
        write(&s.home, "go", "");
        slow.join().unwrap();
    });
    let reg: Value =
        serde_json::from_slice(&fs::read(s.project.join(".git/midas-instances.json")).unwrap())
            .unwrap();
    assert_eq!(reg["instances"][0]["branch"], "feat/fast");
    assert_eq!(reg["instances"][1]["branch"], "feat/slow");
}

fn state_sql(s: &Sandbox, sql: &str) {
    use sqlx::Connection;
    let path = s.home.join("state/midas/state.sqlite3");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut db = sqlx::SqliteConnection::connect_with(
                &sqlx::sqlite::SqliteConnectOptions::new().filename(path),
            )
            .await
            .unwrap();
            sqlx::raw_sql(sql).execute(&mut db).await.unwrap();
        });
}

#[cfg(target_os = "linux")]
#[test]
fn queue_reports_corruption_removed_profiles_and_dirty_checkouts_before_next_launch() {
    let s = fixture(VERIFY);
    usage_snapshot(&s, "codex", 1800, 0.25);
    for goal in ["bad", "removed", "dirty", "works"] {
        let mut args = vec!["queue", "add", "SWA-1", "--goal", goal, "-a", "codex"];
        if goal == "removed" {
            args.extend(["--verify", "custom"]);
        }
        if goal == "works" {
            args.extend(["--branch", "feat/good"]);
        }
        result(&s, &args, 0);
    }
    state_sql(&s, "UPDATE backfill SET document='bad' WHERE id=1");
    let list = result(&s, &["queue", "list"], 0);
    assert!(list[0]["reason"]
        .as_str()
        .unwrap()
        .contains("invalid queue document"));
    assert_eq!(list[3]["brief"]["goal"], "works");
    write(
        &s.project,
        "midas.toml",
        "[flow]\ntrunk='main'\n[agents.verify.default]\ncommands=['true']\n",
    );
    git(&s.project, &["commit", "-qam", "drop custom"], None);
    write(&s.project, "dirty", "untracked");
    let job = result(&s, &["queue", "run-due"], 0);
    assert_eq!(job["queue_id"], 4, "{job}");
    for (i, reason) in ["invalid queue document", "verification profile", "dirty"]
        .iter()
        .enumerate()
    {
        assert_eq!(job["skipped"][i]["id"], i + 1);
        assert!(job["skipped"][i]["reason"]
            .as_str()
            .unwrap()
            .contains(reason));
    }
    assert_eq!(
        result(&s, &["queue", "list"], 0).as_array().unwrap().len(),
        3
    );
    assert_eq!(s.log().lines().count(), 1);
}

#[cfg(all(target_os = "linux", debug_assertions))]
#[test]
fn rising_load_at_admission_defers_before_allocating_any_checkout_or_job() {
    let s = fixture("");
    usage_snapshot(&s, "codex", 1800, 0.25);
    result(
        &s,
        &[
            "queue",
            "add",
            "SWA-1",
            "--goal",
            "later",
            "-a",
            "codex",
            "--branch",
            "feat/defer",
        ],
        0,
    );
    // The branch is resolved after the initial idle probe and before locked admission.
    executable(
        &s,
        "git",
        r#"case "$*" in
    *check-ref-format*) echo 999999 > "$HOME/loadavg";;
esac
PATH="${PATH#*:}" exec git "$@""#,
    );
    let v = result(&s, &["queue", "run-due"], 0);
    assert_eq!(v["ran"], false);
    assert!(v["skipped"][0]["reason"].as_str().unwrap().contains("CPU"));
    assert!(!s.project.join(".git/refs/heads/feat/defer").exists());
    assert!(!s.project.join(".git/midas-instances.json").exists());
    assert!(!s._keep.path().join("project-feat-defer").exists());
    assert_eq!(
        fs::read_dir(s.home.join("state/midas/jobs"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        result(&s, &["queue", "list"], 0).as_array().unwrap().len(),
        1
    );
    write(&s.home, "meminfo", "MemAvailable: 0 kB");
    assert!(result(&s, &["queue", "run-due"], 0)["reason"]
        .as_str()
        .unwrap()
        .contains("memory"));
}

fn assert_rolled_back(s: &Sandbox, slug: &str) {
    assert!(!s
        .project
        .join(format!(".git/refs/heads/feat/{slug}"))
        .exists());
    assert!(!s._keep.path().join(format!("project-feat-{slug}")).exists());
    let registry: Value =
        serde_json::from_slice(&fs::read(s.project.join(".git/midas-instances.json")).unwrap())
            .unwrap();
    assert_eq!(registry["instances"], serde_json::json!([]));
    assert_eq!(
        fs::read_dir(s.home.join("state/midas/jobs"))
            .unwrap()
            .count(),
        0
    );
}

#[cfg(all(target_os = "linux", debug_assertions))]
#[test]
fn slow_queue_checkout_allows_budget_and_rolls_back_on_late_deferral() {
    let s = fixture("");
    usage_snapshot(&s, "codex", 1800, 0.25);
    result(
        &s,
        &[
            "queue",
            "add",
            "SWA-1",
            "--goal",
            "later",
            "-a",
            "codex",
            "--branch",
            "feat/slow",
        ],
        0,
    );
    let hook = s.project.join(".git/hooks/post-checkout");
    fs::write(
        &hook,
        r#"#!/bin/sh
touch "$HOME/slow"
for i in $(seq 1 160); do test -e "$HOME/go" && exit 0; sleep 0.05; done
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    std::thread::scope(|scope| {
        let slow = scope.spawn(|| result(&s, &["queue", "run-due"], 0));
        wait_for_file(&s.home.join("slow"));
        s.midas()
            .env("XDG_STATE_HOME", s.home.join("state"))
            .args(["budget", "--json"])
            .assert()
            .success();
        write(&s.home, "loadavg", "999999");
        write(&s.home, "go", "");
        let deferred = slow.join().unwrap();
        assert_eq!(deferred["ran"], false);
        assert!(deferred["skipped"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("CPU"));
    });
    assert_rolled_back(&s, "slow");
    assert_eq!(
        result(&s, &["queue", "list"], 0).as_array().unwrap().len(),
        1
    );
    assert!(s.log().is_empty());
}

#[test]
fn start_resume_and_accept_each_expire_history_without_losing_a_resumable_job() {
    let s = fixture("[agents.verify.default]\ncommands=['test -f \"$HOME/pass\"']");
    write(&s.home, "pass", "");
    let launch = |code| {
        result(
            &s,
            &[
                "start",
                "SWA-1",
                "--goal",
                "inspect",
                "--permission",
                "read-only",
                "-a",
                "codex",
            ],
            code,
        )
    };
    let mut settled = vec![];
    for _ in 0..3 {
        let job = launch(0);
        result(&s, &["accept", job["id"].as_str().unwrap()], 0);
        settled.push(job);
    }
    let age = |job: &Value| {
        assert!(dir(&s, job).exists());
        state_sql(
            &s,
            &format!(
                "UPDATE jobs SET updated=0 WHERE id='{}'",
                job["id"].as_str().unwrap()
            ),
        );
    };
    age(&settled[0]);
    fs::remove_file(s.home.join("pass")).unwrap();
    let failed = launch(2);
    assert!(!dir(&s, &settled[0]).exists());
    assert_eq!(failed["status"], "failed");
    let id = failed["id"].as_str().unwrap();
    age(&failed);
    age(&settled[1]);
    write(&s.home, "pass", "");
    assert_eq!(result(&s, &["resume", id], 0)["attempt"], 2);
    assert!(!dir(&s, &settled[1]).exists());
    age(&settled[2]);
    result(&s, &["accept", id], 0);
    assert!(!dir(&s, &settled[2]).exists());
    assert_eq!(result(&s, &["status"], 0).as_array().unwrap().len(), 1);
}

fn with_state(s: &Sandbox) -> Command {
    let mut command = s.midas();
    command
        .env("XDG_STATE_HOME", s.home.join("state"))
        .arg("--json");
    command
}

#[test]
fn collector_titles_and_shared_families_reach_routing_and_job_budget() {
    let s = fixture("");
    let explain = || {
        json(
            &s.midas()
                .args(["agent", "explain", "-p", "inspect", "--json"])
                .output()
                .unwrap(),
        )
    };
    s.local(
        &["codex"],
        &[(
            "codex",
            "model='gpt-5.3-codex'\nfallback_models=['gpt-6.3-astra']",
        )],
    );
    write(
        &s.usage,
        "codex.json",
        r#"{"limits":[{"label":"Weekly (7-day)","title":"GPT-5.3-Codex Weekly","percent":1.0,"resetsAt":"2099-01-01T00:00:00Z"}]}"#,
    );
    assert_eq!(explain()["model"], "gpt-6.3-astra");
    let args = [
        "start",
        "SWA-1",
        "--goal",
        "inspect",
        "--permission",
        "read-only",
        "-a",
        "codex",
    ];
    assert_eq!(result(&s, &args, 0)["model"], "gpt-6.3-astra");
    write(
        &s.usage,
        "codex.json",
        r#"{"limits":[{"label":"Spend limit","title":"Spend limit","percent":0.95,"resetsAt":"2099-01-01T00:00:00Z"}]}"#,
    );
    assert_eq!(explain()["recovery"], true);
    assert_eq!(result(&s, &args, 2)["status"], "limited");

    write(
        &s.usage,
        "agy.json",
        r#"{"limits":[{"label":"Claude/GPT Weekly","title":"Claude/GPT Weekly","percent":1.0,"resetsAt":"2099-01-01T00:00:00Z"}]}"#,
    );
    for model in ["claude-opus", "gpt-5.3", "gemini-pro"] {
        s.local(&["agy"], &[("agy", &format!("model='{model}'"))]);
        assert_eq!(explain()["recovery"], model != "gemini-pro");
    }
    s.local(&["grok"], &[]);
    write(
        &s.usage,
        "grok.json",
        r#"{"ready":false,"usageStatusText":"Sign-in expired","limits":[]}"#,
    );
    assert_eq!(
        result(
            &s,
            &[
                "start",
                "SWA-2",
                "--goal",
                "inspect",
                "--permission",
                "read-only"
            ],
            2
        )["status"],
        "blocked: auth"
    );
}

#[test]
fn direct_run_is_advisory_and_paces_job_start_and_resume() {
    let s = fixture("[agents.routing]\nstrategy='quality'");
    s.local(
        &["claude", "codex"],
        &[("claude", "preference=1.0"), ("codex", "preference=0.0")],
    );
    s.usage_file("claude", 0.79);
    s.usage_file("codex", 0.70);
    s.fake("claude", r#"cat >/dev/null; touch "$HOME/direct"
for i in $(seq 1 200); do test -e "$HOME/release" && echo done && exit 0; sleep 0.05; done; exit 1"#);
    let goal = "refactor the parser module and debug the deadlock";
    let ranking = json(
        &with_state(&s)
            .args(["agent", "explain", "-p", goal, "--permission", "read-only"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        ranking["fallback_order"],
        serde_json::json!(["claude", "codex"])
    );
    let budget =
        || json(&with_state(&s).arg("budget").output().unwrap())["plans"][0]["windows"][0].clone();
    std::thread::scope(|scope| {
        let call = scope.spawn(|| {
            with_state(&s)
                .args(["agent", "run", "-a", "claude", "-p", "inspect"])
                .output()
                .unwrap()
        });
        wait_for_file(&s.home.join("direct"));
        assert_eq!(budget()["in_flight"], 0.05);
        let args = [
            "start",
            "SWA-1",
            "--goal",
            goal,
            "--permission",
            "read-only",
        ];
        let job = result(&s, &args, 0);
        assert_eq!(job["agent"], "codex");
        assert_eq!(job["contributors"], serde_json::json!(["codex"]));
        let mut forced = args.to_vec();
        forced.extend(["-a", "claude"]);
        let blocked = result(&s, &forced, 2);
        assert_eq!(blocked["status"], "limited");
        write(&s.home, "release", "");
        assert!(call.join().unwrap().status.success());
        assert_eq!(budget()["in_flight"], 0.0);
        assert_eq!(budget()["pending"], 0.05);
        assert_eq!(
            result(&s, &["resume", blocked["id"].as_str().unwrap()], 0)["agent"],
            "codex"
        );
    });
    // All plans inside reserve: direct routing still runs the least-used one.
    s.usage_file("claude", 0.93);
    s.usage_file("codex", 0.89);
    let out = with_state(&s)
        .args(["agent", "run", "-p", "inspect"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(json(&out)["agent"], "codex");
}

#[test]
fn council_and_review_record_actual_calls_and_advise_backfill_of_completions() {
    let s = fixture("");
    s.local(&["codex", "claude"], &[]);
    for id in ["claude", "codex"] {
        s.fake(id, "cat >/dev/null; echo findings");
        s.usage_file(id, 0.1);
    }
    #[cfg(target_os = "linux")]
    usage_snapshot(&s, "codex", 1800, 0.1);
    let council = || {
        with_state(&s)
            .args([
                "agent",
                "council",
                "review this",
                "--lenses",
                "arch,ux",
                "--synthesizer",
                "codex",
            ])
            .output()
            .unwrap()
    };
    with_state(&s)
        .args(["agent", "council", "inspect", "--dry-run"])
        .assert()
        .success();
    assert!(!s.home.join("state/midas/state.sqlite3").exists());
    let out = council();
    assert!(out.status.success(), "{out:?}");
    let v = json(&with_state(&s).arg("budget").output().unwrap());
    assert_eq!(v["plans"][0]["windows"][0]["pending"], 0.05);
    assert_eq!(v["plans"][1]["windows"][0]["pending"], 0.10);
    #[cfg(target_os = "linux")]
    {
        // Otherwise due, but the snapshot predates the council.
        result(
            &s,
            &["queue", "add", "SWA-1", "--goal", "inspect", "-a", "codex"],
            0,
        );
        assert_eq!(result(&s, &["queue", "run-due"], 0)["ran"], false);
    }
    write(&s.project, "old", "changed\n");
    git(&s.project, &["commit", "-qam", "change"], None);
    with_state(&s)
        .args(["agent", "review", "--base", "HEAD~1", "--exclude", "claude"])
        .assert()
        .success();
    state_sql(
        &s,
        "CREATE TEMP TABLE verify(n CHECK(n=1));
        INSERT INTO verify SELECT count(*)=4 AND count(finished)=4 FROM direct_calls;
        INSERT INTO verify SELECT count(*)=2 FROM last_call WHERE finished>0;
        INSERT INTO verify SELECT count(*)=0 FROM jobs;",
    );
}

#[test]
fn reviewer_tries_the_next_affordable_independent_provider() {
    let s = fixture(&format!(
        "{VERIFY}\n[agents.review]\nrequired=true\n[agents.routing]\nstrategy='quality'"
    ));
    s.local(
        &["claude", "codex", "grok"],
        &[
            ("codex", "preference=1.0"),
            ("grok", "preference=0.0\nreserve=0.15"),
        ],
    );
    s.usage_file("codex", 0.79);
    s.usage_file("grok", 0.79);
    s.fake(
        "grok",
        r#"cat >/dev/null; echo '{"text":"MIDAS_REVIEW: PASS"}'"#,
    );
    with_state(&s)
        .args(["agent", "run", "-a", "codex", "-p", "inspect"])
        .assert()
        .success();
    let job = start(&s, 0);
    assert_eq!(job["usage"][1]["agent"], "grok");
    assert_eq!(job["usage"].as_array().unwrap().len(), 2);
    assert_eq!(s.log().lines().count(), 3);
}

#[test]
fn job_status_leaves_finished_exports_untouched_and_repairs_missing_manifest() {
    let s = fixture(VERIFY);
    let v = start(&s, 0);
    let manifest = dir(&s, &v).join("manifest.json");
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    fs::OpenOptions::new()
        .write(true)
        .open(&manifest)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let id = v["id"].as_str().unwrap();
    assert_eq!(result(&s, &["status"], 0)[0]["id"], id);
    assert_eq!(result(&s, &["status", id], 0)["status"], "ready-for-review");
    assert_eq!(manifest.metadata().unwrap().modified().unwrap(), old);
    fs::remove_file(&manifest).unwrap();
    result(&s, &["status", id], 0);
    assert!(manifest.is_file());
}

#[test]
fn missing_running_directory_releases_reservations_and_unblocks_admission() {
    let s = fixture(VERIFY);
    s.usage_file("claude", 0.1);
    let v = start(&s, 0);
    fs::remove_dir_all(dir(&s, &v)).unwrap();
    state_sql(&s, "UPDATE jobs SET document=json_set(document,'$.status','running','$.usage[0].finished_at',NULL)");
    let budget = json(&with_state(&s).arg("budget").output().unwrap());
    assert_eq!(budget["plans"][0]["windows"][0]["in_flight"], 0.0);
    let job = &result(&s, &["status"], 0)[0];
    assert_eq!(job["status"], "interrupted");
    assert!(job["reason"]
        .as_str()
        .unwrap()
        .contains("missing job directory"));
    state_sql(
        &s,
        "CREATE TEMP TABLE verify(n CHECK(n=0));
        INSERT INTO verify SELECT count(*) FROM jobs WHERE document->>'$.status'='running';",
    );
    #[cfg(target_os = "linux")]
    {
        usage_snapshot(&s, "codex", 1800, 0.1);
        result(
            &s,
            &[
                "queue", "add", "SWA-2", "--goal", "inspect", "-a", "codex", "--verify", "custom",
            ],
            0,
        );
        assert_eq!(result(&s, &["queue", "run-due"], 0)["agent"], "codex");
    }
}

#[test]
fn verified_review_survives_a_preview_lease_that_outlasts_teardown() {
    let s = fixture(&format!("{VERIFY}\n[agents.review]\nrequired=true"));
    s.fake(
        "claude",
        r#"mkdir src; touch src/result "$HOME/waiting"
for i in $(seq 1 200); do test -e "$HOME/release" && exit 0; sleep 0.05; done; exit 1"#,
    );
    std::thread::scope(|scope| {
        let job = scope.spawn(|| start(&s, 0));
        wait_for_file(&s.home.join("waiting"));
        let running = &result(&s, &["status"], 0)[0];
        let attempt = dir(&s, running).join("attempt-1");
        let lease = fs::File::create(attempt.join("previews.lock")).unwrap();
        lease.lock_shared().unwrap();
        write(&s.home, "release", "");
        let v = job.join().unwrap();
        assert_eq!(v["status"], "ready-for-review");
        assert!(v["review"].as_str().unwrap().contains("MIDAS_REVIEW: PASS"));
        assert!(v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("preview still stopping")));
        assert!(attempt.join("stop-previews").is_file());
    });
}
