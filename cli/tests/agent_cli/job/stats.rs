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
        json!({"by":["agent","category"],"groups":[]})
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
fn learning_uses_only_human_decisions_in_this_category_for_explain_and_launch() {
    let s = fixture("");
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
            assert_eq!(small["ranking"][0]["affinity"]["weight"], 0.0);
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
    let learned = explain(&s, goal);
    assert_eq!(learned["selected"], "codex", "{learned}");
    let fit = &learned["ranking"][1]["affinity"];
    assert_eq!(fit["samples"], 10);
    assert_eq!(fit["observed"], 0.1);
    assert_eq!(fit["weight"], 0.25);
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
    assert_eq!(s.log().lines().count(), 10);
    assert_eq!(start()["agent"], "codex");
    command(&s)
        .args(["agent", "run", "-p", goal, "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"agent\": \"codex\""));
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
