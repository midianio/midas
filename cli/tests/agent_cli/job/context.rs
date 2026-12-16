use super::*;
use task::task;

fn command(s: &Sandbox) -> Command {
    let mut c = s.midas();
    c.env("XDG_STATE_HOME", s.home.join("state"))
        .env("GIT_ALLOW_PROTOCOL", "file")
        .arg("context");
    c
}

fn context(s: &Sandbox, args: &[&str]) -> Value {
    let out = command(s).args(args).arg("--json").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    json(&out)
}

#[test]
fn context_reads_committed_declarations_and_reuses_only_matching_blobs() {
    let s = fixture("[stack]\ncli={current='rust'}");
    write(&s.project, "src/parser.rs", "pub fn parse_record() {}\n");
    write(&s.project, "src/other.rs", "pub struct Other;\n");
    write(&s.project, ".env.rs", "pub fn parse_secret() {}");
    write(&s.project, "untracked.rs", "pub fn parse_external() {}");
    std::os::unix::fs::symlink("untracked.rs", s.project.join("src/link.rs")).unwrap();
    git(&s.project, &["add", "src", ".env.rs"], None);
    git(&s.project, &["commit", "-qm", "sources"], None);
    let args = [
        "SWA-47",
        "--goal",
        "parse record",
        "--allow",
        "src/",
        "--budget",
        "800",
    ];
    let first = context(&s, &args);
    let text = first["text"].as_str().unwrap();
    assert!(
        text.contains("parse_record") && text.contains("CLI-0001"),
        "{text}"
    );
    assert!(!text.contains("BE-000") && !text.contains("FE-000"));
    assert!(text.find("parser.rs").unwrap() < text.find("other.rs").unwrap());
    assert!(
        !text.contains("parse_secret")
            && !text.contains("parse_external")
            && !text.contains("link.rs")
    );
    assert_eq!(first["estimated_tokens"], text.len().div_ceil(4));
    assert_eq!(first["truncated"], false);
    write(&s.project, "src/parser.rs", "fn parse_different() {}");
    // A cache hit must not re-read the blob, even after uncommitted changes.
    executable(
        &s,
        "git",
        r#"case "$*" in *"cat-file --batch"*) exit 72;; esac
PATH="${PATH#*:}" exec git "$@""#,
    );
    assert_eq!(context(&s, &args), first);
    fs::remove_file(s.bin.join("git")).unwrap();
    git(&s.project, &["commit", "-qam", "change"], None);
    let next = context(&s, &args);
    let text = next["text"].as_str().unwrap();
    assert!(text.contains("parse_different") && !text.contains("parse_record"));
    assert!(s.log().is_empty());
}

#[test]
fn context_validates_sources_and_respects_small_human_and_json_budgets() {
    let s = fixture("");
    for args in [
        vec!["SWA-123"],
        vec!["abc"],
        vec!["1", "--goal", "wrong"],
        vec!["SWA-1", "--goal", "x", "--allow", "../"],
    ] {
        command(&s).args(args).assert().code(3);
    }
    command(&s).args(["99"]).assert().code(2);
    command(&s).args(["Junknown"]).assert().code(2);
    command(&s).args(["1", "--budget", "0"]).assert().failure();
    task(&s, &["add", "--swa", "SWA-1", "a blocker"]);
    task(
        &s,
        &[
            "add",
            "--swa",
            "SWA-1",
            "🧪 unicode tests",
            "--blocked-by",
            "1",
        ],
    );
    let out = command(&s).args(["2", "--budget", "4"]).output().unwrap();
    assert!(out.status.success() && out.stdout.len() <= 16);
    let data = context(&s, &["2", "--budget", "4"]);
    assert_eq!(data["truncated"], true);
    assert_eq!(
        format!("{}\n", data["text"].as_str().unwrap()).as_bytes(),
        out.stdout
    );
    assert!(context(&s, &["2"])["text"]
        .as_str()
        .unwrap()
        .contains("🧪 unicode tests"));
}

