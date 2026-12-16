use super::*;
use serde_json::json;

fn command(s: &Sandbox) -> Command {
    let mut c = s.midas();
    c.env("XDG_STATE_HOME", s.home.join("state"))
        .env("GIT_ALLOW_PROTOCOL", "file");
    c
}

fn stats(s: &Sandbox, by: &str) -> Value {
    let out = command(s)
        .args(["stats", "--json", "--by", by])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    super::json(&out)
}

#[test]
fn empty_stats_are_read_only_and_reject_duplicate_or_unknown_dimensions() {
    let s = fixture("");
    assert_eq!(
        stats(&s, "agent,category"),
        json!({"project":s.project,"by":["agent","category"],"groups":[]})
    );
    command(&s)
        .arg("stats")
        .assert()
        .success()
        .stdout(predicate::str::contains("No finished jobs"));
    command(&s)
        .args(["stats", "--by", "category,category"])
        .assert()
        .code(3);
    command(&s)
        .args(["stats", "--by", "model"])
        .assert()
        .failure();
    assert!(!s.home.join("state/midas").exists());
    assert!(s.log().is_empty());
}

#[test]
fn stats_charge_retries_and_review_once_to_the_accepted_result() {
    let s=fixture("[agents.verify.default]\ncommands=['test -f \"$HOME/pass\"']\n[agents.review]\nrequired=true");
    s.fake("claude",r#"echo '{"result":"hello","usage":{"input_tokens":10,"output_tokens":2,"cache_read_input_tokens":3}}'"#);
    s.fake("codex",r#"echo '{"type":"item.completed","item":{"type":"agent_message","text":"MIDAS_REVIEW: PASS"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":20,"output_tokens":5}}'"#);
    let first = result(
        &s,
        &[
            "start",
            "SWA-31",
            "--goal",
            "refactor parser",
            "--permission",
            "read-only",
            "-a",
            "claude",
        ],
        2,
    );
    let id = first["id"].as_str().unwrap();
    assert_eq!(first["category"], "deep_code");
    write(&s.home, "pass", "");
    let last = result(&s, &["resume", id], 0);
    let pending = stats(&s, "agent");
    assert_eq!(pending["groups"][0]["accepted"], 0);
    assert!(pending["groups"][0]["ms_per_accepted"].is_null());
    result(&s, &["accept", id], 0);
    let report = stats(&s, "agent,category");
    let group = &report["groups"][0];
    assert_eq!(group["agent"], "claude");
    assert_eq!(group["category"], "deep_code");
    assert_eq!(group["accepted"], 1);
    assert_eq!(group["jobs"], 1);
    assert_eq!(group["test_failures"], 1);
    assert_eq!(group["scope_drift"], 0);
    assert_eq!(group["tokens_per_accepted"], 49.0);
    assert_eq!(
        group["ms_per_accepted"].as_f64().unwrap(),
        first["duration_ms"].as_f64().unwrap() + last["duration_ms"].as_f64().unwrap()
    );
    assert_eq!(report["groups"].as_array().unwrap().len(), 1);
    command(&s)
        .args(["stats", "--by", "category,agent"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "deep_code · claude · jobs 1 · accepted 1",
        ));
}

#[test]
fn stats_group_legacy_jobs_failures_and_unknown_tokens_without_inference() {
    let s = fixture(VERIFY);
    s.fake("claude", "touch outside");
    let drift = start(&s, 2);
    assert_eq!(drift["scope_drift"], json!(["outside"]));
    for (goal, reject) in [("implement a parser", false), ("redesign UI", true)] {
        let job = result(
            &s,
            &[
                "start",
                "SWA-4",
                "--goal",
                goal,
                "--permission",
                "read-only",
                "--verify",
                "custom",
                "-a",
                "codex",
            ],
            0,
        );
        let mut args = vec!["accept", job["id"].as_str().unwrap()];
        if reject {
            args.extend(["--reject", "--reason", "missed requirement"]);
        }
        result(&s, &args, 0);
    }
    state_sql(
        &s,
        "UPDATE jobs SET document=json_remove(document,'$.category')",
    );
    let categories = stats(&s, "category");
    let groups = categories["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["category"], "deep_code");
    assert!(groups[0].get("agent").is_none());
    assert_eq!(groups[0]["jobs"], 2);
    assert_eq!(groups[0]["scope_drift"], 1);
    assert_eq!(groups[0]["accepted"], 1);
    assert_eq!(groups[0]["metered_accepted"], 0);
    assert!(groups[0]["tokens_per_accepted"].is_null());
    assert_eq!(groups[1]["rejected"], 1);
    assert!(groups[1]["ms_per_accepted"].is_null());
    let agents = stats(&s, "agent");
    assert_eq!(agents["groups"][1]["jobs"], 2);
    assert_eq!(
        stats(&s, "agent,category")["groups"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

fn explain(s: &Sandbox, goal: &str) -> Value {
    let out = command(s)
        .args([
            "agent",
            "explain",
            "-p",
            goal,
            "--strategy",
            "quality",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    super::json(&out)
}

#[test]
fn learning_is_shared_by_linked_worktrees_but_never_an_independent_repo() {
    let mut s = fixture("");
    let goal = "refactor parser";
    s.fake("claude", "echo done");
    assert_eq!(explain(&s, goal)["selected"], "claude");
    assert!(!s.home.join("state/midas").exists());
    let start = || {
        result(
            &s,
            &[
                "start",
                "SWA-31",
                "--goal",
                goal,
                "--permission",
                "read-only",
            ],
            0,
        )
    };
    for n in 0..10 {
        let job = start();
        assert_eq!(job["agent"], "claude");
        if n == 9 {
            let small = explain(&s, goal);
            assert_eq!(small["ranking"][0]["affinity"]["samples"], 9);
            let fit = &small["ranking"][0]["affinity"];
            assert_eq!(fit["effective"], fit["prior"]);
            assert!(fit["weight"].as_f64().unwrap() > 0.1);
        }
        let id = job["id"].as_str().unwrap();
        if n == 0 {
            result(&s, &["accept", id], 0);
        } else {
            result(&s, &["accept", id, "--reject", "--reason", "missed it"], 0);
        }
    }
    // Legacy jobs without a recorded category count in the same sample.
    state_sql(
        &s,
        "UPDATE jobs SET document=json_remove(document,'$.category') WHERE rowid=1",
    );
    assert_eq!(explain(&s, goal)["selected"], "claude");
    for _ in 0..5 {
        let job = result(
            &s,
            &[
                "start",
                "SWA-31",
                "--goal",
                goal,
                "--permission",
                "read-only",
                "-a",
                "codex",
            ],
            0,
        );
        result(&s, &["accept", job["id"].as_str().unwrap()], 0);
    }
    let learned = explain(&s, goal);
    assert_eq!(learned["selected"], "codex", "{learned}");
    let fit = &learned["ranking"][1]["affinity"];
    assert_eq!(fit["samples"], 10);
    assert_eq!(fit["observed"], 0.1);
    assert_eq!(fit["weight"], 0.125);
    assert_eq!(fit["pooled"], 0.4);
    assert_eq!(
        fit["prior"],
        learned["classification"]["affinities"]["claude"]
    );
    assert!(fit["effective"].as_f64().unwrap() < fit["prior"].as_f64().unwrap());
    assert_eq!(
        explain(&s, "redesign UI")["ranking"][0]["affinity"]["samples"],
        0
    );
    command(&s)
        .args(["agent", "explain", "-p", goal])
        .assert()
        .success()
        .stdout(predicate::str::contains("observed 10.0% (10 decisions)"));
    assert_eq!(s.log().lines().count(), 15);
    assert_eq!(start()["agent"], "codex");
    command(&s)
        .args(["agent", "run", "-p", goal, "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"agent\": \"codex\""));

    assert_eq!(learned["outcome_project"], json!(s.project));
    let primary = s.project.clone();
    let linked = s.home.join("linked");
    git(
        &primary,
        &[
            "worktree",
            "add",
            "-qb",
            "feat/linked",
            linked.to_str().unwrap(),
        ],
        None,
    );
    s.project = linked;
    assert_eq!(explain(&s, goal)["selected"], "codex");
    assert_eq!(stats(&s, "category")["project"], json!(primary));
    assert_eq!(stats(&s, "category")["groups"][0]["rejected"], 9);
    let other = s.home.join("other");
    git(
        &primary,
        &["clone", "--local", "-q", ".", other.to_str().unwrap()],
        None,
    );
    s.project = other;
    s.local(&["claude", "codex"], &[]);
    let isolated = explain(&s, goal);
    assert_eq!(isolated["outcome_project"], json!(s.project));
    assert_eq!(isolated["selected"], "claude");
    assert!(isolated["ranking"]
        .as_array()
        .unwrap()
        .iter()
        .all(|score| score["affinity"]["samples"] == 0));
    assert_eq!(stats(&s, "agent")["groups"], json!([]));
    let other_job = result(
        &s,
        &[
            "start",
            "SWA-31",
            "--goal",
            goal,
            "--permission",
            "read-only",
        ],
        0,
    );
    assert_eq!(other_job["agent"], "claude");
    result(&s, &["accept", other_job["id"].as_str().unwrap()], 0);
    s.project = primary;
    assert_eq!(explain(&s, goal)["ranking"], learned["ranking"]);

    // Discarded branches and old decisions remain in stats but leave the pool.
    state_sql(
        &s,
        "UPDATE outcomes SET revision='unknown' WHERE accepted=0;
        UPDATE jobs SET updated=unixepoch('now','-31 days') WHERE rowid=1",
    );
    let recovered = explain(&s, goal);
    assert_eq!(recovered["selected"], "claude");
    assert_eq!(recovered["ranking"][0]["affinity"]["samples"], 0);
    assert_eq!(recovered["ranking"][1]["affinity"]["pooled"], 1.0);
    assert_eq!(stats(&s, "category")["groups"][0]["rejected"], 9);
}

#[test]
fn unreadable_history_warns_and_falls_back_to_static_routing() {
    let s = fixture("");
    write(&s.home, "state/midas/state.sqlite3", "not a database");
    command(&s)
        .args(["agent", "explain", "-p", "refactor parser", "--json"])
        .assert()
        .success()
        .stderr(predicate::str::contains("using static affinities"))
        .stdout(predicate::str::contains("\"selected\": \"claude\""));
    assert_eq!(
        fs::read_to_string(s.home.join("state/midas/state.sqlite3")).unwrap(),
        "not a database"
    );
    command(&s).arg("stats").assert().code(1);
    assert!(s.log().is_empty());
}

#[test]
fn mixed_writers_keep_attempt_faults_separate_and_do_not_train_routing() {
    let s = fixture(
        r#"[agents.verify.default]
commands=['test -e "$HOME/pass"']"#,
    );
    s.fake("claude", "echo done");
    let first = result(
        &s,
        &[
            "start",
            "SWA-31",
            "--goal",
            "refactor parser",
            "--permission",
            "read-only",
            "-a",
            "claude",
        ],
        2,
    );
    let id = first["id"].as_str().unwrap();
    write(&s.home, "pass", "");
    let last = result(&s, &["resume", id, "-a", "codex"], 0);
    result(&s, &["accept", id], 0);
    state_sql(
        &s,
        r#"UPDATE attempts SET document=json_set(document,'$.scope_drift',json('["outside"]')) WHERE number=1"#,
    );
    let report = stats(&s, "agent,category");
    let earlier = &report["groups"][0];
    assert_eq!(earlier["agent"], "claude");
    assert_eq!(earlier["jobs"], 0);
    assert_eq!(earlier["test_failures"], 1);
    assert_eq!(earlier["scope_drift"], 1);
    let final_writer = &report["groups"][1];
    assert_eq!(final_writer["agent"], "codex");
    assert_eq!(final_writer["jobs"], 1);
    assert_eq!(final_writer["accepted"], 1);
    assert_eq!(final_writer["test_failures"], 0);
    assert_eq!(final_writer["scope_drift"], 0);
    assert_eq!(
        final_writer["ms_per_accepted"],
        first["duration_ms"].as_f64().unwrap() + last["duration_ms"].as_f64().unwrap()
    );
    let total = stats(&s, "category");
    assert_eq!(total["groups"][0]["jobs"], 1);
    assert_eq!(total["groups"][0]["test_failures"], 1);
    assert!(explain(&s, "refactor parser")["ranking"]
        .as_array()
        .unwrap()
        .iter()
        .all(|score| score["affinity"]["samples"] == 0));
}

#[cfg(target_os = "linux")]
#[test]
fn backfill_uses_relative_fit_when_both_providers_are_due() {
    let s = fixture("");
    let goal = "refactor parser";
    result(&s, &["queue", "add", "SWA-31", "--goal", goal], 0);
    usage_snapshot(&s, "claude", 1800, 0.25);
    usage_snapshot(&s, "codex", 1800, 0.25);
    assert_eq!(explain(&s, goal)["selected"], "claude");
    state_sql(&s, &format!("WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM nums WHERE n<20)
        INSERT INTO jobs SELECT 'J'||n, unixepoch(), json_object('agent', CASE WHEN n<=10 THEN 'claude' ELSE 'codex' END,
            'status', 'accepted', 'category', 'deep_code', 'repository', '{}', 'project', '') FROM nums;
        INSERT INTO outcomes SELECT id,'sha',rowid>10,'decision' FROM jobs;", s.project.display()));
    assert_eq!(result(&s, &["queue", "run-due"], 0)["agent"], "codex");
}

#[test]
fn legacy_jobs_require_attribution_and_a_known_key_overrides_the_path() {
    let s = fixture("");
    let goal = "refactor parser";
    task::task(&s, &["add", goal, "--swa", "SWA-42"]);
    let job = result(&s, &["start", "--task", "1", "-a", "codex"], 0);
    assert!(job["project_key"].is_string());
    assert_eq!(job["project_key"], job["task"]["project"]);
    result(&s, &["accept", job["id"].as_str().unwrap()], 0);
    let samples = || {
        explain(&s, goal)["ranking"]
            .as_array()
            .unwrap()
            .iter()
            .map(|score| score["affinity"]["samples"].as_u64().unwrap())
            .sum::<u64>()
    };
    state_sql(
        &s,
        "UPDATE jobs SET document=json_remove(document,'$.project_key')",
    );
    assert_eq!(samples(), 1);
    state_sql(
        &s,
        "UPDATE jobs SET document=json_set(document,'$.task.project','different')",
    );
    assert_eq!(samples(), 0);
    assert_eq!(stats(&s, "agent")["groups"], json!([]));
    state_sql(
        &s,
        "UPDATE jobs SET document=json_remove(document,'$.task')",
    );
    assert_eq!(samples(), 1);
    state_sql(
        &s,
        "UPDATE jobs SET document=json_set(document,'$.project','subproject')",
    );
    assert_eq!(samples(), 0);
    state_sql(
        &s,
        "UPDATE jobs SET document=json_remove(document,'$.project','$.repository')",
    );
    assert_eq!(samples(), 0);
    assert_eq!(stats(&s, "agent")["groups"], json!([]));
}

fn standalone_decision(s: &Sandbox) -> Value {
    let job = result(
        s,
        &[
            "start",
            "SWA-1",
            "--goal",
            "refactor parser",
            "--permission",
            "read-only",
            "-a",
            "codex",
        ],
        0,
    );
    result(s, &["accept", job["id"].as_str().unwrap()], 0)
}

fn assert_decisions(s: &Sandbox, count: u64) {
    assert_eq!(stats(s, "agent")["groups"][0]["accepted"], count);
    let ranking = explain(s, "refactor parser");
    let samples: u64 = ranking["ranking"]
        .as_array()
        .unwrap()
        .iter()
        .map(|score| score["affinity"]["samples"].as_u64().unwrap())
        .sum();
    assert_eq!(samples, count);
}

fn siblings(s: &Sandbox, other: &Path) {
    let config = s.project.join("midas.local.toml");
    let mut local = fs::read_to_string(&config).unwrap();
    local.push_str(&format!(
        "\n[jobs]\nsibling_clones=['{}','{}']\n",
        s.project.display(),
        other.display()
    ));
    fs::write(config, local).unwrap();
}

#[test]
fn sibling_job_keys_survive_read_only_grouping_registration_and_recloning() {
    let mut s = fixture("");
    let first = standalone_decision(&s);
    let primary = s.project.clone();
    let other = s.home.join("other");
    git(
        &primary,
        &["clone", "--local", "-q", ".", other.to_str().unwrap()],
        None,
    );
    s.project = other.clone();
    s.local(&["codex", "claude"], &[]);
    let second = standalone_decision(&s);
    assert_ne!(first["project_key"], second["project_key"]);
    assert_decisions(&s, 1);
    siblings(&s, &primary);
    assert_decisions(&s, 2);
    state_sql(&s, "CREATE TEMP TABLE verify(n CHECK(n=2)); INSERT INTO verify SELECT count(DISTINCT project) FROM task_projects");
    task::task(&s, &["add", "shared", "--swa", "SWA-1"]);
    s.local(&["codex", "claude"], &[]);
    assert_decisions(&s, 2);
    s.project = primary.clone();
    assert_decisions(&s, 2);
    // Replacing the Git directory changes its filesystem identity. The path
    // and the committed policy still identify this clone's original history.
    fs::rename(&primary, s.home.join("old-primary")).unwrap();
    git(
        &other,
        &["clone", "--local", "-q", ".", primary.to_str().unwrap()],
        None,
    );
    s.local(&["codex", "claude"], &[]);
    assert_decisions(&s, 2);
    assert_eq!(task::task(&s, &["show", "1"])["brief"]["goal"], "shared");
    assert_decisions(&s, 2);
}

#[test]
fn unavailable_siblings_warn_on_reads_and_still_block_registration() {
    let s = fixture("");
    standalone_decision(&s);
    siblings(&s, &s.home.join("missing-checkout"));
    command(&s)
        .arg("stats")
        .assert()
        .success()
        .stderr(predicate::str::contains("missing-checkout"));
    assert_decisions(&s, 1);
    command(&s)
        .args(["task", "ready"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("missing-checkout"));
}

#[test]
fn pre_alias_stats_refuse_two_populated_sibling_graphs_without_migrating() {
    let s = fixture("");
    let other = s.home.join("worker");
    git(
        &s.project,
        &["clone", "--local", "-q", ".", other.to_str().unwrap()],
        None,
    );
    task::task(&s, &["ready"]);
    siblings(&s, &other);
    state_sql(
        &s,
        &format!(
            "DROP INDEX jobs_by_project; DROP TABLE project_history; DROP TABLE task_projects;
        PRAGMA user_version=3;
        INSERT INTO tasks(project,brief) VALUES('{}','{{}}'),('{}','{{}}');",
            s.project.join("").display(),
            other.join("").display()
        ),
    );
    command(&s)
        .arg("stats")
        .assert()
        .failure()
        .stderr(predicate::str::contains("distinct task projects"));
    state_sql(&s, "CREATE TEMP TABLE verify(n CHECK(n=3)); INSERT INTO verify SELECT user_version FROM pragma_user_version");
}

#[test]
fn unrelated_replacement_at_the_same_path_does_not_inherit_keyed_jobs() {
    let s = fixture("");
    standalone_decision(&s);
    if s.project
        .join(".git")
        .metadata()
        .unwrap()
        .created()
        .is_err()
    {
        return;
    }
    fs::rename(&s.project, s.home.join("old-project")).unwrap();
    fs::create_dir(&s.project).unwrap();
    git(&s.project, &["init", "-q", "-b", "main"], None);
    write(&s.project, "midas.toml", "[flow]\ntrunk='main'\n");
    s.local(&["codex"], &[]);
    assert_eq!(stats(&s, "agent")["groups"], json!([]));
}

#[test]
fn v4_orphaned_jobs_are_visible_before_and_after_upgrade() {
    let s = fixture("");
    let decision = standalone_decision(&s);
    // A v4 sibling merge overwrote the alias and left the standalone job
    // under a key that no checkout owns. The surviving graph must win.
    state_sql(&s, "DROP INDEX jobs_by_project; DROP TABLE project_history; PRAGMA user_version=4;
        UPDATE task_projects SET project='survivor';
        INSERT INTO tasks(project,brief) VALUES('survivor','{\"goal\":\"keep\",\"swa\":\"SWA-2\"}')");
    assert_decisions(&s, 1);
    state_sql(&s, "CREATE TEMP TABLE verify(n CHECK(n=4)); INSERT INTO verify SELECT user_version FROM pragma_user_version");
    assert_eq!(task::task(&s, &["show", "1"])["brief"]["goal"], "keep");
    state_sql(&s, &format!("CREATE TEMP TABLE verify(n CHECK(n=1));
        INSERT INTO verify SELECT count(*) FROM project_history WHERE project='survivor' AND retired='{}'",
        decision["project_key"].as_str().unwrap()));
    assert_decisions(&s, 1);
}
