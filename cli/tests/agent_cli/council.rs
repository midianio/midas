//! Fake CLIs only. All agent names are shadowed, including excluded providers.
use super::*;

fn panel() -> Sandbox {
    let s = Sandbox::new();
    for name in ["codex", "claude", "grok", "agy"] {
        s.fake(
            name,
            "cat >/dev/null; echo \"$MIDAS_AGENT_PARENT findings\"",
        );
    }
    s.local(&["codex", "claude", "grok", "agy"], &[]);
    s
}

fn repo(s: &Sandbox, policy: &str) {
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
        &format!("[flow]\ntrunk = \"main\"\n{policy}"),
    );
    git(&s.project, &["add", "midas.toml"], None);
    git(&s.project, &["commit", "-qm", "base"], None);
}

fn result(s: &Sandbox, args: &[&str], code: i32) -> serde_json::Value {
    let out = s
        .midas()
        .args(["agent", "council", "--json"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    json(&out)
}

fn artifacts(v: &serde_json::Value) -> PathBuf {
    let dir = PathBuf::from(v["artifact_dir"].as_str().unwrap());
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(&saved, v);
    dir
}

#[test]
fn parallel_panel_uses_private_read_only_commands_and_saves_every_report() {
    let s = panel();
    repo(
        &s,
        "[agents.permissions]\ndefault = \"full\"\nmax = \"full\"\n",
    );
    // A sequential implementation deadlocks at this barrier and times out.
    for agent in ["claude", "codex", "grok"] {
        s.fake(agent, r#"
set -eu
[ "$MIDAS_AGENT_PERMISSION" = read-only ] && [ "$MIDAS_AGENT_DEPTH" = 1 ] && [ "$AI_ROUTER_DEPTH" = 1 ] || exit 7
cat > "$HOME/$MIDAS_AGENT_PARENT.input"
while [ ! -f "$HOME/claude.input" ] || [ ! -f "$HOME/codex.input" ] || [ ! -f "$HOME/grok.input" ]; do sleep 0.03; done
echo "debug $MIDAS_AGENT_PARENT" >&2
echo "answer $MIDAS_AGENT_PARENT"
"#);
    }
    let v = result(
        &s,
        &[
            "--timeout",
            "5",
            "--lenses",
            "arch,ux,security,docs,perf",
            "--no-synthesis",
            "private question",
        ],
        0,
    );
    assert_eq!(v["permission"], "read-only");
    assert_eq!(v["members"].as_array().unwrap().len(), 3);
    assert!(v["synthesis"].is_null());
    assert!(v["excluded"]["agy"]
        .as_str()
        .unwrap()
        .contains("not eligible for read-only"));
    assert_eq!(s.log().lines().count(), 3);
    assert!(!s.log().contains("private question"));
    let dir = artifacts(&v);
    assert!(dir.starts_with(
        s.home
            .join(".local/state/midas/councils")
            .canonicalize()
            .unwrap()
    ));
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o077, 0);
    assert_eq!(
        fs::read_to_string(dir.join("prompt.md")).unwrap(),
        "private question"
    );
    let mut count = 0;
    for m in v["members"].as_array().unwrap() {
        let id = m["agent"].as_str().unwrap();
        let flags = match id {
            "codex" => "-s read-only",
            "claude" => "--permission-mode plan",
            "grok" => "--sandbox read-only --always-approve --prompt-file /dev/stdin",
            _ => panic!("unexpected agent {id}"),
        };
        let command = m["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(command.contains(flags) && s.log().contains(&command));
        assert_eq!(m["status"], "ok");
        assert_eq!(m["exit_code"], 0);
        assert!(m["duration_ms"].is_number());
        count += m["lenses"].as_array().unwrap().len();
        let input = fs::read_to_string(dir.join(id).join("prompt.md")).unwrap();
        assert!(input.contains("private question"));
        assert_eq!(
            input,
            fs::read_to_string(s.home.join(format!("{id}.input"))).unwrap()
        );
        assert_eq!(
            fs::read_to_string(dir.join(id).join("output.md")).unwrap(),
            format!("answer {id}\n")
        );
        assert_eq!(
            fs::read_to_string(dir.join(id).join("stderr.log")).unwrap(),
            format!("debug {id}\n")
        );
    }
    assert_eq!(count, 5);
}

#[test]
fn dry_run_respects_quota_reserves_disabled_caller_and_exclusions_even_for_synthesis() {
    let s = panel();
    s.usage_file("codex", 0.9);
    s.local(&["claude", "codex", "agy"], &[]);
    let v = result(&s, &["--dry-run", "--skill", "code-review"], 0);
    assert!(v["dry_run"].as_bool().unwrap());
    assert_eq!(v["members"].as_array().unwrap().len(), 1);
    assert_eq!(v["members"][0]["agent"], "claude");
    assert_eq!(v["synthesis"]["command"][5], "plan");
    assert!(v["excluded"]["codex"].as_str().unwrap().contains("reserve"));
    assert!(v["excluded"]["grok"].as_str().unwrap().contains("disabled"));
    assert!(!s.home.join(".local").exists());
    for id in ["agy", "grok", "codex"] {
        s.midas()
            .args(["agent", "council", "--synthesizer", id, "question"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(id));
    }
    for flag in ["--second-opinion", "--exclude=claude"] {
        s.midas()
            .env("CLAUDECODE", "1")
            .args(["agent", "council", "--allow-nested", flag, "question"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("no eligible read-only agents"));
    }
    s.usage_file("claude", 1.0);
    s.midas()
        .args(["agent", "council", "question"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("at/over limit"));
    assert!(s.log().is_empty());
}

#[test]
fn partial_failure_is_nonzero_and_only_successful_findings_reach_synthesis() {
    let s = panel();
    s.fake("codex", CODEX_OK);
    s.fake(
        "grok",
        "echo misleading; echo 'rate limit exceeded' >&2; exit 9",
    );
    s.fake(
        "claude",
        r#"
input=$(cat)
case "$input" in
    Synthesize*) echo verdict ;;
    *) echo independent; echo diagnostic >&2 ;;
esac"#,
    );
    let v = result(&s, &["--synthesizer", "claude", "question"], 2);
    let dir = artifacts(&v);
    assert_eq!(v["ok"], false);
    assert_eq!(v["synthesis"]["output"], "verdict\n");
    let prompt = fs::read_to_string(dir.join("synthesis/prompt.md")).unwrap();
    assert!(prompt.contains("FAKE ANSWER") && prompt.contains("independent"));
    for excluded in [
        "rate limit exceeded",
        "misleading",
        "diagnostic",
        "transcript",
    ] {
        assert!(!prompt.contains(excluded));
    }
    let failed = v["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["agent"] == "grok")
        .unwrap();
    assert_eq!(failed["exit_code"], 9);
    assert_eq!(failed["status"], "failed");
    assert!(failed["stderr_tail"]
        .as_str()
        .unwrap()
        .contains("rate limit exceeded"));
    assert_eq!(s.log().lines().count(), 4);
    assert_eq!(s.log().matches("--permission-mode plan").count(), 2);
}

#[test]
fn synthesis_handles_large_reports_and_propagates_its_own_failure() {
    let s = panel();
    s.fake("grok", r#"cat > "$HOME/input"; echo merged"#);
    s.fake("claude", "cat");
    let out = s
        .midas()
        .args([
            "agent",
            "council",
            "--stdin",
            "--json",
            "--synthesizer",
            "grok",
            "--skill",
            "design-critique",
        ])
        .write_stdin("x".repeat(150_000))
        .output()
        .unwrap();
    assert!(out.status.success());
    let v = json(&out);
    assert_eq!(v["synthesis"]["output"], "merged\n");
    let input = fs::read_to_string(s.home.join("input")).unwrap();
    assert!(input.starts_with("Synthesize") && input.len() > 300_000);
    assert!(s.log().len() < 2000);
    s.fake(
        "claude",
        r#"case "$(cat)" in Synthesize*) exit 7 ;; *) echo ok ;; esac"#,
    );
    let v = result(&s, &["--synthesizer", "claude", "question"], 2);
    assert_eq!(v["synthesis"]["exit_code"], 7);
    assert_eq!(v["synthesis"]["status"], "failed");
    artifacts(&v);
}

#[test]
fn read_only_violation_stops_synthesis_and_is_also_checked_on_the_synthesizer() {
    let s = panel();
    repo(&s, "");
    s.local(&["claude"], &[]);
    s.fake("claude", "echo bad > side-effect; echo findings");
    let v = result(&s, &["question"], 2);
    assert_eq!(v["read_only_violation"], true);
    assert_eq!(v["members"][0]["status"], "violation");
    assert_eq!(v["synthesis"]["status"], "skipped");
    assert_eq!(s.log().lines().count(), 1);
    artifacts(&v);
    s.fake(
        "claude",
        r#"case "$(cat)" in Synthesize*) echo changed >> side-effect ;; esac; echo OK"#,
    );
    let v = result(&s, &["question"], 2);
    assert_eq!(v["members"][0]["status"], "ok");
    assert_eq!(v["synthesis"]["read_only_violation"], true);
    assert_eq!(v["read_only_violation"], true);
}

#[test]
fn timeout_kills_descendants_and_preserves_the_other_member() {
    let s = panel();
    s.fake(
        "grok",
        r#"(trap '' TERM; sleep 2; echo leaked > "$HOME/leak") & wait"#,
    );
    let v = result(
        &s,
        &[
            "--exclude",
            "codex",
            "--timeout",
            "1",
            "--no-synthesis",
            "question",
        ],
        2,
    );
    let members = v["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert!(members
        .iter()
        .any(|m| m["status"] == "timeout" && m["exit_code"] == 124));
    assert!(members.iter().any(|m| m["status"] == "ok"));
    assert_eq!(s.log().lines().count(), 2);
    artifacts(&v);
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert!(!s.home.join("leak").exists());
}

#[test]
fn review_sends_only_the_committed_diff_to_one_independent_agent() {
    let s = panel();
    repo(&s, "[agents.review]\nlenses = [\"testing\", \"ux\"]\n");
    git(&s.project, &["branch", "baseline"], None);
    write(&s.project, "midas.toml", "[flow]\ntrunk = \"baseline\"\n");
    write(&s.project, "file", "committed change\n");
    git(&s.project, &["add", "file"], None);
    git(&s.project, &["commit", "-qm", "change"], None);
    write(&s.project, "file", "uncommitted change\n");
    s.fake("codex", "cat");
    let out = s
        .midas()
        .env("CLAUDECODE", "1")
        .args(["agent", "review", "--focus", "edge cases", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json(&out);
    assert_eq!(v["review"]["base"], "baseline");
    assert_eq!(v["review"]["head_sha"], git_sha(&s.project));
    assert_eq!(v["review"]["dirty"], true);
    assert!(String::from_utf8_lossy(&out.stderr).contains("dirty worktree"));
    assert_eq!(v["members"].as_array().unwrap().len(), 1);
    let answer = v["members"][0]["output"].as_str().unwrap();
    for part in ["+committed change", "edge cases", "testing", "ux"] {
        assert!(answer.contains(part), "{answer}");
    }
    assert!(!answer.contains("uncommitted change"));
    assert!(v["synthesis"].is_null());
    artifacts(&v);
    assert_eq!(s.log().lines().count(), 1);
    assert!(s.log().contains("codex exec -s read-only"));
    s.midas()
        .args(["agent", "review", "--base", "HEAD~1", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("HEAD~1...HEAD"));
    s.midas()
        .args(["agent", "review", "--base", "missing-ref"])
        .assert()
        .code(2);
    assert_eq!(s.log().lines().count(), 1);
}

#[test]
fn project_skills_cannot_shadow_builtins_without_base_permission() {
    let s = panel();
    let allow = "[agents.review]\nallow_skill_overrides = [\"code-review\"]\n";
    repo(&s, "");
    let body = "+++\nlenses = [\"custom\"]\n+++\nProject instructions";
    write(&s.project, ".midas/skills/code-review/SKILL.md", body);
    write(&s.project, ".midas/skills/custom/SKILL.md", body);
    write(
        &s.project,
        "midas.toml",
        &format!("[flow]\ntrunk = \"main\"\n{allow}"),
    );
    let args = ["--skill", "code-review", "--dry-run"];
    let v = result(&s, &args, 0);
    assert_eq!(v["skill"], "builtin/code-review");
    s.midas()
        .args(["agent", "council"])
        .args(args)
        .assert()
        .success()
        .stderr(predicate::str::contains("ignoring project override"));
    let custom = result(&s, &["--skill", "custom", "--dry-run"], 0);
    assert_eq!(custom["members"][0]["lenses"][0], "custom");
    git(&s.project, &["add", "midas.toml"], None);
    git(&s.project, &["commit", "-qm", "allow override"], None);
    let v = result(&s, &args, 0);
    assert_eq!(v["members"][0]["lenses"][0], "custom");
    assert!(s.log().is_empty());
}

#[test]
fn no_permission_escape_nested_launch_or_in_tree_artifacts() {
    let s = panel();
    for sub in ["council", "review"] {
        s.midas()
            .args(["agent", sub, "--permission", "full", "--yes"])
            .assert()
            .failure();
        s.midas()
            .env("AI_ROUTER_DEPTH", "1")
            .args(["agent", sub])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("nested"));
        s.midas()
            .env("MIDAS_AGENT_DEPTH", "3")
            .args(["agent", sub, "--allow-nested"])
            .assert()
            .code(2);
    }
    let alias = s.home.join("alias");
    std::os::unix::fs::symlink(&s.project, &alias).unwrap();
    s.midas()
        .env("XDG_STATE_HOME", alias)
        .args(["agent", "council", "question"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("outside the work tree"));
    assert!(!s.project.join("midas").exists());
    assert!(s.log().is_empty());
}

#[test]
fn human_output_shows_the_saved_path_and_nested_second_opinion_excludes_the_parent() {
    let s = panel();
    let out = s
        .midas()
        .env("MIDAS_AGENT_DEPTH", "1")
        .env("MIDAS_AGENT_PARENT", "codex")
        .env("CLAUDECODE", "1")
        .args([
            "agent",
            "council",
            "--allow-nested",
            "--second-opinion",
            "--exclude",
            "grok",
            "question",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("excluded agy: not eligible for read-only runs"));
    assert!(text.contains("claude · synthesis · ok"));
    let path = text
        .lines()
        .last()
        .unwrap()
        .strip_prefix("Saved to ")
        .unwrap();
    assert!(Path::new(path).join("manifest.json").is_file());
    assert_eq!(s.log().matches("claude -p").count(), 2);
    assert!(!s.log().contains("codex"));
}

#[test]
fn staged_changes_behind_an_already_dirty_file_are_violations() {
    let s = panel();
    repo(&s, "");
    write(&s.project, "file", "initial index");
    git(&s.project, &["add", "file"], None);
    write(&s.project, "file", "dirty\n");
    s.local(&["claude"], &[]);
    s.fake(
        "claude",
        "echo new > file; git add file; echo dirty > file; echo done",
    );
    let v = result(&s, &["question"], 2);
    assert_eq!(v["members"][0]["read_only_violation"], true);
    assert_eq!(v["synthesis"]["status"], "skipped");
}

#[test]
fn non_git_mutations_and_empty_reports_fail_closed() {
    let s = panel();
    s.local(&["claude"], &[]);
    s.fake("claude", "echo change > side-effect; echo findings");
    let v = result(&s, &["question"], 2);
    assert_eq!(v["read_only_violation"], true);
    s.fake("claude", "echo diagnostic >&2; exit 0");
    let v = result(&s, &["question"], 2);
    assert_eq!(v["members"][0]["status"], "empty");
    assert_eq!(v["synthesis"]["status"], "skipped");
    assert_eq!(s.log().lines().count(), 2);
}

#[test]
fn yes_cannot_escalate_a_nested_launch() {
    let s = panel();
    repo(&s, "[agents.permissions]\nmax = \"full\"\n");
    for (parent, requested) in [
        ("full", "full"),
        ("workspace-write", "full"),
        ("read-only", "workspace-write"),
        ("unknown", "workspace-write"),
    ] {
        s.midas()
            .env("MIDAS_AGENT_DEPTH", "1")
            .env("MIDAS_AGENT_PERMISSION", parent)
            .args([
                "agent",
                "run",
                "--allow-nested",
                "--yes",
                "--permission",
                requested,
                "-p",
                "test",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("nested launch"));
    }
    assert!(s.log().is_empty());
}

#[test]
fn normal_exit_cleans_up_background_processes() {
    let s = panel();
    s.local(&["claude"], &[]);
    s.fake("claude", r#"(sleep 0.4; touch "$HOME/leak") & echo answer"#);
    result(&s, &["--no-synthesis", "test"], 0);
    std::thread::sleep(std::time::Duration::from_millis(550));
    assert!(!s.home.join("leak").exists());
}

#[test]
fn dry_run_has_no_state_requirement_and_failures_show_the_last_diagnostic() {
    let s = panel();
    s.local(&["claude"], &[]);
    let out = s
        .midas()
        .env_remove("HOME")
        .args(["agent", "council", "--dry-run", "--json", "question"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(json(&out)["artifact_dir"].is_null());
    s.fake("claude", "echo earlier >&2; echo reason >&2; exit 4");
    s.midas()
        .args(["agent", "council", "question"])
        .assert()
        .code(2)
        .stdout(predicate::str::contains("reason"));
}

#[test]
fn retention_only_removes_completed_old_runs() {
    let s = panel();
    let parent = s.home.join(".local/state/midas/councils");
    for name in ["1-42-council", "1-42-review", "other", "1-42-job"] {
        write(&parent, &format!("{name}/manifest.json"), "{}");
    }
    write(&parent, "1-13-review/prompt.md", "active");
    std::os::unix::fs::symlink(parent.join("other"), parent.join("1-44-review")).unwrap();
    result(&s, &["--dry-run", "question"], 0);
    assert!(parent.join("1-42-review").exists());
    artifacts(&result(&s, &["question"], 0));
    for name in ["1-42-council", "1-42-review"] {
        assert!(!parent.join(name).exists());
    }
    for name in ["other", "1-42-job", "1-13-review", "1-44-review"] {
        assert!(parent.join(name).exists());
    }
}

#[test]
fn member_artifact_error_still_saves_manifest_and_checks_shared_tree() {
    let s = panel();
    repo(&s, "");
    s.fake("grok",r#"cdpath=$(echo "$HOME"/.local/state/midas/councils/*/grok); mkdir "$cdpath/output.md"; sleep 0.35; echo changed > .env; echo report"#);
    git(
        &s.project,
        &[
            "config",
            "core.excludesFile",
            s.home.join("ignore").to_str().unwrap(),
        ],
        None,
    );
    write(&s.home, "ignore", ".env\n");
    let v = result(&s, &["question"], 2);
    artifacts(&v);
    let members = v["members"].as_array().unwrap();
    assert!(members.iter().any(
        |m| m["status"] == "error" && m["stderr_tail"].as_str().unwrap().contains("artifacts")
    ));
    assert!(members.iter().any(|m| m["status"] == "ok"));
    assert_eq!(v["read_only_violation"], true);
    assert_eq!(v["synthesis"]["status"], "skipped");
}

#[test]
fn outside_git_walk_has_a_limit() {
    let s = panel();
    for i in 0..4097 {
        write(&s.project, &i.to_string(), "");
    }
    s.midas()
        .args(["agent", "council", "question"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("4096 entries"));
    assert!(s.log().is_empty());
}

#[test]
fn review_refuses_missing_empty_unrelated_and_oversized_ranges() {
    let s = panel();
    s.midas().args(["agent", "review"]).assert().code(3);
    repo(&s, "");
    s.midas()
        .args(["agent", "review"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("no changes"));
    git(&s.project, &["checkout", "-q", "--orphan", "new"], None);
    git(&s.project, &["commit", "-qm", "other"], None);
    s.midas()
        .args(["agent", "review", "--base", "main"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("merge base"));
    write(&s.project, "big", &"a".repeat(1024 * 1024));
    git(&s.project, &["add", "big"], None);
    git(&s.project, &["commit", "-qm", "large"], None);
    s.midas()
        .args(["agent", "review", "--base", "HEAD~1"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("diff exceeds"));
    assert!(s.log().is_empty());
}

#[test]
fn skill_header_and_project_boundary_are_strict() {
    let s = panel();
    let file = ".midas/skills/custom/SKILL.md";
    let args = ["agent", "council", "--skill", "custom", "--dry-run"];
    for body in [
        "missing header",
        "+++\nlenses=['arch']\nunknown=true\n+++\ntext",
    ] {
        write(&s.project, file, body);
        s.midas().args(args).assert().code(3);
    }
    fs::remove_file(s.project.join(file)).unwrap();
    write(&s.home, "outside", "+++\nlenses=['arch']\n+++\ntext");
    std::os::unix::fs::symlink(s.home.join("outside"), s.project.join(file)).unwrap();
    s.midas()
        .args(args)
        .assert()
        .code(3)
        .stderr(predicate::str::contains("inside the project"));
}

#[test]
fn interrupt_stops_all_members_and_skips_synthesis() {
    let s = panel();
    for name in ["grok", "claude", "codex"] {
        s.fake(
            name,
            r#"(sleep 1; touch "$HOME/leak") & touch "$HOME/$MIDAS_AGENT_PARENT"; wait"#,
        );
    }
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin!("midas"))
        .env_clear()
        .env("HOME", &s.home)
        .env(
            "PATH",
            format!("{}:{}", s.bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("GIT_CEILING_DIRECTORIES", s._keep.path())
        .current_dir(&s.project)
        .args([
            "--root",
            s.project.to_str().unwrap(),
            "agent",
            "council",
            "--timeout",
            "5",
            "--json",
            "question",
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    for _ in 0..250 {
        if ["grok", "codex", "claude"]
            .iter()
            .all(|n| s.home.join(n).exists())
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130));
    let v = json(&out);
    artifacts(&v);
    assert!(v["members"]
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["status"] == "interrupted"));
    assert_eq!(v["synthesis"]["status"], "skipped");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(!s.home.join("leak").exists());
}