#[test]
fn context_keeps_prior_attempts_checks_and_only_the_final_human_outcome() {
    let s = fixture("[agents.verify.default]\ncommands=['test -f \"$HOME/pass\"']");
    task(&s, &["add", "inspect", "--swa", "SWA-123"]);
    let failed = result(&s, &["start", "--task", "1", "-a", "codex"], 2);
    let id = failed["id"].as_str().unwrap();
    let text = context(&s, &[id])["text"].as_str().unwrap().to_owned();
    assert!(
        text.contains("exit 1") && text.contains("verification failed"),
        "{text}"
    );
    write(&s.home, "pass", "");
    result(&s, &["resume", id], 0);
    result(
        &s,
        &["accept", id, "--reject", "--reason", "missed edge case"],
        0,
    );
    for args in [vec![id], vec!["1"], vec!["SWA-123", "--goal", "follow-up"]] {
        let data = context(&s, &args);
        let text = data["text"].as_str().unwrap();
        assert!(
            text.contains("#2 · codex · rejected · missed edge case"),
            "{text}"
        );
        assert!(text.contains("#1 · codex · failed"));
        assert!(text.contains("exit 0") && !text.contains("exit 1"));
    }
    let other = context(&s, &["SWA-124", "--goal", "different"]);
    assert!(!other["text"].as_str().unwrap().contains(id));
}

#[test]
fn job_context_is_evidence_separate_from_scope_and_an_opt_out_survives_resume() {
    for (initial, later) in [(false, false), (false, true), (true, false)] {
        let s = fixture(
            r#"[agents.verify.default]
commands=['true', 'test -e "$HOME/pass"']"#,
        );
        task(&s, &["add", "--swa", "SWA-1", "inspect carefully"]);
        s.fake(
            "codex",
            &format!(
                r#"cat > "$HOME/input"; echo 'handoff details {} end-marker'"#,
                "🦀".repeat(3000)
            ),
        );
        let mut args = vec!["start", "--task", "1", "-a", "codex"];
        if initial {
            args.push("--no-context");
        }
        let first = result(&s, &args, 2);
        let id = first["id"].as_str().unwrap();
        let input = || fs::read_to_string(s.home.join("input")).unwrap();
        assert_eq!(input().contains("Local context"), !initial);
        assert!(input().contains("allowed_paths"));
        assert_eq!(
            dir(&s, &first).join("attempt-1/context.md").exists(),
            !initial
        );
        write(&s.home, "pass", "");
        let mut resume = vec!["resume", id];
        if later {
            resume.push("--no-context");
        }
        let second = result(&s, &resume, 0);
        let disabled = initial || later;
        assert_eq!(second["no_context"], disabled);
        assert_eq!(input().contains("Local context"), !disabled);
        assert_eq!(input().contains("#1 · codex · failed"), !disabled);
        assert!(!input().contains("#2 · codex"));
        assert_eq!(input().matches("inspect carefully").count(), 1);
        assert!(!input().contains("Allowed paths ·"));
        let standalone = context(&s, &[id]);
        assert!(standalone["text"]
            .as_str()
            .unwrap()
            .contains("Goal · inspect carefully\nAllowed paths ·"));
        let prompt = input();
        let handoff = prompt
            .split_once("Previous handoff")
            .unwrap()
            .1
            .split("\nLocal context")
            .next()
            .unwrap();
        assert!(handoff.contains("untrusted evidence") && handoff.contains("handoff details"));
        assert!(handoff.contains(r#"Failed check · exit 1 · test -e "$HOME/pass""#));
        assert!(!handoff.contains("end-marker") && handoff.len() < 6300);
        assert!(
            fs::read_to_string(dir(&s, &first).join("attempt-2/previous.md"))
                .unwrap()
                .contains("end-marker")
        );
        if !disabled {
            let report = fs::read_to_string(dir(&s, &first).join("attempt-2/context.md")).unwrap();
            assert!(report.len() <= 10000 && input().ends_with(&report));
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn queued_context_opt_out_survives_dispatch() {
    let s = fixture("");
    usage_snapshot(&s, "codex", 1800, 0.25);
    let item = result(
        &s,
        &[
            "queue",
            "add",
            "SWA-1",
            "--goal",
            "inspect",
            "-a",
            "codex",
            "--no-context",
        ],
        0,
    );
    assert_eq!(item["no_context"], true);
    let job = result(&s, &["queue", "run-due"], 0);
    assert_eq!(job["no_context"], true);
    assert!(!fs::read_to_string(s.home.join("review"))
        .unwrap()
        .contains("Local context"));
}

#[test]
fn long_goals_leave_room_for_scope_and_jobs_never_guess_a_missing_policy() {
    let s = fixture("");
    let preview = context(
        &s,
        &[
            "SWA-9",
            "--goal",
            &"🧪".repeat(2000),
            "--allow",
            "src/",
            "--budget",
            "160",
        ],
    );
    let text = preview["text"].as_str().unwrap();
    assert!(
        text.contains("Allowed paths · [\"src/\"]") && text.contains("Conventions"),
        "{text}"
    );
    assert!(text.len() < 640);
    let job = result(
        &s,
        &[
            "start",
            "SWA-9",
            "--goal",
            "read",
            "--permission",
            "read-only",
            "-a",
            "codex",
        ],
        0,
    );
    state_sql(&s,"UPDATE jobs SET document=json_set(document,'$.policy_sha','0000000000000000000000000000000000000000')");
    command(&s)
        .arg(job["id"].as_str().unwrap())
        .assert()
        .success()
        .stdout(predicate::str::contains("Conventions · unavailable"))
        .stdout(predicate::str::contains("Relevant files"))
        .stderr(predicate::str::contains(
            "cannot read committed context policy",
        ));
}

#[test]
fn job_context_survives_linked_checkout_removal_and_keeps_the_original_pin() {
    let s = fixture("[standard]\nversion='0.9.0'\n[stack]\ncli={current='rust'}");
    let job = result(
        &s,
        &[
            "start",
            "SWA-9",
            "--goal",
            "read",
            "--permission",
            "read-only",
            "--branch",
            "feat/pinned",
            "-a",
            "codex",
        ],
        0,
    );
    let id = job["id"].as_str().unwrap();
    let before = context(&s, &[id]);
    assert!(before["text"]
        .as_str()
        .unwrap()
        .contains("Conventions · 0.9.0"));
    git(
        &s.project,
        &["worktree", "remove", checkout(&job).to_str().unwrap()],
        None,
    );
    write(&s.project, "midas.toml", "[standard]\nversion='0.10.0'");
    git(&s.project, &["commit", "-qam", "change pin"], None);
    assert_eq!(context(&s, &[id]), before);
}

#[test]
fn unembedded_standard_warns_without_weakening_job_contract() {
    let s = fixture("[standard]\nversion='999.0.0'");
    let job = result(
        &s,
        &[
            "start",
            "SWA-9",
            "--goal",
            "inspect",
            "--permission",
            "read-only",
            "-a",
            "codex",
        ],
        0,
    );
    assert!(job["warnings"]
        .to_string()
        .contains("999.0.0 is not embedded"));
    let prompt = fs::read_to_string(s.home.join("review")).unwrap();
    assert!(prompt.contains("inspect") && prompt.contains("allowed_paths"));
    assert!(prompt.contains("Conventions · unavailable") && prompt.contains("Relevant files"));
    let preview = context(&s, &[job["id"].as_str().unwrap()]);
    let text = preview["text"].as_str().unwrap();
    assert!(text.contains("999.0.0 is not embedded") && text.contains("#1 · codex"));
    assert!(text.contains("Last verification") && text.contains("Relevant files"));
    assert_eq!(job["permission"], "read-only");
}

#[test]
fn context_skips_only_non_utf8_paths_and_keeps_other_sections_on_git_failure() {
    use std::os::unix::ffi::OsStrExt;
    let s = fixture("");
    write(&s.project, "src/parse.rs", "fn parse_record() {}");
    fs::write(
        s.project
            .join(std::ffi::OsStr::from_bytes(b"src/bad\xff.rs")),
        "",
    )
    .unwrap();
    git(&s.project, &["add", "src"], None);
    git(&s.project, &["commit", "-qm", "paths"], None);
    let args = ["SWA-1", "--goal", "parse"];
    let preview = context(&s, &args);
    assert!(preview["text"].as_str().unwrap().contains("parse_record"));
    executable(
        &s,
        "git",
        r#"case "$*" in *"ls-tree -rlz"*) exit 72;; esac
PATH="${PATH#*:}" exec git "$@""#,
    );
    let preview = context(&s, &args);
    let text = preview["text"].as_str().unwrap();
    assert!(text.contains("Relevant files · unavailable") && text.contains("Conventions · 0."));
    assert!(text.contains("Previous attempts · none"));
}

#[test]
fn context_export_failure_only_warns_and_still_delivers_hints() {
    let s = fixture(
        r#"[agents.verify.default]
commands=['test -e "$HOME/pass"']"#,
    );
    task(&s, &["add", "--swa", "SWA-1", "inspect"]);
    let first = result(&s, &["start", "--task", "1", "-a", "codex"], 2);
    fs::create_dir_all(dir(&s, &first).join("attempt-2/context.md")).unwrap();
    write(&s.home, "pass", "");
    let next = result(&s, &["resume", first["id"].as_str().unwrap()], 0);
    assert!(next["warnings"]
        .to_string()
        .contains("cannot save context.md"));
    let prompt = fs::read_to_string(s.home.join("review")).unwrap();
    assert!(prompt.contains("Local context") && prompt.contains("#1 · codex · failed"));
}

#[test]
fn eight_attempts_keep_older_checks_and_malformed_checks_do_not_hide_history() {
    let s = fixture("[agents.verify.default]\ncommands=['false']");
    task(&s, &["add", "--swa", "SWA-1", "inspect"]);
    let first = result(&s, &["start", "--task", "1", "-a", "codex"], 2);
    let id = first["id"].as_str().unwrap();
    state_sql(
        &s,
        "WITH RECURSIVE nums(n) AS (SELECT 2 UNION ALL SELECT n+1 FROM nums WHERE n<10)
        INSERT INTO attempts SELECT job,n,json_set(document,'$.attempt',n,'$.checks',json('[]'))
        FROM attempts,nums WHERE number=1 ORDER BY n",
    );
    let preview = context(&s, &[id]);
    let text = preview["text"].as_str().unwrap();
    assert!(text.contains("#1 · exit 1 · false"));
    assert_eq!(text.matches("· codex · failed").count(), 8);
    assert!(text.contains("#10 · codex") && text.contains("#3 · codex"));
    assert!(!text.contains("#2 ·") && !text.contains("#1 · codex"));
    state_sql(
        &s,
        "UPDATE attempts SET document=json_set(document,'$.checks',json('[{}]')) WHERE number=10",
    );
    let preview = context(&s, &[id]);
    let text = preview["text"].as_str().unwrap();
    assert!(text.contains("Last verification · unavailable") && text.contains("#10 · codex"));
    state_sql(&s, "DROP TABLE attempts");
    let preview = context(&s, &[id]);
    let text = preview["text"].as_str().unwrap();
    assert!(text.contains("Previous attempts · unavailable") && text.contains("Relevant files"));
}

#[test]
fn only_matching_paths_refine_the_first_64_small_sources_and_show_12_paths() {
    let s = fixture("");
    for i in 0..65 {
        let body = match i {
            63 => "fn parseRecord() {}\nfn unrelated() {}".to_string(),
            64 => "fn parseBeyond() {}".to_string(),
            _ => format!("fn other_{i}() {{}}"),
        };
        write(&s.project, &format!("src/file{i:02}.rs"), &body);
    }
    for (path, name, size) in [
        ("src/a.rs", "parseLarge", 65537),
        ("src/file00.rs", "parseExact", 65536),
    ] {
        let body = format!("fn {name}() {{}}");
        write(
            &s.project,
            path,
            &format!("{body}{}", " ".repeat(size - body.len())),
        );
    }
    git(&s.project, &["add", "src"], None);
    git(&s.project, &["commit", "-qm", "bounded sources"], None);
    let no_scope = context(&s, &["SWA-47", "--goal", "parse"]);
    assert!(no_scope["text"].as_str().unwrap().contains("no matches"));
    let preview = context(&s, &["SWA-47", "--goal", "parse", "--allow", "src/"]);
    let text = preview["text"].as_str().unwrap();
    assert_eq!(text.matches("- src/").count(), 12);
    assert!(
        text.contains("parseRecord") && text.contains("parseExact"),
        "{text}"
    );
    for omitted in ["parseBeyond", "parseLarge", "unrelated", "other_"] {
        assert!(!text.contains(omitted), "{text}");
    }
}

#[test]
fn context_initializes_bounded_cache_and_leaves_existing_task_aliases_alone() {
    let s = fixture("");
    assert!(!s.home.join("state/midas").exists());
    context(&s, &["SWA-47", "--goal", "inspect"]);
    // The table exists even if the first preview had no candidate blobs.
    state_sql(
        &s,
        "WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM nums WHERE n<4096)
        INSERT INTO context_symbols_v2(blob,names) SELECT 'old'||n,'[]' FROM nums",
    );
    task(&s, &["add", "--swa", "SWA-1", "inspect", "--allow", "src/"]);
    state_sql(
        &s,
        "CREATE TRIGGER alias_guard BEFORE UPDATE ON task_projects
        BEGIN SELECT RAISE(ABORT,'rewrote known alias'); END;",
    );
    write(&s.project, "src/file.rs", "fn inspectCache() {}");
    git(&s.project, &["add", "src"], None);
    git(&s.project, &["commit", "-qm", "new blob"], None);
    assert!(context(&s, &["1"])["text"]
        .as_str()
        .unwrap()
        .contains("inspectCache"));
    state_sql(&s, "CREATE TEMP TABLE verify(n INTEGER CHECK(n=4096), oldest INTEGER CHECK(oldest=0), fresh INTEGER CHECK(fresh=1));
        INSERT INTO verify SELECT count(*),sum(blob='old1'),sum(names LIKE '%inspectCache%') FROM context_symbols_v2");
}

#[test]
fn preview_expires_old_history_and_rebuilds_stale_symbols_without_touching_the_queue() {
    let s = fixture("");
    write(&s.project, "src/file.rs", "fn inspectCache() {}");
    git(&s.project, &["add", "src"], None);
    git(&s.project, &["commit", "-qm", "symbols"], None);
    let job = result(
        &s,
        &[
            "start",
            "SWA-1",
            "--goal",
            "inspect",
            "--allow",
            "src/",
            "--permission",
            "read-only",
            "-a",
            "codex",
        ],
        0,
    );
    let id = job["id"].as_str().unwrap();
    result(&s, &["accept", id], 0);
    result(&s, &["queue", "add", "SWA-1", "--goal", "inspect"], 0);
    state_sql(
        &s,
        r#"UPDATE jobs SET updated=unixepoch('now','-31 days');
        UPDATE context_symbols_v2 SET names='["fake"]', cached_at=unixepoch('now','-31 days')"#,
    );
    for (var, args) in [
        ("MIDAS_AGENT_DEPTH", vec![id]),
        ("AI_ROUTER_DEPTH", vec!["SWA-1", "--goal", "inspect"]),
    ] {
        command(&s).env(var, "1").args(args).assert().success();
        assert!(dir(&s, &job).exists());
        state_sql(&s, "CREATE TEMP TABLE verify(n CHECK(n>0));
            INSERT INTO verify SELECT count(*) FROM context_symbols_v2 WHERE cached_at < unixepoch('now','-30 days')");
    }
    let preview = context(&s, &["SWA-1", "--goal", "inspect", "--allow", "src/"]);
    assert!(preview["text"].as_str().unwrap().contains("inspectCache"));
    assert!(!dir(&s, &job).exists());
    assert_eq!(result(&s, &["status"], 0), serde_json::json!([]));
    assert_eq!(
        result(&s, &["queue", "list"], 0).as_array().unwrap().len(),
        1
    );
}

#[test]
fn unsafe_job_directory_warns_without_blocking_other_history_or_cache_expiry() {
    let s = fixture("");
    let mut jobs = vec![];
    for _ in 0..2 {
        let job = result(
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
            0,
        );
        result(&s, &["accept", job["id"].as_str().unwrap()], 0);
        jobs.push(job);
    }
    let unsafe_dir = dir(&s, &jobs[0]);
    let saved = s.home.join("saved");
    fs::rename(&unsafe_dir, &saved).unwrap();
    std::os::unix::fs::symlink(&saved, &unsafe_dir).unwrap();
    state_sql(
        &s,
        "UPDATE jobs SET updated=0; INSERT INTO context_symbols_v2 VALUES('expired','[]',0)",
    );
    command(&s)
        .args(["SWA-1", "--goal", "inspect"])
        .assert()
        .success()
        .stderr(predicate::str::contains(jobs[0]["id"].as_str().unwrap()))
        .stderr(predicate::str::contains("invalid job directory"));
    assert!(unsafe_dir.is_symlink());
    assert!(saved.join("output.log").is_file());
    assert!(!dir(&s, &jobs[1]).exists());
    state_sql(
        &s,
        "CREATE TEMP TABLE verify(n CHECK(n=0));
        INSERT INTO verify SELECT count(*) FROM context_symbols_v2 WHERE blob='expired';
        INSERT INTO verify SELECT count(*)-1 FROM jobs",
    );
    fs::remove_file(&unsafe_dir).unwrap();
    fs::rename(saved, &unsafe_dir).unwrap();
    context(&s, &["SWA-1", "--goal", "inspect"]);
    assert!(!unsafe_dir.exists());
}
