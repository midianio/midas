//! Surface tests for `midas` (CLI-0008): human output, `--json` schema, and exit codes for the
//! happy path, the expected-negative path (exit 2), and the usage-error path (exit 3).

use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

// Doctor, flow, migration and dev can probe services even without credentials.
// Carry the same offline PATH into previews started by a fake writer.
fn offline_path() -> std::ffi::OsString {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/offline-bin");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path);
    const SERVICES: [&str; 3] = ["gh", "pscale", "vercel"];
    // execvp skips a non-executable candidate and tries the next directory.
    // Check the absolute scripts before allowing any test to start midas.
    #[cfg(unix)]
    {
        static CHECK: std::sync::Once = std::sync::Once::new();
        CHECK.call_once(|| {
            for name in SERVICES {
                let shim = bin.join(name);
                assert!(shim.symlink_metadata().unwrap().is_file());
                let status = std::process::Command::new(&shim).status().unwrap();
                assert_eq!(status.code(), Some(1), "bad offline shim {shim:?}");
            }
        });
    }
    // Windows cannot execute the shell shims. Omit installed service CLIs.
    #[cfg(windows)]
    let dirs = dirs.filter(|dir| {
        !SERVICES.iter().any(|name| {
            ["exe", "com", "cmd", "bat"]
                .iter()
                .any(|ext| dir.join(name).with_extension(ext).is_file())
        })
    });
    std::env::join_paths(std::iter::once(bin).chain(dirs)).unwrap()
}

fn midas_process() -> std::process::Command {
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("midas"));
    cmd.env("PATH", offline_path());
    cmd
}

fn midas() -> Command {
    Command::from_std(midas_process())
}

#[cfg(unix)]
#[test]
fn offline_service_shims_precede_inherited_tools() {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/offline-bin");
    for name in ["gh", "pscale", "vercel"] {
        let out = std::process::Command::new("sh")
            .env("PATH", offline_path())
            .args(["-c", r#"command -v "$1""#, "sh", name])
            .output()
            .unwrap();
        assert_eq!(
            Path::new(String::from_utf8_lossy(&out.stdout).trim()),
            bin.join(name)
        );
    }
}

/// Write a file, creating parent dirs.
fn write(root: &Path, rel: &str, body: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

/// A fixture that conforms to the mechanized checks (state dir present, no banned calls,
/// `AGENTS.md` synced — AGT-0001; the OpenAPI/TS-client pair committed — BE-0014/FE-0006/OPS-0003).
fn clean_fixture(root: &Path) {
    fs::create_dir_all(root.join("app/web/src/lib/state")).unwrap();
    write(root, "app/web/src/lib/utils.ts", "export const x = 1;\n");
    write(root, "app/api/src/main.rs", "fn main() {}\n");
    write(root, "app/api/openapi.json", "{}\n");
    write(
        root,
        "app/web/src/lib/types/api.generated.ts",
        "export type paths = {};\n",
    );
    // Pin matches the binary so AGT-0001's stamp (from the pin) stays current after sync.
    write(
        root,
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{}\"\nprofile = \"app\"\n\
             [stack]\nbackend = {{ current = \"rust\" }}\nfrontend = {{ current = \"svelte\" }}\n",
            env!("CARGO_PKG_VERSION")
        ),
    );
    midas().current_dir(root).arg("sync").assert().success();
}

#[test]
fn help_succeeds() {
    midas()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("flow"))
        .stdout(predicate::str::contains("check"));
}

#[test]
fn version_prints() {
    midas()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("midas"));
}

#[test]
fn doctor_json_is_valid() {
    let out = midas().args(["--json", "doctor"]).output().unwrap();
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("doctor --json is valid JSON");
    assert!(v.get("checks").and_then(|c| c.as_array()).is_some());
}

#[test]
fn check_clean_fixture_passes() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "exit 0 — no mechanical violations");

    // The gate must not be vacuously clean: real checks fire on a conformant tree.
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let passed = v["mechanical"]["passed"].as_u64().unwrap();
    assert!(passed >= 3, "expected real checks to pass, got {passed}");
}

#[test]
fn check_agt_0001_requires_agents_md() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "AGT-0001 passes with AGENTS.md");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let agt = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "AGT-0001")
        .expect("AGT-0001 is a mechanical check");
    assert_eq!(agt["outcome"], "pass");

    fs::remove_file(dir.path().join("AGENTS.md")).unwrap();
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let failing: Vec<String> = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["outcome"] == "fail")
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    assert!(
        failing.contains(&"AGT-0001".to_string()),
        "missing AGENTS.md must fail AGT-0001: {failing:?}"
    );
}

#[test]
fn check_deviation_against_hard_rule_is_an_error() {
    // SPEC §7: a `hard` rule can't be ledgered away — the ledger entry itself fails the gate,
    // even when the rule currently passes.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    write(
        dir.path(),
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{}\"\n[deviations]\n\"BE-0010\" = \"we like bare clients\"\n",
            env!("CARGO_PKG_VERSION")
        ),
    );
    midas()
        .args(["check", "--root"])
        .arg(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("mechanical violation"));
}

#[test]
fn check_violations_exit_2_and_report_ids() {
    let dir = tempfile::tempdir().unwrap();
    // A TMPDIR inside another project must not inherit its CLI-only profile.
    write(
        dir.path(),
        "midas.toml",
        "[stack]\nfrontend = { current = \"svelte\" }\n",
    );
    // No state dir (FE-0001 fails); a raw crypto.randomUUID (FE-0010 fails).
    write(
        dir.path(),
        "app/web/src/lib/thing.ts",
        "export const id = () => crypto.randomUUID();\n",
    );

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(2), "mechanical drift must exit 2");

    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let failing: Vec<String> = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["outcome"] == "fail")
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    assert!(
        failing.contains(&"FE-0010".to_string()),
        "should flag FE-0010"
    );
    assert!(
        failing.contains(&"FE-0001".to_string()),
        "should flag FE-0001"
    );
    // partitioned output: both arms present
    assert!(v.get("mechanical").is_some() && v.get("semantic").is_some());
}

#[test]
fn prompt_without_tty_is_a_usage_error() {
    // CLI-0001/CLI-0008: a command that would prompt must exit 3 under no TTY instead of hanging —
    // `touch state` with no name would ask for one.
    let dir = tempfile::tempdir().unwrap();
    midas()
        .current_dir(dir.path())
        .args(["touch", "state"])
        .assert()
        .code(3)
        .stderr(predicate::str::is_empty().not());
}

#[test]
fn expected_failure_is_never_silent() {
    // Exit 2 must always carry a human message on stderr (CLI-0003) — a clean "no" with empty
    // output is indistinguishable from a crash to a user or agent.
    let dir = tempfile::tempdir().unwrap();
    midas()
        .current_dir(dir.path())
        .args(["touch", "state", "foo"])
        .assert()
        .success();
    midas()
        .current_dir(dir.path())
        .args(["touch", "state", "foo"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("already exists"));
}

#[test]
fn check_ledgered_deviation_is_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    write(
        dir.path(),
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{}\"\n[deviations]\n\"FE-0004\" = \"web-only\"\n",
            env!("CARGO_PKG_VERSION")
        ),
    );
    midas()
        .args(["check", "--root"])
        .arg(dir.path())
        .assert()
        .success();
}

#[test]
fn check_artifact_hash_ledgered_vs_hard() {
    // BE-0014/FE-0006 are `ledgered` (an unledgered violation still fails, but a ledgered one
    // doesn't); OPS-0003 covers the same pair as `hard` (no escape) — real exercise of both paths
    // now that artifact-hash actually runs instead of being reported `Skipped`.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    fs::remove_file(dir.path().join("app/api/openapi.json")).unwrap();
    fs::remove_file(dir.path().join("app/web/src/lib/types/api.generated.ts")).unwrap();
    write(
        dir.path(),
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{}\"\n\
             [stack]\nbackend = {{ current = \"rust\" }}\nfrontend = {{ current = \"svelte\" }}\n\
             [deviations]\n\"BE-0014\" = \"no contract yet\"\n\"FE-0006\" = \"no contract yet\"\n",
            env!("CARGO_PKG_VERSION")
        ),
    );

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "OPS-0003 is hard — still fails");

    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let outcome = |id: &str| -> String {
        v["mechanical"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()["outcome"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(outcome("BE-0014"), "ledgered");
    assert_eq!(outcome("FE-0006"), "ledgered");
    assert_eq!(outcome("OPS-0003"), "fail");
}

#[test]
fn check_artifact_hash_service_profile_skips_frontend_side() {
    // A backend-only project (no [stack.frontend]) can't be required to commit a frontend TS
    // client that has no reason to exist — the frontend half of the pair is n/a, not missing.
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "app/api/src/main.rs", "fn main() {}\n");
    write(dir.path(), "app/api/openapi.json", "{}\n");
    write(
        dir.path(),
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{}\"\n[stack]\nbackend = {{ current = \"rust\" }}\n",
            env!("CARGO_PKG_VERSION")
        ),
    );
    midas()
        .current_dir(dir.path())
        .arg("sync")
        .assert()
        .success();

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let be0014 = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "BE-0014")
        .unwrap();
    assert_eq!(
        be0014["outcome"], "pass",
        "backend-only: frontend side is n/a, not missing"
    );
}

#[test]
fn check_canon_context_frontmatter_and_size_cap() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    // Root AGENTS.md (written by `sync` in clean_fixture) already carries frontmatter and is exempt
    // from the line cap regardless of length. A nested AGENTS.md needs its own frontmatter and is
    // capped at 80 lines.
    write(
        dir.path(),
        "app/api/AGENTS.md",
        "---\nowner: x\nlast_reviewed: 2099-01-01\ncanon: true\nsources:\n  - app/api/src/**\n---\n\n# api\n",
    );
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "conformant AGENTS.md pair passes");

    // Now add a nested AGENTS.md with no frontmatter, another that's over the line cap, and a
    // root-canon doc that has owner/last_reviewed but is missing `canon: true`.
    write(
        dir.path(),
        "app/web/AGENTS.md",
        "# web\n\nno frontmatter here\n",
    );
    let long_body = "line\n".repeat(90);
    write(
        dir.path(),
        "db/AGENTS.md",
        &format!("---\nowner: x\nlast_reviewed: 2099-01-01\ncanon: true\nsources:\n  - db/**\n---\n\n{long_body}"),
    );

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let agt0009 = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "AGT-0009")
        .unwrap();
    let findings: Vec<String> = agt0009["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{}:{}",
                f["file"].as_str().unwrap(),
                f["text"].as_str().unwrap()
            )
        })
        .collect();
    assert!(
        findings
            .iter()
            .any(|f| f.contains("app/web/AGENTS.md") && f.contains("owner")),
        "missing owner on app/web/AGENTS.md: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f.contains("db/AGENTS.md") && f.contains("exceeds")),
        "line-cap violation on db/AGENTS.md: {findings:?}"
    );
    // `docs/` belongs to the DOC family, not AGT-0009 — the agent-doc check must not reach into it.
    assert!(
        !findings.iter().any(|f| f.contains("docs/")),
        "AGT-0009 must not claim docs/ (that is DOC's corpus): {findings:?}"
    );
    // SKILL.md carries name+description, not canon: true — it isn't in canon_true_globs, so a
    // missing `canon` key there must never be flagged.
    assert!(
        !findings.iter().any(|f| f.contains("SKILL.md")),
        "no SKILL.md fixture exists; canon-context must not invent findings for it: {findings:?}"
    );
}

#[test]
fn migrate_apply_refuses_shared_parent_without_force() {
    // On a normal git checkout without a paired pscale branch, apply must refuse (exit 2)
    // rather than hitting shared `dev` under safe migrations.
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{}\"\n[flow]\ntrunk = \"main\"\npscale_parent = \"dev\"\n",
            env!("CARGO_PKG_VERSION")
        ),
    );
    // Init a tiny git repo on main so current_branch resolves.
    assert!(std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .args(["config", "user.name", "test"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    write(dir.path(), "README.md", "x\n");
    assert!(std::process::Command::new("git")
        .args(["add", "."])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());

    midas()
        .args(["migrate", "apply", "--root"])
        .arg(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("flow isolate"));
}

#[test]
fn flow_help_is_flat() {
    // The cleaned-up flow group: verbs are direct, not nested under `db`, and the redundant
    // `hotfix`/`doctor` are gone.
    midas()
        .args(["flow", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("start"))
        .stdout(predicate::str::contains("isolate"))
        .stdout(predicate::str::contains("end"))
        .stdout(predicate::str::contains("status"))
        .stdout(predicate::str::contains("hotfix").not())
        .stdout(predicate::str::contains("Operate on the active pscale").not());
}

#[test]
fn flow_tag_bad_version_is_usage_error() {
    // Outside a git repo / not on trunk this errors before validation; assert it never hangs and
    // returns a typed non-success code (not 0). Run in a throwaway dir.
    let dir = tempfile::tempdir().unwrap();
    let code = midas()
        .args(["flow", "tag", "not-a-version"])
        .current_dir(dir.path())
        .assert()
        .failure()
        .get_output()
        .status
        .code();
    assert!(matches!(code, Some(1) | Some(2) | Some(3)));
}

#[test]
fn sync_stamps_pinned_version_not_embedded() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "midas.toml",
        "[standard]\nversion = \"9.9.9\"\n",
    );
    fs::write(dir.path().join("AGENTS.md"), "# Project\n").unwrap();

    midas()
        .arg("sync")
        .current_dir(dir.path())
        .assert()
        .success();
    let written = fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
    assert!(
        written.contains("<!-- midas:9.9.9 -->"),
        "sync must stamp the midas.toml pin, got:\n{written}"
    );
    assert!(
        !written.contains("<!-- midas:0."),
        "must not stamp the embedded binary version when a pin is set"
    );
}

#[test]
fn check_agt_0001_uses_pinned_version_not_embedded() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    write(
        dir.path(),
        "midas.toml",
        "[standard]\nversion = \"9.9.9\"\nprofile = \"app\"\n\
         [stack]\nbackend = { current = \"rust\" }\nfrontend = { current = \"svelte\" }\n",
    );
    midas()
        .arg("sync")
        .current_dir(dir.path())
        .assert()
        .success();
    let stamped = fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
    assert!(
        stamped.contains("<!-- midas:9.9.9 -->"),
        "sync must stamp the pin before check"
    );

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let agt = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "AGT-0001")
        .expect("AGT-0001 present");
    assert_eq!(
        agt["outcome"], "pass",
        "AGT-0001 must accept the pin stamp even when it differs from the embedded binary; got {agt}"
    );
}

#[test]
fn sync_missing_then_present() {
    let dir = tempfile::tempdir().unwrap();
    // Seed an existing required agent doc with project content outside the block.
    fs::write(dir.path().join("AGENTS.md"), "# Project\n\nlocal notes\n").unwrap();

    // --check before sync: block missing → exit 2.
    midas()
        .arg("--root")
        .arg(dir.path())
        .args(["sync", "--check"])
        .current_dir(dir.path())
        .assert()
        .failure()
        .code(2);

    // sync writes the block.
    midas()
        .arg("--root")
        .arg(dir.path())
        .arg("sync")
        .current_dir(dir.path())
        .assert()
        .success();
    let written = fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
    assert!(written.contains("local notes"), "project content preserved");
    assert!(written.contains("<!-- midas:"), "managed block written");

    // --check now clean → exit 0.
    midas()
        .arg("--root")
        .arg(dir.path())
        .args(["sync", "--check"])
        .current_dir(dir.path())
        .assert()
        .success();
}

#[test]
fn sync_does_not_create_or_refresh_claude_md() {
    let dir = tempfile::tempdir().unwrap();
    let leftover = "# leftover Claude Code file\n";
    fs::write(dir.path().join("CLAUDE.md"), leftover).unwrap();

    midas()
        .arg("--root")
        .arg(dir.path())
        .arg("sync")
        .current_dir(dir.path())
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap(),
        leftover,
        "sync must not rewrite a leftover CLAUDE.md"
    );
    assert!(dir.path().join("AGENTS.md").is_file());

    fs::remove_file(dir.path().join("CLAUDE.md")).unwrap();
    midas()
        .arg("--root")
        .arg(dir.path())
        .args(["sync"])
        .current_dir(dir.path())
        .assert()
        .success();
    assert!(
        !dir.path().join("CLAUDE.md").exists(),
        "sync must not create CLAUDE.md"
    );
}

#[test]
fn touch_state_scaffolds_singleton() {
    let dir = tempfile::tempdir().unwrap();
    let out = midas()
        .args([
            "--json",
            "touch",
            "state",
            "notes-pane",
            "--dir",
            "lib/state",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["class"], "NotesPaneStore");
    assert_eq!(v["instance"], "notesPane");
    let body = fs::read_to_string(dir.path().join("lib/state/notes-pane.svelte.ts")).unwrap();
    assert!(body.contains("export class NotesPaneStore"));
    assert!(body.contains("export const notesPane = new NotesPaneStore();"));
    assert!(body.contains("$state(false)"));
}

#[test]
fn touch_state_refuses_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    midas()
        .args(["touch", "state", "x", "--dir", "lib/state"])
        .current_dir(dir.path())
        .assert()
        .success();
    // second time without --force → expected-negative exit 2
    midas()
        .args(["touch", "state", "x", "--dir", "lib/state"])
        .current_dir(dir.path())
        .assert()
        .failure()
        .code(2);
}

#[test]
fn touch_component_pascal_filename() {
    let dir = tempfile::tempdir().unwrap();
    let out = midas()
        .args([
            "--json",
            "touch",
            "component",
            "notes-toolbar",
            "--dir",
            "c",
        ])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["component"], "NotesToolbar");
    let body = fs::read_to_string(dir.path().join("c/NotesToolbar.svelte")).unwrap();
    assert!(body.contains("$props()"));
    assert!(body.contains("lang=\"ts\""));
}

#[test]
fn touch_migration_numbers_sequentially() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("db/migrations")).unwrap();
    fs::write(dir.path().join("db/migrations/018_existing.sql"), "").unwrap();
    let out = midas()
        .args(["--json", "touch", "migration", "add-notes-index"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["number"], 19);
    assert!(dir
        .path()
        .join("db/migrations/019_add-notes-index.sql")
        .exists());
}

#[test]
fn touch_module_scaffolds_and_wires() {
    let dir = tempfile::tempdir().unwrap();
    let modules = dir.path().join("m");
    fs::create_dir_all(&modules).unwrap();
    fs::write(modules.join("mod.rs"), "//! mods\npub mod notes;\n").unwrap();

    let out = midas()
        .args(["--json", "touch", "module", "billing", "--dir", "m"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["module"], "Billing");
    assert_eq!(v["wired"], true);
    for f in ["mod.rs", "model.rs", "service.rs", "handler.rs"] {
        assert!(modules.join("billing").join(f).exists(), "missing {f}");
    }
    let handler = fs::read_to_string(modules.join("billing/handler.rs")).unwrap();
    assert!(handler.contains("RequireAuth")); // BE-0004
    assert!(handler.contains("response::ok_list")); // BE-0002
    assert!(handler.contains("utoipa::path")); // generated contract
    let model = fs::read_to_string(modules.join("billing/model.rs")).unwrap();
    assert!(model.contains("rename_all = \"camelCase\"")); // BE-0008
    let reg = fs::read_to_string(modules.join("mod.rs")).unwrap();
    assert!(reg.contains("pub mod billing;")); // wired

    // idempotent: second run doesn't duplicate the decl (uses --force on the dir)
    let out2 = midas()
        .args(["touch", "module", "billing", "--dir", "m", "--force"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out2.status.success());
    let reg2 = fs::read_to_string(modules.join("mod.rs")).unwrap();
    assert_eq!(
        reg2.matches("pub mod billing;").count(),
        1,
        "no duplicate decl"
    );
}

#[test]
fn touch_project_scaffolds() {
    // The canonical project path is `touch project`; `new` is a hidden back-compat alias.
    let dir = tempfile::tempdir().unwrap();
    let out = midas()
        .args(["--json", "touch", "project", "acme", "--profile", "service"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["profile"], "service");
    assert!(dir.path().join("acme/midas.toml").exists());
}

#[test]
fn new_scaffolds_conformant_project() {
    let dir = tempfile::tempdir().unwrap();
    let out = midas()
        .args(["--json", "new", "acme", "--profile", "service"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["profile"], "service");

    let proj = dir.path().join("acme");
    for f in [
        "midas.toml",
        "README.md",
        ".gitignore",
        "AGENTS.md",
        ".github/workflows/ci.yml",
    ] {
        assert!(proj.join(f).exists(), "missing {f}");
    }
    // generated manifest must parse and declare the right profile/stack
    let toml = fs::read_to_string(proj.join("midas.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&toml).expect("generated midas.toml parses");
    assert_eq!(parsed["standard"]["profile"].as_str(), Some("service"));
    assert_eq!(parsed["stack"]["backend"]["current"].as_str(), Some("rust"));
    assert!(
        !proj.join("CLAUDE.md").exists(),
        "new must not scaffold CLAUDE.md"
    );
    assert!(fs::read_to_string(proj.join("AGENTS.md"))
        .unwrap()
        .contains("<!-- midas:"));

    // the service profile lays down the runnable rust-service skeleton under app/api/
    for f in [
        "app/api/Cargo.toml",
        "app/api/src/main.rs",
        "app/api/src/lib.rs",
        "app/api/src/response.rs",
        "app/api/src/error.rs",
        "app/api/src/ids.rs",
        "app/api/src/routes.rs",
    ] {
        assert!(proj.join(f).exists(), "missing {f}");
    }
    // project tokens are substituted: package name + crate path derive from the project name
    let cargo = fs::read_to_string(proj.join("app/api/Cargo.toml")).unwrap();
    assert!(
        cargo.contains("name = \"acme-api\""),
        "PKG token unsubstituted"
    );
    assert!(
        !cargo.contains("{{"),
        "left an unsubstituted token in Cargo.toml"
    );
    let main = fs::read_to_string(proj.join("app/api/src/main.rs")).unwrap();
    assert!(main.contains("acme_api::"), "CRATE token unsubstituted");
    // uuid lives only in ids.rs (BE-0016 allow_in) — the gate below would fail otherwise
    assert!(fs::read_to_string(proj.join("app/api/src/ids.rs"))
        .unwrap()
        .contains("uuid::Uuid::new_v4"));

    // the freshly-scaffolded project — code skeleton included — passes its own gate
    midas()
        .args(["check", "--root"])
        .arg(&proj)
        .assert()
        .success();
}

#[test]
fn new_app_scaffolds_backend_and_frontend() {
    let dir = tempfile::tempdir().unwrap();
    midas()
        .args(["new", "shop", "--profile", "app"])
        .current_dir(dir.path())
        .assert()
        .success();
    let proj = dir.path().join("shop");

    // app profile lays down BOTH the rust-service backend and the svelte-app frontend
    for f in [
        "app/api/src/main.rs",
        "app/api/src/modules/items/handler.rs", // BE-0001 modules pattern
        "app/api/src/auth/mod.rs",              // BE-0004 RequireAuth seam
        "app/web/package.json",
        "app/web/svelte.config.js",
        "app/web/src/routes/(public)/+page.svelte", // SSR'd marketing group
        "app/web/src/routes/app/+page.svelte",      // SPA app group
        "app/web/src/lib/utils.ts",
        "app/web/src/lib/api.ts",
        "app/web/src/lib/state/app.svelte.ts", // FE-0001 state dir must exist or the gate fails
        "app/web/src/lib/state/auth.svelte.ts", // auth singleton + token provider
        "app/web/src/lib/components/ui/Button.svelte", // FE-0011 component
    ] {
        assert!(proj.join(f).exists(), "missing {f}");
    }
    // {{NAME}} token substituted into the frontend package + page
    let pkg = fs::read_to_string(proj.join("app/web/package.json")).unwrap();
    assert!(
        pkg.contains("\"name\": \"shop\""),
        "NAME token unsubstituted"
    );
    assert!(!pkg.contains("{{"), "left an unsubstituted token");
    // crypto.randomUUID lives only in utils.ts (FE-0010 allow_in) — the gate would fail otherwise
    assert!(fs::read_to_string(proj.join("app/web/src/lib/utils.ts"))
        .unwrap()
        .contains("crypto.randomUUID"));

    // both layers' mechanical checks pass on the freshly-scaffolded app
    midas()
        .args(["check", "--root"])
        .arg(&proj)
        .assert()
        .success();
}

fn dev_fixture(home: &tempfile::TempDir) -> std::process::Command {
    let mut cmd = midas_process();
    cmd.env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env_remove("MIDAS_JOB_ID")
        .env_remove("MIDAS_JOB_ATTEMPT");
    cmd
}

#[test]
fn dev_runs_processes_with_prefixed_output() {
    let dev_home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("midas.toml"),
        "[standard]\nversion = \"0.1.0\"\n[dev]\nprocesses = [\n\
         { name = \"api\", cmd = \"echo hi-from-api\" },\n\
         { name = \"web\", cmd = \"echo hi-from-web\" },\n]\n",
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "dev exits 0 when processes finish");
    // process stdout is streamed to our stdout, one prefixed line per process
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("api │ hi-from-api"),
        "missing api prefix: {stdout}"
    );
    assert!(
        stdout.contains("web │ hi-from-web"),
        "missing web prefix: {stdout}"
    );
}

#[test]
fn dev_fails_fast_when_a_declared_port_is_busy() {
    let dev_home = tempfile::tempdir().unwrap();
    // Hold a port in-process; `midas dev` must refuse to start (exit 2, the clean "answer is no")
    // before spawning anything, and name the port + process in the message.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("midas.toml"),
        format!(
            "[standard]\nversion = \"0.1.0\"\n[dev]\nprocesses = [\n\
             {{ name = \"api\", cmd = \"echo should-not-run\", port = {port} }},\n]\n"
        ),
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "busy port is an expected failure"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!(":{port} (api)")),
        "names the busy port and process: {stderr}"
    );
    assert!(
        stderr.contains("--kill-ports") && stderr.contains("freed manually"),
        "explains orphan cleanup: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("should-not-run"),
        "no process spawns when preflight fails: {stdout}"
    );
}

/// Bind a TCP port from a child whose cwd (and binary) live under `dir`, so leftover
/// detection treats it as this project's. Closing stdin releases it without a signal.
fn spawn_port_holder(dir: &Path) -> (u16, std::process::Child) {
    let src = dir.join("_hold.rs");
    let bindir = dir.join("target").join("debug");
    fs::create_dir_all(&bindir).unwrap();
    let bin = bindir.join(if cfg!(windows) { "_hold.exe" } else { "_hold" });
    fs::write(
        &src,
        r#"
fn main() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    println!("{}", listener.local_addr().unwrap().port());
    let _ = std::io::stdin().read_line(&mut String::new());
}
"#,
    )
    .unwrap();
    let status = std::process::Command::new("rustc")
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("rustc available to compile the port holder");
    assert!(status.success(), "rustc failed to build the port holder");
    let mut child = std::process::Command::new(&bin)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(child.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    let port: u16 = line.trim().parse().expect("holder printed its port");
    (port, child)
}

#[test]
fn dev_fails_fast_when_a_project_leftover_holds_a_port() {
    let dev_home = tempfile::tempdir().unwrap();
    // No `port` in midas.toml — the same shape midian ships. A leftover listener whose
    // cwd is the project must still fail the run without suggesting automatic reclaim.
    let dir = tempfile::tempdir().unwrap();
    let (port, mut holder) = spawn_port_holder(dir.path());
    fs::write(
        dir.path().join("midas.toml"),
        "[standard]\nversion = \"0.1.0\"\n[dev]\nprocesses = [\n\
         { name = \"api\", cmd = \"echo should-not-run\" },\n]\n",
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let _ = holder.wait();
    assert_eq!(
        out.status.code(),
        Some(2),
        "project leftover is an expected failure"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!(":{port}")),
        "names the leftover port: {stderr}"
    );
    assert!(
        stderr.contains("--kill-ports") && stderr.contains("freed manually"),
        "explains orphan cleanup: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("should-not-run"),
        "no process spawns when leftover preflight fails: {stdout}"
    );
}

#[test]
fn dev_kill_ports_refuses_unowned_project_leftover() {
    let dev_home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (_port, mut holder) = spawn_port_holder(dir.path());
    fs::write(
        dir.path().join("midas.toml"),
        "[standard]\nversion = \"0.1.0\"\n[dev]\nprocesses = [\n\
         { name = \"api\", cmd = \"echo hi-from-api\" },\n]\n",
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev", "--kill-ports"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        holder.try_wait().unwrap().is_none(),
        "a foreign holder must survive"
    );
    let _ = holder.wait();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("refusing to signal"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("hi-from-api"));
}

#[test]
fn dev_kill_ports_frees_a_declared_project_leftover() {
    let dev_home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (port, mut holder) = spawn_port_holder(dir.path());
    fs::write(
        dir.path().join("midas.toml"),
        format!(
            "[standard]\nversion = \"0.1.0\"\n[dev]\nprocesses = [\n\
             {{ name = \"api\", cmd = \"echo hi-from-api\", port = {port} }},\n]\n"
        ),
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev", "--kill-ports"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("hi-from-api"));
    assert!(!holder.wait().unwrap().success());
}

#[test]
fn dev_kill_ports_refuses_unowned_declared_port() {
    let dev_home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (port, mut holder) = spawn_port_holder(outside.path());
    fs::write(
        dir.path().join("midas.toml"),
        format!(
            "[standard]\nversion = \"0.1.0\"\n[dev]\nprocesses = [\n\
             {{ name = \"api\", cmd = \"echo hi-from-api\", port = {port} }},\n]\n"
        ),
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev", "--kill-ports"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        holder.try_wait().unwrap().is_none(),
        "a foreign holder must survive"
    );
    let _ = holder.wait();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("refusing to signal"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("hi-from-api"));
}

#[test]
fn dev_ignores_unrelated_listener_at_project_root() {
    let dev_home = tempfile::tempdir().unwrap();
    // A random binary sitting in the project root (prettierd, an editor helper) must not
    // be treated as a leftover — only rust `target/` orphans and known [dev] servers.
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("_other.rs");
    let bin = dir.path().join(if cfg!(windows) {
        "_other.exe"
    } else {
        "_other"
    });
    fs::write(
        &src,
        r#"
fn main() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    println!("{}", listener.local_addr().unwrap().port());
    let _ = std::io::stdin().read_line(&mut String::new());
}
"#,
    )
    .unwrap();
    assert!(std::process::Command::new("rustc")
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .status()
        .unwrap()
        .success());
    let mut holder = std::process::Command::new(&bin)
        .current_dir(dir.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(holder.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    assert!(line.trim().parse::<u16>().is_ok());

    fs::write(
        dir.path().join("midas.toml"),
        "[standard]\nversion = \"0.1.0\"\n[dev]\nprocesses = [\n\
         { name = \"api\", cmd = \"echo hi-from-api\" },\n]\n",
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let _ = holder.wait();
    assert!(
        out.status.success(),
        "unrelated root listener is not a leftover: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("api │ hi-from-api"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn dev_with_free_declared_port_runs_normally() {
    let dev_home = tempfile::tempdir().unwrap();
    // Bind-then-drop to get a port that is actually free right now.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("midas.toml"),
        format!(
            "[standard]\nversion = \"0.1.0\"\n[dev]\nprocesses = [\n\
             {{ name = \"api\", cmd = \"echo hi-from-api\", port = {port} }},\n]\n"
        ),
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "free declared port doesn't block");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("api │ hi-from-api"), "{stdout}");
}

#[test]
fn dev_without_config_is_usage_error() {
    let dev_home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("midas.toml"),
        "[standard]\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let out = dev_fixture(&dev_home)
        .arg("dev")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3)); // no [dev] processes → usage error
}

#[test]
fn new_refuses_nonempty_dir() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("acme")).unwrap();
    fs::write(dir.path().join("acme/keep.txt"), "x").unwrap();
    midas()
        .args(["new", "acme"])
        .current_dir(dir.path())
        .assert()
        .failure()
        .code(2);
}

#[test]
fn json_stdout_has_no_log_noise() {
    // CLI-0003: --json stdout must be parseable with nothing else mixed in.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .expect("stdout is pure JSON even with progress on stderr");
}

#[test]
fn drift_same_version_is_clean_and_exits_zero() {
    // No midas.toml → pinned falls back to the embedded version, so from == to: `drift` degrades to
    // the (B) standing-drift pass on a clean tree, reports `same`, and never gates (exit 0).
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let out = midas()
        .args(["--json", "drift", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "drift is a report, never a gate");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["direction"], "same");
    assert!(v["transitions"].as_array().unwrap().is_empty());
    assert!(v.get("summary").is_some());
}

#[test]
fn drift_unknown_version_is_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    midas()
        .args(["drift", "0.9.9", "--root"])
        .arg(dir.path())
        .assert()
        .failure()
        .code(3); // not embedded → usage error listing available versions
}

#[test]
fn drift_outcome_diff_blocks_and_cleans_ledger() {
    // The headline deep diff: a new `hard` convention the repo violates is `blocking`/fix_required
    // with the file:line worklist, and a convention removed at the target that the repo still ledgers
    // is `ledger_cleanup`/remove_dead_deviation. Both registries are supplied as files so the diff is
    // independent of whatever the binary embeds.
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "src/main.rs",
        "fn main() { println!(\"x\"); }\n",
    );
    write(
        dir.path(),
        "midas.toml",
        "[standard]\nversion = \"0.1.0\"\n[deviations]\n\"X-0014\" = \"legacy\"\n",
    );
    // `from`: only the soon-to-be-removed X-0014. `to`: drops X-0014, adds the hard X-9001 println ban.
    write(
        dir.path(),
        "from.json",
        r#"{ "version": "0.1.0", "conventions": [
            { "id": "X-0014", "title": "Legacy rule.", "layer": "cli", "tier": "check", "escape": "ledgered" }
        ] }"#,
    );
    write(
        dir.path(),
        "to.json",
        r#"{ "version": "0.2.0", "conventions": [
            { "id": "X-9001", "title": "No bare println!.", "layer": "cli", "tier": "check", "escape": "hard",
              "check": { "kind": "banned-call", "pattern": "\\bprintln!", "globs": ["**/*.rs"] },
              "doc": "cli/conventions.md" }
        ] }"#,
    );

    let out = midas()
        .args(["--json", "drift", "--from-file"])
        .arg(dir.path().join("from.json"))
        .arg("--to-file")
        .arg(dir.path().join("to.json"))
        .arg("--root")
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "drift exits 0 even with blocking drift"
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["direction"], "upgrade");

    let ts = v["transitions"].as_array().unwrap();
    let added = ts
        .iter()
        .find(|t| t["id"] == "X-9001")
        .expect("X-9001 present");
    assert_eq!(added["class"], "blocking");
    assert_eq!(added["action"], "fix_required");
    assert_eq!(added["new_outcome"], "fail");
    assert!(
        !added["findings"].as_array().unwrap().is_empty(),
        "blocking transition carries the file:line worklist"
    );

    let removed = ts
        .iter()
        .find(|t| t["id"] == "X-0014")
        .expect("X-0014 present");
    assert_eq!(removed["class"], "ledger_cleanup");
    assert_eq!(removed["action"], "remove_dead_deviation");

    assert_eq!(v["summary"]["blocking"], 1);
    assert_eq!(v["summary"]["ledger_cleanup"], 1);
}

// ---- the standards family: explain · conventions · deviate ----

#[test]
fn explain_known_id_renders_and_json_is_stable() {
    midas()
        .args(["explain", "BE-0010"])
        .assert()
        .success()
        .stdout(predicate::str::contains("BE-0010"))
        .stdout(predicate::str::contains("hard"));

    let out = midas()
        .args(["--json", "explain", "BE-0010"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["convention"]["id"], "BE-0010");
    assert_eq!(v["convention"]["tier"], "check");
    assert_eq!(v["convention"]["escape"], "hard");
    assert!(v["version"].as_str().is_some());
}

#[test]
fn explain_is_case_insensitive_and_unknown_id_is_usage_error() {
    midas().args(["explain", "be-0010"]).assert().success();
    midas()
        .args(["explain", "XX-9999"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("unknown convention id"));
}

#[test]
fn conventions_lists_and_filters() {
    let out = midas().args(["--json", "conventions"]).output().unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let all = v["count"].as_u64().unwrap();
    assert!(all >= 50, "the whole catalog lists, got {all}");

    let out = midas()
        .args([
            "--json",
            "conventions",
            "--tier",
            "check",
            "--layer",
            "backend",
        ])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        v["count"].as_u64().unwrap() < all,
        "filters narrow the list"
    );
    for c in v["conventions"].as_array().unwrap() {
        assert_eq!(c["tier"], "check");
        assert_eq!(c["layer"], "backend");
    }

    midas()
        .args(["conventions", "--tier", "bogus"])
        .assert()
        .code(3);
}

#[test]
fn deviate_writes_ledger_and_refuses_hard_and_advisory() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "midas.toml",
        "[standard]\nversion = \"0.2.0\"\n",
    );

    // ledgered-escape rule → entry written, comments/sections preserved.
    midas()
        .args([
            "deviate",
            "BE-0014",
            "--reason",
            "no TS client yet",
            "--root",
        ])
        .arg(dir.path())
        .assert()
        .success();
    let toml = fs::read_to_string(dir.path().join("midas.toml")).unwrap();
    assert!(toml.contains("[deviations]"));
    assert!(toml.contains("\"BE-0014\" = \"no TS client yet\""));
    assert!(toml.starts_with("[standard]"), "existing content preserved");

    // hard → refused (exit 3); advisory → refused (exit 3).
    midas()
        .args(["deviate", "BE-0010", "--reason", "x", "--root"])
        .arg(dir.path())
        .assert()
        .code(3)
        .stderr(predicate::str::contains("hard"));
    midas()
        .args(["deviate", "FE-0002", "--reason", "x", "--root"])
        .arg(dir.path())
        .assert()
        .code(3)
        .stderr(predicate::str::contains("advisory"));

    // no midas.toml → usage error pointing at adopt.
    let bare = tempfile::tempdir().unwrap();
    midas()
        .args(["deviate", "BE-0014", "--reason", "x", "--root"])
        .arg(bare.path())
        .assert()
        .code(3)
        .stderr(predicate::str::contains("midas adopt"));
}

#[test]
fn deviate_prune_drops_dead_entries_and_keeps_live_ones() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    // ZZ-0001 no longer exists in the standard (dead); FE-0004 is review-tier (kept).
    write(
        dir.path(),
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{}\"\n[deviations]\n\"ZZ-0001\" = \"from an old standard\"\n\"FE-0004\" = \"web-only\"\n",
            env!("CARGO_PKG_VERSION")
        ),
    );
    let out = midas()
        .args(["--json", "deviate", "--prune", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["pruned"], serde_json::json!(["ZZ-0001"]));
    assert_eq!(v["kept"], serde_json::json!(["FE-0004"]));
    let toml = fs::read_to_string(dir.path().join("midas.toml")).unwrap();
    assert!(!toml.contains("ZZ-0001"));
    assert!(toml.contains("FE-0004"));
}

// ---- adopt · doctor --fix · completions · check --changed ----

#[test]
fn adopt_brownfield_writes_manifest_docs_and_runs_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    // An existing repo with a standing hard violation (FE-0010) and no state dir (FE-0001).
    write(
        dir.path(),
        "app/web/src/lib/thing.ts",
        "export const id = () => crypto.randomUUID();\n",
    );
    midas()
        .args(["adopt", "--profile", "app", "-y", "--root"])
        .arg(dir.path())
        .assert()
        .code(2) // hard violations can't be ledgered — adopt ends on the honest gate
        .stderr(predicate::str::contains("mechanical violation"));

    let toml = fs::read_to_string(dir.path().join("midas.toml")).unwrap();
    assert!(toml.contains("[standard]"));
    assert!(toml.contains("profile = \"app\""));
    let doc = fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
    assert!(doc.contains("<!-- midas:"), "agent docs synced");
    assert!(
        !dir.path().join("CLAUDE.md").exists(),
        "adopt must not create CLAUDE.md"
    );

    // Idempotent: a second adopt keeps the manifest and still just re-checks.
    midas()
        .args(["adopt", "--profile", "app", "-y", "--root"])
        .arg(dir.path())
        .assert()
        .code(2);
}

#[test]
fn adopt_clean_tree_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("app/web/src/lib/state")).unwrap();
    write(dir.path(), "app/api/src/main.rs", "fn main() {}\n");
    write(dir.path(), "app/api/openapi.json", "{}\n");
    write(
        dir.path(),
        "app/web/src/lib/types/api.generated.ts",
        "export type paths = {};\n",
    );
    midas()
        .args(["adopt", "--profile", "app", "-y", "--root"])
        .arg(dir.path())
        .assert()
        .success();
}

#[test]
fn doctor_fix_repairs_stale_agent_docs() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("AGENTS.md"),
        "# P\n\n<!-- midas:0.0.1 -->\nold\n<!-- /midas -->\n",
    )
    .unwrap();
    // Don't assert the exit code — gh/git env checks vary by machine; assert the fix happened.
    midas()
        .args(["doctor", "--fix", "--root"])
        .arg(dir.path())
        .assert()
        .stderr(predicate::str::contains("fixed: synced"));
    let agents = fs::read_to_string(dir.path().join("AGENTS.md")).unwrap();
    assert!(!agents.contains("midas:0.0.1"), "stale AGENTS.md replaced");
}

#[test]
fn completions_emit_to_stdout() {
    midas()
        .args(["completions", "zsh"])
        .assert()
        .success()
        .stdout(predicate::str::contains("midas"));
    midas().args(["completions", "klingon"]).assert().code(2); // clap's invalid-value exit
}

#[test]
fn check_changed_scopes_content_scans_to_changed_files() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    git(&["init", "-q", "."]);
    // Commit a pre-existing violation, then add a fresh untracked one.
    write(
        dir.path(),
        "app/web/src/lib/old-bad.ts",
        "export const a = () => crypto.randomUUID();\n",
    );
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.email=t@t",
        "-c",
        "user.name=t",
        "commit",
        "-qm",
        "init",
    ]);
    write(
        dir.path(),
        "app/web/src/lib/new-bad.ts",
        "export const b = () => crypto.randomUUID();\n",
    );

    let out = midas()
        .args(["--json", "check", "--changed", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "the new violation still gates");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let fe0010 = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "FE-0010")
        .unwrap();
    let files: Vec<&str> = fe0010["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["file"].as_str().unwrap())
        .collect();
    assert!(
        files.contains(&"app/web/src/lib/new-bad.ts"),
        "new file scanned"
    );
    assert!(
        !files.contains(&"app/web/src/lib/old-bad.ts"),
        "committed file skipped in --changed mode"
    );

    // Outside a git repo, --changed is a usage error.
    let bare = tempfile::tempdir().unwrap();
    clean_fixture(bare.path());
    midas()
        .args(["check", "--changed", "--root"])
        .arg(bare.path())
        .assert()
        .code(3);
}

#[test]
fn flow_rebase_replaces_sync_and_keeps_the_alias() {
    midas()
        .args(["flow", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("rebase"))
        .stdout(predicate::str::contains("clean"));
    // The old spelling still parses (hidden alias) — outside a repo it fails with a typed code,
    // proving it routed to the rebase command rather than clap rejection (which would be 2).
    let dir = tempfile::tempdir().unwrap();
    midas()
        .args(["flow", "sync"])
        .current_dir(dir.path())
        .assert()
        .code(1)
        .stderr(predicate::str::contains("not inside a git repository"));
}

/// `[dev]` watch: a change to a watched path restarts the process (unix-only — the test drives
/// the long-running `midas dev` directly and reaps it with a kill).
#[cfg(unix)]
#[test]
fn dev_watch_restarts_process_on_change() {
    let dev_home = tempfile::tempdir().unwrap();
    use std::io::Read as _;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "data.txt", "alpha\n");
    write(
        dir.path(),
        "midas.toml",
        "[standard]\nversion = \"0.3.0\"\n\n[dev]\nprocesses = [\n  { name = \"echoer\", cmd = \"cat data.txt\", watch = [\"data.txt\"] },\n]\n",
    );

    let mut child = dev_fixture(&dev_home)
        .arg("dev")
        .current_dir(dir.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let out = Arc::new(Mutex::new(String::new()));
    let reader = {
        let out = out.clone();
        let mut stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                out.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        })
    };
    let wait_for = |needle: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if out.lock().unwrap().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };

    assert!(wait_for("alpha"), "initial run streams the file");
    write(dir.path(), "data.txt", "bravo\n");
    let restarted = wait_for("bravo");

    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    assert!(restarted, "change to a watched path restarts the process");
}

#[test]
fn check_doc_lifecycle_requires_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    // A doc that violates every rule — but with no `[docs] scopes`, the repo hasn't opted in.
    write(dir.path(), "docs/whatever.md", "# nope\n");

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for id in ["DOC-0001", "DOC-0002", "DOC-0004"] {
        let r = v["mechanical"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap();
        assert_eq!(
            r["outcome"], "skipped",
            "{id} must stay silent until `[docs] scopes` opts the repo in"
        );
    }
}

#[test]
fn check_doc_lifecycle_encoding_and_frontmatter() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let manifest = fs::read_to_string(dir.path().join("midas.toml")).unwrap_or_default();
    write(
        dir.path(),
        "midas.toml",
        &format!("{manifest}\n[docs]\nscopes = [\"repo\", \"api\"]\n"),
    );

    // Conformant: a ref at the docs root, and a dated adr under decisions/.
    write(
        dir.path(),
        "docs/ref.api.authorization.md",
        "---\nkind: ref\nscope: api\nstatus: current\nowner: x\nlast_reviewed: 2026-01-01\n---\n\n# authz\n",
    );
    write(
        dir.path(),
        "docs/decisions/adr.api.rust-port.2026-06-25.md",
        "---\nkind: adr\nscope: api\nstatus: accepted\nowner: x\ndecided: 2026-06-25\n---\n\n# port\n",
    );
    // AGENTS.md and README.md live in docs/ but are not DOC's — they must not be flagged.
    write(
        dir.path(),
        "docs/AGENTS.md",
        "---\nowner: x\nlast_reviewed: 2026-01-01\ncanon: true\n---\n\n# docs rules\n",
    );
    write(dir.path(), "docs/README.md", "# index\n");

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let outcome = |id: &str| -> String {
        v["mechanical"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()["outcome"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(outcome("DOC-0001"), "pass", "conformant corpus passes");
    assert_eq!(outcome("DOC-0002"), "pass", "conformant corpus passes");

    // Now break it four ways.
    write(dir.path(), "docs/badname.md", "# unparseable\n");
    write(
        dir.path(),
        "docs/plans/plan.api.thing.2026-01-01.md",
        "---\nkind: plan\nscope: api\nstatus: draft\nowner: x\n---\n\n# dated plan\n",
    );
    write(
        dir.path(),
        "docs/ref.repo.misfiled.md",
        "---\nkind: ref\nscope: api\nstatus: bogus\nowner: x\nlast_reviewed: 2026-01-01\n---\n\n# scope disagrees\n",
    );
    write(
        dir.path(),
        "docs/ref.repo.canon.md",
        "---\nkind: ref\nscope: repo\nstatus: current\nowner: x\nlast_reviewed: 2026-01-01\ncanon: true\n---\n\n# canon, no sources\n",
    );

    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = |id: &str| -> Vec<String> {
        v["mechanical"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                format!(
                    "{}:{}",
                    f["file"].as_str().unwrap(),
                    f["text"].as_str().unwrap()
                )
            })
            .collect()
    };

    let enc = findings("DOC-0001");
    assert!(
        enc.iter().any(|f| f.contains("docs/badname.md")),
        "unparseable name flagged: {enc:?}"
    );
    assert!(
        enc.iter()
            .any(|f| f.contains("plan.api.thing") && f.contains("no date")),
        "a plan must not carry a date: {enc:?}"
    );
    assert!(
        enc.iter()
            .any(|f| f.contains("ref.repo.misfiled.md") && f.contains("scope")),
        "frontmatter scope must agree with the filename: {enc:?}"
    );
    assert!(
        !enc.iter()
            .any(|f| f.contains("AGENTS.md") || f.contains("README.md")),
        "AGENTS.md/README.md are not DOC's: {enc:?}"
    );

    let fm = findings("DOC-0002");
    assert!(
        fm.iter()
            .any(|f| f.contains("ref.repo.misfiled.md") && f.contains("bogus")),
        "illegal status flagged: {fm:?}"
    );
    assert!(
        fm.iter()
            .any(|f| f.contains("ref.repo.canon.md") && f.contains("sources")),
        "canon doc must declare sources: {fm:?}"
    );
}

#[test]
fn check_doc_citations_reject_plans_and_archive() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let manifest = fs::read_to_string(dir.path().join("midas.toml")).unwrap_or_default();
    write(
        dir.path(),
        "midas.toml",
        &format!("{manifest}\n[docs]\nscopes = [\"api\"]\n"),
    );
    write(
        dir.path(),
        "app/api/src/ok.rs",
        "//! See docs/ref.api.authorization.md and docs/decisions/adr.api.x.2026-01-01.md.\nfn a() {}\n",
    );
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let r = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "DOC-0003")
        .unwrap()
        .clone();
    assert_eq!(r["outcome"], "pass", "citing ref/ and decisions/ is fine");

    write(
        dir.path(),
        "app/api/src/bad.rs",
        "//! Background: docs/archive/note.api.old.2026-01-01.md.\nfn b() {}\n",
    );
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let r = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "DOC-0003")
        .unwrap()
        .clone();
    assert_eq!(
        r["outcome"], "fail",
        "code citing an archived note is a violation"
    );
}

#[test]
fn touch_doc_scaffolds_a_conformant_doc() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let manifest = fs::read_to_string(dir.path().join("midas.toml")).unwrap_or_default();
    write(
        dir.path(),
        "midas.toml",
        &format!("{manifest}\n[docs]\nscopes = [\"api\"]\n"),
    );
    midas()
        .current_dir(dir.path())
        .args(["touch", "doc", "ref", "api", "rate limiting"])
        .assert()
        .success();
    let path = dir.path().join("docs/ref.api.rate-limiting.md");
    assert!(path.exists(), "scaffolded at the kind's directory");
    let body = fs::read_to_string(&path).unwrap();
    assert!(body.starts_with("---\nkind: ref\nscope: api\n"));
    assert!(
        body.contains("last_reviewed:"),
        "a ref carries a review date"
    );

    // An unknown scope is a usage error, not a silently-wrong file.
    midas()
        .current_dir(dir.path())
        .args(["touch", "doc", "ref", "nope", "x"])
        .assert()
        .failure();
}

#[test]
fn registry_tolerates_check_kinds_this_build_does_not_know() {
    // The release bootstrap: `flow tag` parses registry/conventions.json with the *previous*
    // release's binary. If an unknown `kind` failed the parse, the binary shipping version N could
    // never cut version N+1 — which is exactly what adding `doc-lifecycle` did to 0.5.0.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    write(
        dir.path(),
        "registry/conventions.json",
        r#"{
  "version": "99.0.0",
  "conventions": [
    { "id": "ZZZ-0001", "title": "A kind from the future.", "layer": "repo", "tier": "check", "escape": "hard",
      "check": { "kind": "telepathy", "vibes": ["good"] },
      "doc": "future.md" }
  ]
}"#,
    );
    // `drift` is the command that reads a registry file off disk.
    let out = midas()
        .current_dir(dir.path())
        .args(["--json", "drift"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("unknown variant"),
        "an unknown check kind must not fail the parse: {stderr}"
    );
}

#[test]
fn check_agt_source_drift_on_agent_docs() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());

    // A canon agent doc with no `sources:` is silently exempt from the check that matters most.
    write(
        dir.path(),
        "app/web/AGENTS.md",
        "---\nowner: x\nlast_reviewed: 2026-01-01\ncanon: true\n---\n\n# web\n",
    );
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let findings = |v: &serde_json::Value| -> Vec<String> {
        v["mechanical"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "AGT-0010")
            .and_then(|r| r["findings"].as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|f| {
                format!(
                    "{}:{}",
                    f["file"].as_str().unwrap(),
                    f["text"].as_str().unwrap()
                )
            })
            .collect()
    };
    assert!(
        findings(&v)
            .iter()
            .any(|f| f.contains("app/web/AGENTS.md") && f.contains("sources")),
        "a canon agent doc must declare sources: {:?}",
        findings(&v)
    );

    // Declaring sources that predate the doc's review date is clean...
    write(
        dir.path(),
        "app/web/AGENTS.md",
        "---\nowner: x\nlast_reviewed: 2099-01-01\ncanon: true\nsources:\n  - app/web/src/**\n---\n\n# web\n",
    );
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        findings(&v).is_empty(),
        "sources unchanged since review must not flag: {:?}",
        findings(&v)
    );

    // An explicit empty `sources:` is a decision, not an omission: a skill about a *practice* has
    // no repo glob that could make it stale, and must be able to say so.
    write(
        dir.path(),
        ".agents/skills/tdd/SKILL.md",
        "---\nowner: x\nlast_reviewed: 2026-01-01\nsources: []\n---\n\n# tdd\n",
    );
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        !findings(&v).iter().any(|f| f.contains("tdd")),
        "an explicitly empty sources: must satisfy the requirement: {:?}",
        findings(&v)
    );

    // A doc carrying `last_reviewed` is governed even without `canon: true` — that is how SKILL.md
    // is covered, since AGT-0009 never required `canon` there.
    write(
        dir.path(),
        "db/AGENTS.md",
        "---\nowner: x\nlast_reviewed: 2026-01-01\n---\n\n# db\n",
    );
    // A vendored third-party skill has no frontmatter at all, so it is nobody's to keep fresh.
    write(
        dir.path(),
        ".agents/skills/vendored/SKILL.md",
        "---\nname: vendored\ndescription: upstream, not ours\n---\n\n# vendored\n",
    );
    let out = midas()
        .args(["--json", "check", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        findings(&v).iter().any(|f| f.contains("db/AGENTS.md")),
        "a reviewed agent doc is governed even without canon: true: {:?}",
        findings(&v)
    );
    assert!(
        !findings(&v).iter().any(|f| f.contains("vendored")),
        "a doc with no last_reviewed is not ours to keep fresh: {:?}",
        findings(&v)
    );

    // The root AGENTS.md is the index — exempt from declaring sources, like the line cap.
    assert!(
        !findings(&v).iter().any(|f| f.starts_with("AGENTS.md:")),
        "root AGENTS.md must not be forced to declare sources: {:?}",
        findings(&v)
    );
}

#[test]
fn check_agt_source_drift_waits_seven_days() {
    // AGT-0010 lets a source change sit for 7 days before the finding fires. Missing `sources:`
    // is not decay and is covered above; this is only the date half.
    // `GIT_*_DATE` wants an absolute stamp — relative phrases like "10 days ago" are rejected.
    let findings_after = |days_ago: i64| -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        clean_fixture(dir.path());
        write(
            dir.path(),
            "app/web/AGENTS.md",
            "---\nowner: x\nlast_reviewed: 1999-01-01\ncanon: true\nsources:\n  - app/web/src/**\n---\n\n# web\n",
        );
        let stamp = git_stamp_days_ago(days_ago);
        let git = |args: &[&str], dated: bool| {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(dir.path()).args(args);
            if dated {
                cmd.env("GIT_AUTHOR_DATE", &stamp);
                cmd.env("GIT_COMMITTER_DATE", &stamp);
            }
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"], false);
        git(&["config", "user.email", "t@example.com"], false);
        git(&["config", "user.name", "t"], false);
        git(&["add", "-A"], false);
        git(&["commit", "-qm", "seed"], true);

        let out = midas()
            .args(["--json", "check", "--root"])
            .arg(dir.path())
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["mechanical"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "AGT-0010")
            .and_then(|r| r["findings"].as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|f| f["text"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(
        findings_after(1).is_empty(),
        "a source that moved yesterday is still inside the 7-day grace: {:?}",
        findings_after(1)
    );
    let aged = findings_after(10);
    assert!(
        aged.iter()
            .any(|t| t.contains("app/web/src/**") && t.contains("grace")),
        "a source that moved 10 days ago must fail AGT-0010: {aged:?}"
    );
}

#[test]
fn check_agt_source_drift_reports_transitive_dependents() {
    // B lists A in sources:. A is stale (its code moved). B's own last_change(A) is not after
    // B's last_reviewed — so a direct-only check would miss B, then the bump on A fails the
    // next push. One run must name both.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let reviewed_b = ymd_days_ago(20);
    write(
        dir.path(),
        "app/web/AGENTS.md",
        "---\nowner: x\nlast_reviewed: 1999-01-01\ncanon: true\nsources:\n  - app/web/src/**\n---\n\n# web\n",
    );
    write(
        dir.path(),
        ".agents/skills/web/SKILL.md",
        &format!(
            "---\nowner: x\nlast_reviewed: {reviewed_b}\nsources:\n  - app/web/AGENTS.md\n---\n\n# web skill\n"
        ),
    );

    let git = |args: &[&str], when: Option<&str>| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(dir.path()).args(args);
        if let Some(when) = when {
            cmd.env("GIT_AUTHOR_DATE", when);
            cmd.env("GIT_COMMITTER_DATE", when);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"], None);
    git(&["config", "user.email", "t@example.com"], None);
    git(&["config", "user.name", "t"], None);
    git(&["add", "-A"], None);
    git(&["commit", "-qm", "docs"], Some(&git_stamp_days_ago(20)));
    write(
        dir.path(),
        "app/web/src/lib/utils.ts",
        "export const x = 2;\n",
    );
    git(&["add", "app/web/src/lib/utils.ts"], None);
    git(&["commit", "-qm", "code"], Some(&git_stamp_days_ago(10)));

    let findings = |dir: &std::path::Path| -> Vec<(String, String)> {
        let out = midas()
            .args(["--json", "check", "--root"])
            .arg(dir)
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v["mechanical"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "AGT-0010")
            .and_then(|r| r["findings"].as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|f| {
                (
                    f["file"].as_str().unwrap().to_string(),
                    f["text"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let got = findings(dir.path());
    assert!(
        got.iter()
            .any(|(f, t)| f == "app/web/AGENTS.md" && t.contains("app/web/src/**")),
        "A must be directly stale: {got:?}"
    );
    assert!(
        got.iter()
            .any(|(f, t)| f.contains("web/SKILL.md") && t.contains("app/web/AGENTS.md")),
        "B must be reported as transitively stale via A: {got:?}"
    );

    // Same-day review on B means the rewrite of A today would not be after last_reviewed.
    write(
        dir.path(),
        ".agents/skills/web/SKILL.md",
        &format!(
            "---\nowner: x\nlast_reviewed: {}\nsources:\n  - app/web/AGENTS.md\n---\n\n# web skill\n",
            ymd_days_ago(0)
        ),
    );
    let got = findings(dir.path());
    assert!(
        !got.iter().any(|(f, _)| f.contains("web/SKILL.md")),
        "a dependent reviewed today is not yet due: {got:?}"
    );
}

#[test]
fn check_agt_source_drift_sees_unchanged_docs_under_changed_flag() {
    // `--changed` must not hide a doc whose *sources* moved. That is the pre-push surprise:
    // local pass, CI (full scan) fail.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    write(
        dir.path(),
        "app/web/AGENTS.md",
        "---\nowner: x\nlast_reviewed: 1999-01-01\ncanon: true\nsources:\n  - app/web/src/**\n---\n\n# web\n",
    );
    let git = |args: &[&str], when: Option<&str>| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(dir.path()).args(args);
        if let Some(when) = when {
            cmd.env("GIT_AUTHOR_DATE", when);
            cmd.env("GIT_COMMITTER_DATE", when);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"], None);
    git(&["config", "user.email", "t@example.com"], None);
    git(&["config", "user.name", "t"], None);
    git(&["add", "-A"], None);
    git(&["commit", "-qm", "seed"], Some(&git_stamp_days_ago(10)));
    write(
        dir.path(),
        "app/web/src/lib/extra.ts",
        "export const y = 1;\n",
    );

    let out = midas()
        .args(["--json", "check", "--changed", "--root"])
        .arg(dir.path())
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let texts: Vec<String> = v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "AGT-0010")
        .and_then(|r| r["findings"].as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .map(|f| {
            format!(
                "{}:{}",
                f["file"].as_str().unwrap(),
                f["text"].as_str().unwrap()
            )
        })
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("app/web/AGENTS.md")),
        "a doc whose sources moved must fail --changed even if the doc itself is not in the diff: {texts:?}"
    );
}

fn ymd_days_ago(n: i64) -> String {
    git_stamp_days_ago(n)[..10].to_string()
}

/// Absolute committer stamp `n` UTC days before today. Env-var dates must be absolute.
fn git_stamp_days_ago(n: i64) -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let z = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        / 86400
        - n;
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T12:00:00 +0000")
}

#[test]
fn drift_is_skipped_on_a_shallow_clone() {
    // CI checkouts default to depth 1. With only the head commit, `git log -1 -- <path>` dates
    // every path to today, so every doc reviewed before today would "drift" — a check that fails
    // for a reason unrelated to the change. Skip with a machine-readable reason rather than a
    // false pass or invented dates.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let manifest = fs::read_to_string(dir.path().join("midas.toml")).unwrap_or_default();
    write(
        dir.path(),
        "midas.toml",
        &format!("{manifest}\n[docs]\nscopes = [\"api\"]\n"),
    );
    write(
        dir.path(),
        "docs/ref.api.thing.md",
        "---\nkind: ref\nscope: api\nstatus: current\nowner: x\nlast_reviewed: 1999-01-01\ncanon: true\nsources:\n  - app/api/src/**\n---\n\n# thing\n",
    );

    // Make it a git repo with real history, then fake the shallow marker.
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "t"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "seed"]);

    let outcome = |dir: &std::path::Path| -> (String, Option<String>) {
        let out = midas()
            .args(["--json", "check", "--root"])
            .arg(dir)
            .output()
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let r = v["mechanical"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "DOC-0004")
            .unwrap();
        (
            r["outcome"].as_str().unwrap().to_string(),
            r["skip_reason"].as_str().map(str::to_string),
        )
    };
    assert_eq!(
        outcome(dir.path()).0,
        "fail",
        "with full history, a 1999 review date against today's code is drift"
    );

    // `.git/shallow` is what makes `rev-parse --is-shallow-repository` report true.
    fs::write(dir.path().join(".git/shallow"), "").unwrap();
    let (outcome, reason) = outcome(dir.path());
    assert_eq!(
        outcome, "skipped",
        "with truncated history the check must skip, not invent dates or pass"
    );
    assert_eq!(
        reason.as_deref(),
        Some("shallow-history"),
        "skip_reason is machine-readable"
    );
}

/// Opt a fixture into DOC and pin trunk to `main` so `origin/main` is the attribution base.
fn opt_in_docs(root: &Path) {
    let manifest = fs::read_to_string(root.join("midas.toml")).unwrap_or_default();
    write(
        root,
        "midas.toml",
        &format!("{manifest}\n[docs]\nscopes = [\"api\"]\n[flow]\ntrunk = \"main\"\n"),
    );
}

fn canon_ref(root: &Path, slug: &str, sources: &str, reviewed: &str) {
    write(
        root,
        &format!("docs/ref.api.{slug}.md"),
        &format!(
            "---\nkind: ref\nscope: api\nstatus: current\nowner: x\nlast_reviewed: {reviewed}\ncanon: true\nsources:\n  - {sources}\n---\n\n# {slug}\n"
        ),
    );
}

/// Canonical path without Windows' `\\?\` prefix, which git rejects (mirrors `instance::canon`).
fn canon(p: &Path) -> PathBuf {
    let c = p.canonicalize().unwrap();
    match c.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) => PathBuf::from(rest),
        None => c,
    }
}

fn git(dir: &Path, args: &[&str], when: Option<&str>) {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    if let Some(when) = when {
        cmd.env("GIT_AUTHOR_DATE", when);
        cmd.env("GIT_COMMITTER_DATE", when);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_sha(dir: &Path) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn init_git(dir: &Path) {
    git(dir, &["init", "-q"], None);
    git(dir, &["config", "user.email", "t@example.com"], None);
    git(dir, &["config", "user.name", "t"], None);
}

fn check_json(dir: &Path, extra: &[&str]) -> (i32, serde_json::Value) {
    let out = midas()
        .args(["--json", "check"])
        .args(extra)
        .args(["--root"])
        .arg(dir)
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or(serde_json::json!({}));
    (out.status.code().unwrap_or(1), v)
}

fn json_from_stdout(stdout: &[u8]) -> serde_json::Value {
    let s = String::from_utf8_lossy(stdout);
    let start = s
        .find('{')
        .unwrap_or_else(|| panic!("no JSON object in:\n{s}"));
    serde_json::from_str(s[start..].trim()).unwrap_or_else(|e| panic!("{e}:\n{s}"))
}

fn result_named<'a>(v: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("missing {id} in {}", v["mechanical"]["results"]))
}

#[test]
fn check_doc_drift_inherited_from_trunk_does_not_block() {
    // Trunk moved a source after last_reviewed. This branch touches neither the doc nor
    // the source. That's trunk debt — report it, don't gate.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "1999-01-01");
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(
        dir.path(),
        &["commit", "-qm", "seed"],
        Some(&git_stamp_days_ago(20)),
    );
    write(
        dir.path(),
        "app/api/src/main.rs",
        "fn main() { /* moved */ }\n",
    );
    git(dir.path(), &["add", "app/api/src/main.rs"], None);
    git(
        dir.path(),
        &["commit", "-qm", "trunk source"],
        Some(&git_stamp_days_ago(10)),
    );
    let trunk = git_sha(dir.path());
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", &trunk],
        None,
    );
    git(dir.path(), &["checkout", "-q", "-b", "feat"], None);
    write(dir.path(), "NOTES.md", "unrelated\n");
    git(dir.path(), &["add", "NOTES.md"], None);
    git(dir.path(), &["commit", "-qm", "unrelated"], None);

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(
        r["outcome"], "inherited",
        "trunk-caused drift is not a fail: {r}"
    );
    assert_eq!(code, 0, "inherited must not set the exit code");
    let findings = r["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["file"] == "docs/ref.api.thing.md" && f["origin"] == "trunk"),
        "the finding must name origin=trunk: {findings:?}"
    );
    assert!(
        v["mechanical"]["inherited"].as_u64().unwrap() >= 1,
        "tally must count inherited"
    );
}

#[test]
fn check_doc_drift_introduced_on_branch_fails() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "1999-01-01");
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(
        dir.path(),
        &["commit", "-qm", "seed"],
        Some(&git_stamp_days_ago(20)),
    );
    let trunk = git_sha(dir.path());
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", &trunk],
        None,
    );
    git(dir.path(), &["checkout", "-q", "-b", "feat"], None);
    write(
        dir.path(),
        "app/api/src/main.rs",
        "fn main() { /* branch */ }\n",
    );
    git(dir.path(), &["add", "app/api/src/main.rs"], None);
    git(
        dir.path(),
        &["commit", "-qm", "branch source"],
        Some(&git_stamp_days_ago(1)),
    );

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(r["outcome"], "fail");
    assert_eq!(code, 2);
    let findings = r["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["file"] == "docs/ref.api.thing.md" && f["origin"] == "branch"),
        "the finding must name origin=branch: {findings:?}"
    );
}

#[test]
fn check_doc_drift_mixed_origins_fails() {
    // Two docs, two sources: trunk moved one, this branch moved the other.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "api", "app/api/src/**", "1999-01-01");
    canon_ref(dir.path(), "web", "app/web/src/**", "1999-01-01");
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(
        dir.path(),
        &["commit", "-qm", "seed"],
        Some(&git_stamp_days_ago(20)),
    );
    write(
        dir.path(),
        "app/api/src/main.rs",
        "fn main() { /* trunk */ }\n",
    );
    git(dir.path(), &["add", "app/api/src/main.rs"], None);
    git(
        dir.path(),
        &["commit", "-qm", "trunk api"],
        Some(&git_stamp_days_ago(10)),
    );
    let trunk = git_sha(dir.path());
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", &trunk],
        None,
    );
    git(dir.path(), &["checkout", "-q", "-b", "feat"], None);
    write(
        dir.path(),
        "app/web/src/lib/utils.ts",
        "export const x = 2;\n",
    );
    git(dir.path(), &["add", "app/web/src/lib/utils.ts"], None);
    git(
        dir.path(),
        &["commit", "-qm", "branch web"],
        Some(&git_stamp_days_ago(1)),
    );

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(
        r["outcome"], "fail",
        "one branch-origin finding keeps the fail"
    );
    assert_eq!(code, 2);
    let findings = r["findings"].as_array().unwrap();
    let origin_of = |file: &str| -> Option<&str> {
        findings
            .iter()
            .find(|f| f["file"] == file)
            .and_then(|f| f["origin"].as_str())
    };
    assert_eq!(origin_of("docs/ref.api.api.md"), Some("trunk"));
    assert_eq!(origin_of("docs/ref.api.web.md"), Some("branch"));
}

#[test]
fn check_doc_drift_without_base_stays_absolute() {
    // No origin/<trunk>, no --base: attribution is off, stale docs still fail.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "1999-01-01");
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(r["outcome"], "fail");
    assert_eq!(code, 2);
    let origin = &r["findings"][0]["origin"];
    assert!(
        origin.is_null(),
        "no baseline means no origin field: {origin}"
    );
}

#[test]
fn check_doc_drift_on_trunk_stays_absolute() {
    // Checked out on `main` with origin/main == HEAD: we *are* trunk. Absolute, so trunk
    // cannot accumulate silent debt.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "1999-01-01");
    init_git(dir.path());
    // `git init` names the unborn branch per init.defaultBranch; pin it to the trunk name.
    git(
        dir.path(),
        &["symbolic-ref", "HEAD", "refs/heads/main"],
        None,
    );
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);
    let head = git_sha(dir.path());
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", &head],
        None,
    );

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(r["outcome"], "fail");
    assert_eq!(code, 2);
}

#[test]
fn check_doc_drift_on_fresh_branch_at_trunk_tip_is_inherited() {
    // `midas flow start` then the first commit: the branch has no commits of its own, so
    // merge-base == HEAD exactly like being on trunk — but this is a feature branch and the
    // pre-commit hook must not bill trunk's drift to it. Branch name, not SHA, decides.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "1999-01-01");
    init_git(dir.path());
    git(
        dir.path(),
        &["symbolic-ref", "HEAD", "refs/heads/main"],
        None,
    );
    git(dir.path(), &["add", "-A"], None);
    git(
        dir.path(),
        &["commit", "-qm", "seed"],
        Some(&git_stamp_days_ago(20)),
    );
    write(
        dir.path(),
        "app/api/src/main.rs",
        "fn main() { /* moved */ }\n",
    );
    git(dir.path(), &["add", "app/api/src/main.rs"], None);
    git(
        dir.path(),
        &["commit", "-qm", "trunk source"],
        Some(&git_stamp_days_ago(10)),
    );
    let trunk = git_sha(dir.path());
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", &trunk],
        None,
    );
    git(dir.path(), &["checkout", "-q", "-b", "feat"], None);
    // Uncommitted, unrelated work — what the hook sees on the first commit.
    write(dir.path(), "NOTES.md", "unrelated\n");

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(
        r["outcome"], "inherited",
        "a fresh branch at the trunk tip is not trunk: {r}"
    );
    assert_eq!(code, 0);
    let findings = r["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["file"] == "docs/ref.api.thing.md" && f["origin"] == "trunk"),
        "{findings:?}"
    );
}

#[test]
fn check_doc_drift_detached_at_trunk_tip_stays_absolute() {
    // CI on a trunk push checks out a detached HEAD at origin/main. No branch name to go
    // on, so the SHA test still applies: merge-base == HEAD means trunk, gate absolute.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "1999-01-01");
    init_git(dir.path());
    git(
        dir.path(),
        &["symbolic-ref", "HEAD", "refs/heads/main"],
        None,
    );
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);
    let head = git_sha(dir.path());
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", &head],
        None,
    );
    git(dir.path(), &["checkout", "-q", "--detach", &head], None);

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(r["outcome"], "fail", "{r}");
    assert_eq!(code, 2);
}

#[test]
fn check_doc_drift_base_flag_overrides_origin() {
    // No origin/main; `--base` names the fork point so attribution still runs.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "1999-01-01");
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(
        dir.path(),
        &["commit", "-qm", "seed"],
        Some(&git_stamp_days_ago(20)),
    );
    write(
        dir.path(),
        "app/api/src/main.rs",
        "fn main() { /* moved */ }\n",
    );
    git(dir.path(), &["add", "app/api/src/main.rs"], None);
    git(
        dir.path(),
        &["commit", "-qm", "base source"],
        Some(&git_stamp_days_ago(10)),
    );
    let base = git_sha(dir.path());
    git(dir.path(), &["checkout", "-q", "-b", "feat"], None);
    write(dir.path(), "NOTES.md", "unrelated\n");
    git(dir.path(), &["add", "NOTES.md"], None);
    git(dir.path(), &["commit", "-qm", "unrelated"], None);

    let (code, v) = check_json(dir.path(), &["--base", &base]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(r["outcome"], "inherited", "{r}");
    assert_eq!(code, 0);
}

#[test]
fn check_doc_drift_cascade_inherits_upstream_origin() {
    // B lists A. A is stale from a trunk source move. B's origin follows A.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "core", "app/api/src/**", "1999-01-01");
    canon_ref(
        dir.path(),
        "index",
        "docs/ref.api.core.md",
        &ymd_days_ago(20),
    );
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(
        dir.path(),
        &["commit", "-qm", "seed"],
        Some(&git_stamp_days_ago(20)),
    );
    write(
        dir.path(),
        "app/api/src/main.rs",
        "fn main() { /* trunk */ }\n",
    );
    git(dir.path(), &["add", "app/api/src/main.rs"], None);
    git(
        dir.path(),
        &["commit", "-qm", "trunk source"],
        Some(&git_stamp_days_ago(10)),
    );
    let trunk = git_sha(dir.path());
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", &trunk],
        None,
    );
    git(dir.path(), &["checkout", "-q", "-b", "feat"], None);
    write(dir.path(), "NOTES.md", "unrelated\n");
    git(dir.path(), &["add", "NOTES.md"], None);
    git(dir.path(), &["commit", "-qm", "unrelated"], None);

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(r["outcome"], "inherited");
    assert_eq!(code, 0);
    let findings = r["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["file"] == "docs/ref.api.core.md" && f["origin"] == "trunk"),
        "A is directly stale from trunk: {findings:?}"
    );
    assert!(
        findings.iter().any(|f| {
            f["file"] == "docs/ref.api.index.md"
                && f["origin"] == "trunk"
                && f["text"].as_str().unwrap().contains("docs/ref.api.core.md")
        }),
        "B inherits A's origin: {findings:?}"
    );
}

#[test]
fn check_failure_line_follows_the_report_when_piped() {
    // stdout is block-buffered when piped; without a flush the stderr `✗ N mechanical
    // violation(s)` lands mid-report. Same file for both streams is how CI logs them.
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "app/web/src/lib/thing.ts",
        "export const id = () => crypto.randomUUID();\n",
    );
    let log = dir.path().join("combined.log");
    let file = fs::File::create(&log).unwrap();
    let status = midas_process()
        .args(["--no-color", "check", "--root"])
        .arg(dir.path())
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(2));
    let text = fs::read_to_string(&log).unwrap();
    let summary = text
        .find("passed ·")
        .unwrap_or_else(|| panic!("summary missing from:\n{text}"));
    let footer = text
        .find("mechanical violation")
        .unwrap_or_else(|| panic!("footer missing from:\n{text}"));
    assert!(
        footer > summary,
        "footer must follow the summary so it cannot attach to the wrong convention:\n{text}"
    );
}

fn artifact_outcomes(v: &serde_json::Value) -> Vec<(String, String)> {
    v["mechanical"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| matches!(r["id"].as_str(), Some("BE-0014" | "FE-0006" | "OPS-0003")))
        .map(|r| {
            (
                r["id"].as_str().unwrap().to_string(),
                r["outcome"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn check_parent_star_gitignore_does_not_hide_generated_pair() {
    // Cursor worktrees live under ~/.cursor/worktrees/<repo>/<id>. Cursor's
    // managed ~/.cursor/.gitignore starts with `*`. The ignore crate used to
    // walk that parent file and treat the whole worktree as missing, so
    // BE-0014 / FE-0006 / OPS-0003 all failed with the same "missing or
    // gitignored" text on a pair that git itself tracks.
    let outer = tempfile::tempdir().unwrap();
    write(outer.path(), ".gitignore", "*\n");
    let repo = outer.path().join("worktrees").join("proj");
    fs::create_dir_all(&repo).unwrap();
    clean_fixture(&repo);
    init_git(&repo);
    git(&repo, &["add", "-A"], None);
    git(&repo, &["commit", "-qm", "seed"], None);

    let (code, v) = check_json(&repo, &[]);
    assert_eq!(code, 0, "parent '*' must not hide committed pair: {v}");
    for (id, outcome) in artifact_outcomes(&v) {
        assert_eq!(
            outcome, "pass",
            "{id} must pass when both artifacts are tracked: {v}"
        );
    }
}

#[test]
fn check_changed_sees_unchanged_generated_pair() {
    // The 0.8.2 defect: `--changed` withheld the tracked inventory from artifact-hash,
    // so committed openapi.json + api.generated.ts were reported missing.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);
    write(dir.path(), "NOTES.md", "unrelated\n");

    let (code, v) = check_json(dir.path(), &["--changed"]);
    assert_eq!(code, 0, "unchanged tracked pair must pass --changed: {v}");
    for (id, outcome) in artifact_outcomes(&v) {
        assert_eq!(
            outcome, "pass",
            "{id} must pass when both artifacts are tracked"
        );
    }
}

#[test]
fn check_changed_fails_when_pair_member_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);
    fs::remove_file(dir.path().join("app/api/openapi.json")).unwrap();
    write(dir.path(), "NOTES.md", "unrelated\n");

    let (code, v) = check_json(dir.path(), &["--changed"]);
    assert_eq!(code, 2);
    let ops = result_named(&v, "OPS-0003");
    assert_eq!(ops["outcome"], "fail");
    assert!(
        ops["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["file"].as_str().unwrap().contains("openapi.json")),
        "missing member is named: {}",
        ops["findings"]
    );
}

#[test]
fn check_changed_fails_when_pair_member_is_untracked() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);
    git(
        dir.path(),
        &["rm", "--cached", "app/api/openapi.json"],
        None,
    );
    write(dir.path(), "NOTES.md", "unrelated\n");

    let (code, v) = check_json(dir.path(), &["--changed"]);
    assert_eq!(code, 2, "untracked artifact must fail: {v}");
    let ops = result_named(&v, "OPS-0003");
    assert_eq!(ops["outcome"], "fail");
}

#[test]
fn check_doc_drift_same_utc_date_does_not_fail() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "2026-08-24");
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(
        dir.path(),
        &["commit", "-qm", "seed"],
        Some("2026-08-20T12:00:00 +0000"),
    );
    write(
        dir.path(),
        "app/api/src/main.rs",
        "fn main() { /* same utc day */ }\n",
    );
    git(dir.path(), &["add", "app/api/src/main.rs"], None);
    git(
        dir.path(),
        &["commit", "-qm", "same-day source"],
        Some("2026-08-24T22:00:00 +0000"),
    );

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(r["outcome"], "pass", "same UTC date must not drift: {r}");
    assert_eq!(code, 0);
}

#[test]
fn check_doc_drift_west_of_utc_midnight_is_the_next_utc_day() {
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    opt_in_docs(dir.path());
    canon_ref(dir.path(), "thing", "app/api/src/**", "2026-08-24");
    init_git(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(
        dir.path(),
        &["commit", "-qm", "seed"],
        Some("2026-08-20T12:00:00 +0000"),
    );
    write(
        dir.path(),
        "app/api/src/main.rs",
        "fn main() { /* next utc day */ }\n",
    );
    git(dir.path(), &["add", "app/api/src/main.rs"], None);
    git(
        dir.path(),
        &["commit", "-qm", "evening PDT"],
        Some("2026-08-24T23:00:00 -0700"),
    );

    let (code, v) = check_json(dir.path(), &[]);
    let r = result_named(&v, "DOC-0004");
    assert_eq!(
        r["outcome"], "fail",
        "23:00-07 on Aug 24 is Aug 25 UTC: {r}"
    );
    assert_eq!(code, 2);
}

#[test]
fn check_json_schema_pins_finding_origin_and_skip_reason() {
    // Additive fields: do not rename existing keys. origin/skip_reason may be absent.
    let dir = tempfile::tempdir().unwrap();
    clean_fixture(dir.path());
    let (code, v) = check_json(dir.path(), &[]);
    assert_eq!(code, 0);
    assert!(v["version"].is_string());
    assert!(v["mechanical"]["results"].is_array());
    assert!(v["mechanical"]["inherited"].is_number());
    assert!(v["mechanical"]["skipped"].is_number());
    let first = &v["mechanical"]["results"][0];
    assert!(first["id"].is_string());
    assert!(first["outcome"].is_string());
    assert!(first.get("findings").is_none() || first["findings"].is_array());
}

#[test]
fn flow_help_lists_new_workflow_flags() {
    midas()
        .args(["flow", "rebase", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("resolve-doc-dates"));
    midas()
        .args(["flow", "ship", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("promote"))
        .stdout(predicate::str::contains("base"))
        .stdout(predicate::str::contains("resolve-doc-dates"));
}

/// Bare `origin` so `flow rebase` can fetch/push without GitHub.
fn flow_repo(root: &Path) -> tempfile::TempDir {
    let origin = tempfile::tempdir().unwrap();
    git(origin.path(), &["init", "-q", "--bare"], None);
    init_git(root);
    git(root, &["branch", "-M", "main"], None);
    git(
        root,
        &["remote", "add", "origin", origin.path().to_str().unwrap()],
        None,
    );
    origin
}

fn write_flow_manifest(root: &Path) {
    let ver = env!("CARGO_PKG_VERSION");
    write(
        root,
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{ver}\"\nprofile = \"cli\"\n[docs]\nscopes = [\"api\"]\n[flow]\ntrunk = \"main\"\n"
        ),
    );
}

fn canon_body(reviewed: &str, extra: &str) -> String {
    format!(
        "---\nkind: ref\nscope: api\nstatus: current\nowner: x\nlast_reviewed: {reviewed}\ncanon: true\nsources:\n  - README.md\n---\n\n# thing\n{extra}"
    )
}

#[test]
fn flow_rebase_resolves_last_reviewed_only_conflict() {
    let dir = tempfile::tempdir().unwrap();
    write_flow_manifest(dir.path());
    write(dir.path(), "README.md", "hello\n");
    write(
        dir.path(),
        "docs/ref.api.thing.md",
        &canon_body("2026-01-01", ""),
    );
    let _origin = flow_repo(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);
    git(dir.path(), &["push", "-u", "origin", "main"], None);

    git(dir.path(), &["checkout", "-q", "-b", "feat/dates"], None);
    write(
        dir.path(),
        "docs/ref.api.thing.md",
        &canon_body("2026-08-20", ""),
    );
    git(dir.path(), &["add", "docs/ref.api.thing.md"], None);
    git(dir.path(), &["commit", "-qm", "branch date"], None);

    git(dir.path(), &["checkout", "-q", "main"], None);
    write(
        dir.path(),
        "docs/ref.api.thing.md",
        &canon_body("2026-08-01", ""),
    );
    git(dir.path(), &["add", "docs/ref.api.thing.md"], None);
    git(dir.path(), &["commit", "-qm", "trunk date"], None);
    git(dir.path(), &["push", "origin", "main"], None);

    git(dir.path(), &["checkout", "-q", "feat/dates"], None);
    let out = midas()
        .args(["-y", "--json", "flow", "rebase", "--resolve-doc-dates"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "date-only rebase should succeed: {}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    // `git rebase` inherits stdout; the JSON payload is the last object.
    let v = json_from_stdout(&out.stdout);
    assert_eq!(v["rebased"], true);
    let resolved = v["resolvedDocDates"].as_array().unwrap();
    assert_eq!(resolved.len(), 1, "{v}");
    assert_eq!(resolved[0]["path"], "docs/ref.api.thing.md");
    assert_eq!(resolved[0]["kept"], "trunk");
    let kept = fs::read_to_string(dir.path().join("docs/ref.api.thing.md")).unwrap();
    assert!(
        kept.contains("last_reviewed: 2026-08-01"),
        "trunk document wins: {kept}"
    );
}

#[test]
fn flow_rebase_leaves_substantive_conflict_unresolved() {
    let dir = tempfile::tempdir().unwrap();
    write_flow_manifest(dir.path());
    write(dir.path(), "README.md", "hello\n");
    write(
        dir.path(),
        "docs/ref.api.thing.md",
        &canon_body("2026-01-01", "original\n"),
    );
    let _origin = flow_repo(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);
    git(dir.path(), &["push", "-u", "origin", "main"], None);

    git(dir.path(), &["checkout", "-q", "-b", "feat/body"], None);
    write(
        dir.path(),
        "docs/ref.api.thing.md",
        &canon_body("2026-08-20", "branch paragraph\n"),
    );
    git(dir.path(), &["add", "docs/ref.api.thing.md"], None);
    git(dir.path(), &["commit", "-qm", "branch body"], None);

    git(dir.path(), &["checkout", "-q", "main"], None);
    write(
        dir.path(),
        "docs/ref.api.thing.md",
        &canon_body("2026-08-01", "trunk paragraph\n"),
    );
    git(dir.path(), &["add", "docs/ref.api.thing.md"], None);
    git(dir.path(), &["commit", "-qm", "trunk body"], None);
    git(dir.path(), &["push", "origin", "main"], None);

    git(dir.path(), &["checkout", "-q", "feat/body"], None);
    midas()
        .args(["-y", "flow", "rebase", "--resolve-doc-dates"])
        .current_dir(dir.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains("rebase produced conflicts"));
}

#[test]
fn flow_rebase_reports_superseded_when_branch_has_no_unique_diff() {
    let dir = tempfile::tempdir().unwrap();
    write_flow_manifest(dir.path());
    write(dir.path(), "README.md", "hello\n");
    let _origin = flow_repo(dir.path());
    git(dir.path(), &["add", "-A"], None);
    git(dir.path(), &["commit", "-qm", "seed"], None);
    git(dir.path(), &["push", "-u", "origin", "main"], None);
    git(dir.path(), &["checkout", "-q", "-b", "feat/empty"], None);

    let out = midas()
        .args(["-y", "--json", "flow", "rebase"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["superseded"], true);
    assert_eq!(v["noUniqueDiff"], true);
    assert_eq!(v["rebased"], false);
}

// ---- parallel instances: `flow start --worktree`, `flow open`, `flow instances`, `flow end <name>`, `dev`
// port shifting + env templates, and `midas proxy` host routing.

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// `<tmp>/proj` with `main` pushed to a bare origin, so default worktrees land in `<tmp>`.
fn instance_repo(dev: &str) -> (tempfile::TempDir, std::path::PathBuf, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let root = canon(tmp.path()).join("proj");
    fs::create_dir_all(&root).unwrap();
    let origin = flow_repo(&root);
    let ver = env!("CARGO_PKG_VERSION");
    write(
        &root,
        "midas.toml",
        &format!(
            "[standard]\nversion = \"{ver}\"\nprofile = \"cli\"\n\
             [flow]\ntrunk = \"main\"\ntunnel_port = 4309\napi_env_local = \".env\"\n{dev}"
        ),
    );
    write(&root, ".gitignore", ".env\n");
    git(&root, &["add", "-A"], None);
    git(&root, &["commit", "-qm", "init"], None);
    git(&root, &["push", "-q", "origin", "main"], None);
    (tmp, root, origin)
}

fn json_of(out: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!(
            "not JSON: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

#[test]
fn flow_worktree_instance_lifecycle() {
    let web = free_port();
    let (tmp, root, _origin) = instance_repo(&format!(
        "[dev]\nprocesses = [{{ name = \"web\", cmd = \"true\", port = {web} }}]\n"
    ));
    let home = tmp.path().join("home");
    let run = |args: &[&str]| {
        midas()
            .args(args)
            .current_dir(&root)
            .env("MIDAS_HOME", &home)
            .output()
            .unwrap()
    };

    let out = run(&[
        "--json",
        "--yes",
        "flow",
        "start",
        "feat",
        "maps",
        "--worktree",
        "--no-data",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    assert_eq!(v["gitBranch"], "feat/maps");
    assert_eq!(v["worktree"]["name"], "maps");
    assert_eq!(v["worktree"]["slot"], 1);
    assert_eq!(v["worktree"]["host"], "maps.proj.localhost");
    assert_eq!(
        v["worktree"]["envPulled"], false,
        "no .vercel link in the fixture"
    );
    let wt = canon(tmp.path()).join("proj-maps");
    assert!(
        wt.join("midas.toml").exists(),
        "worktree checked out at ../proj-maps"
    );
    let env = fs::read_to_string(wt.join(".env")).unwrap();
    assert!(
        env.contains("127.0.0.1:4319"),
        "DB block uses the slot's tunnel port: {env}"
    );

    let again = run(&[
        "--yes",
        "flow",
        "start",
        "feat",
        "maps",
        "--worktree",
        "--no-data",
    ]);
    assert_eq!(
        again.status.code(),
        Some(2),
        "a taken instance name is an expected failure"
    );

    let rows = json_of(&run(&["--json", "flow", "instances"]));
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["slot"], 0);
    assert_eq!(rows[0]["host"], "proj.localhost");
    assert_eq!(rows[0]["ports"]["web"], web);
    assert_eq!(rows[1]["ports"]["web"], web + 10);
    assert_eq!(rows[1]["running"], false);

    write(&wt, "scratch.txt", "wip\n");
    let dirty = run(&["flow", "end", "maps"]);
    assert_eq!(
        dirty.status.code(),
        Some(2),
        "uncommitted work blocks removal"
    );
    assert!(wt.exists());
    fs::remove_file(wt.join("scratch.txt")).unwrap();

    let out = run(&["--json", "flow", "end", "maps"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(json_of(&out)["branch"], "feat/maps");
    assert!(!wt.exists(), "worktree directory removed");
    let rows = json_of(&run(&["--json", "flow", "instances"]));
    assert_eq!(rows.as_array().unwrap().len(), 1, "slot freed");

    let missing = run(&["flow", "end", "nope"]);
    assert_eq!(missing.status.code(), Some(2));
}

#[test]
fn flow_open_puts_an_existing_branch_in_a_worktree_instance() {
    let (tmp, root, _origin) = instance_repo("");
    let home = tmp.path().join("home");
    let run = |args: &[&str]| {
        midas()
            .args(args)
            .current_dir(&root)
            .env("MIDAS_HOME", &home)
            .output()
            .unwrap()
    };

    // One branch that lives only on origin, one that is only local.
    git(
        &root,
        &["checkout", "-q", "-b", "bot/remote-only-1a2b"],
        None,
    );
    write(&root, "remote.txt", "from origin\n");
    git(&root, &["add", "-A"], None);
    git(&root, &["commit", "-qm", "remote work"], None);
    git(
        &root,
        &["push", "-q", "origin", "bot/remote-only-1a2b"],
        None,
    );
    git(&root, &["checkout", "-q", "main"], None);
    git(&root, &["branch", "-qD", "bot/remote-only-1a2b"], None);
    git(
        &root,
        &[
            "update-ref",
            "-d",
            "refs/remotes/origin/bot/remote-only-1a2b",
        ],
        None,
    );
    git(&root, &["branch", "-q", "localonly"], None);

    let out = run(&[
        "--json",
        "--yes",
        "flow",
        "open",
        "origin/bot/remote-only-1a2b",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    assert_eq!(v["gitBranch"], "bot/remote-only-1a2b");
    assert_eq!(v["dataIsolated"], false);
    assert_eq!(v["worktree"]["name"], "remote-only-1a2b");
    assert_eq!(v["worktree"]["slot"], 1);
    assert_eq!(v["worktree"]["host"], "remote-only-1a2b.proj.localhost");
    let wt = canon(tmp.path()).join("proj-remote-only-1a2b");
    // Trimmed: Windows checks the file out with CRLF.
    assert_eq!(
        fs::read_to_string(wt.join("remote.txt")).unwrap().trim(),
        "from origin"
    );
    let upstream = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "@{u}"])
        .current_dir(&wt)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&upstream.stdout).trim(),
        "origin/bot/remote-only-1a2b",
        "the new local branch tracks origin"
    );
    assert!(
        fs::read_to_string(wt.join(".env"))
            .unwrap()
            .contains("127.0.0.1:4319"),
        "DB block uses the slot's tunnel port"
    );

    let out = run(&[
        "--json",
        "--yes",
        "flow",
        "open",
        "localonly",
        "--name",
        "Side Quest",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    assert_eq!(v["gitBranch"], "localonly");
    assert_eq!(v["worktree"]["name"], "side-quest");
    assert_eq!(v["worktree"]["slot"], 2);
    assert!(canon(tmp.path()).join("proj-side-quest").exists());

    for (args, why) in [
        (
            vec!["flow", "open", "localonly", "--name", "again"],
            "a branch already in a worktree",
        ),
        (vec!["flow", "open", "main"], "the main checkout's branch"),
        (
            vec!["flow", "open", "feat/nope"],
            "a branch that is nowhere",
        ),
        (
            vec!["flow", "open", "feat/nope", "--name", "side-quest"],
            "a taken instance name",
        ),
    ] {
        let out = run(&args);
        assert_eq!(out.status.code(), Some(2), "{why} is an expected failure");
    }
    assert!(!canon(tmp.path()).join("proj-again").exists());
    assert!(!canon(tmp.path()).join("proj-nope").exists());

    let out = run(&["--json", "flow", "end", "remote-only-1a2b"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!wt.exists(), "worktree directory removed");
    assert_eq!(json_of(&out)["branch"], "bot/remote-only-1a2b");
}

#[test]
fn dev_in_worktree_shifts_ports_and_renders_env() {
    let dev_home = tempfile::tempdir().unwrap();
    let (web, api) = (free_port(), free_port());
    let (echo, idle) = if cfg!(windows) {
        ("echo PORT=%PORT% API=%API_URL% SLOT=%MIDAS_SLOT%", "rem")
    } else {
        ("echo PORT=$PORT API=$API_URL SLOT=$MIDAS_SLOT", "true")
    };
    let (tmp, root, _origin) = instance_repo(&format!(
        "[dev]\nprocesses = [\n\
         {{ name = \"web\", cmd = \"{echo}\", port = {web} }},\n\
         {{ name = \"api\", cmd = \"{idle}\", port = {api} }},\n]\n\
         [dev.env]\nAPI_URL = \"http://127.0.0.1:{{port.api}}\"\n"
    ));
    let home = tmp.path().join("home");
    let dev = |dir: &Path| {
        dev_fixture(&dev_home)
            .args(["--no-color", "dev"])
            .current_dir(dir)
            .env("MIDAS_HOME", &home)
            .output()
            .unwrap()
    };

    let out = dev(&root);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("PORT={web} API=http://127.0.0.1:{api} SLOT=0")),
        "main checkout keeps declared ports: {stdout}"
    );

    // A worktree made by hand is registered on first `midas dev` and shifted by one slot.
    let side = canon(tmp.path()).join("proj-side");
    git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            side.to_str().unwrap(),
        ],
        None,
    );
    let out = dev(&side);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!(
            "PORT={} API=http://127.0.0.1:{} SLOT=1",
            web + 10,
            api + 10
        )),
        "worktree ports shift by 10: {stdout}"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("registered this worktree"));
}

#[test]
fn dev_rejects_unknown_env_placeholder() {
    let dev_home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "midas.toml",
        "[standard]\nversion = \"0.1.0\"\n[dev]\n\
         processes = [{ name = \"api\", cmd = \"echo should-not-run\" }]\n\
         [dev.env]\nX = \"{prot.api}\"\n",
    );
    let out = dev_fixture(&dev_home)
        .args(["--no-color", "dev"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "a template typo is a usage error"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("prot.api"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("should-not-run"));
}

/// Send one raw HTTP/1.0 request to `port` and return the whole response.
fn http(port: u16, host: &str, path: &str) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    write!(s, "GET {path} HTTP/1.0\r\nHost: {host}\r\n\r\n").unwrap();
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    buf
}

#[test]
fn proxy_routes_by_host_header() {
    use std::io::{Read, Write};
    let home = tempfile::tempdir().unwrap();
    let backend = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let backend_port = backend.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut s in backend.incoming().flatten() {
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).unwrap_or(0);
            let seen_host =
                String::from_utf8_lossy(&buf[..n]).contains("Host: maps.proj.localhost");
            let body = if seen_host { "backend-ok" } else { "host-lost" };
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    write(
        home.path(),
        "routes.json",
        &format!(
            "{{\"routes\":[{{\"host\":\"maps.proj.localhost\",\"port\":{backend_port},\"pid\":{},\"root\":\"/\"}}]}}",
            std::process::id()
        ),
    );

    let port = free_port();
    let mut proxy = midas_process()
        .args(["proxy", "--port", &port.to_string()])
        .env("MIDAS_HOME", home.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(std::time::Instant::now() < deadline, "proxy never listened");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let health = http(port, "anything", "/__midas/proxy");
    let routed = http(port, "maps.proj.localhost:80", "/");
    let missing = http(port, "nope.localhost", "/");
    let _ = proxy.kill();
    let _ = proxy.wait();

    assert!(health.contains("midas-proxy"), "{health}");
    assert!(
        routed.contains("backend-ok"),
        "forwards with the Host intact: {routed}"
    );
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    assert!(
        missing.contains("maps.proj.localhost"),
        "404 lists running hosts: {missing}"
    );
}

/// A closed terminal sends SIGHUP: `midas dev` must tear its process groups down like Ctrl-C,
/// not die and orphan them.
#[cfg(unix)]
#[test]
fn dev_tears_down_children_on_sighup() {
    let dev_home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("child.pid");
    write(
        dir.path(),
        "midas.toml",
        &format!(
            "[standard]\nversion = \"0.1.0\"\n[dev]\n\
             processes = [{{ name = \"slow\", cmd = \"sleep 300 & echo $! > {} ; wait\" }}]\n",
            pidfile.display()
        ),
    );
    let mut dev = dev_fixture(&dev_home)
        .args(["--no-color", "dev"])
        .current_dir(dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let child: i32 = loop {
        if let Some(pid) = fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            break pid;
        }
        assert!(std::time::Instant::now() < deadline, "child never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    unsafe { libc::kill(dev.id() as i32, libc::SIGHUP) };
    let status = dev.wait().unwrap();
    assert!(
        status.success() || status.code().is_some(),
        "exits on its own: {status:?}"
    );
    std::thread::sleep(std::time::Duration::from_millis(200));
    let alive = unsafe { libc::kill(child, 0) } == 0;
    assert!(!alive, "child {child} outlived midas dev after SIGHUP");
}

/// `midas agent` surface tests. Every agent CLI here is a fake shell script on a private `PATH`:
/// no real agent is ever started and no tokens are spent. The environment is cleared so the
/// tests behave the same inside an agent session (`CLAUDECODE=1`) as outside one.
#[cfg(unix)]
mod agent_cli {
    mod council;
    mod job;
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Sandbox {
        _keep: tempfile::TempDir,
        /// The project root `midas` runs in.
        project: PathBuf,
        bin: PathBuf,
        home: PathBuf,
        usage: PathBuf,
        log: PathBuf,
        no_systemd: std::sync::atomic::AtomicBool,
    }

    impl Sandbox {
        fn new() -> Sandbox {
            let keep = tempfile::tempdir().unwrap();
            let base = keep.path().to_path_buf();
            for d in ["project", "bin", "home", "usage"] {
                fs::create_dir_all(base.join(d)).unwrap();
            }
            Sandbox {
                project: base.join("project"),
                bin: base.join("bin"),
                home: base.join("home"),
                usage: base.join("usage"),
                log: base.join("calls.log"),
                no_systemd: std::sync::atomic::AtomicBool::new(true),
                _keep: keep,
            }
        }

        /// Install a fake agent CLI: it logs its argv and stdin, then runs `body`.
        fn fake(&self, name: &str, body: &str) {
            let path = self.bin.join(name);
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"{name} $*\" >> '{log}'\n{body}\n",
                log = self.log.display()
            );
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        /// A local setup that points quota at the fixture dir and disables every agent not named.
        /// `extra` adds keys to individual agents' tables: `&[("codex", "model = \"x\"")]`.
        fn local(&self, enabled: &[&str], extra: &[(&str, &str)]) {
            let mut text = format!("[quota]\nusage_dir = \"{}\"\n", self.usage.display());
            for id in ["claude", "codex", "grok", "agy"] {
                text.push_str(&format!(
                    "[agents.{id}]\nenabled = {}\n",
                    enabled.contains(&id)
                ));
                for (_, keys) in extra.iter().filter(|(agent, _)| *agent == id) {
                    text.push_str(&format!("{keys}\n"));
                }
            }
            write(&self.project, "midas.local.toml", &text);
        }

        fn usage_file(&self, agent: &str, used: f64) {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis();
            write(
                &self.usage,
                &format!("{agent}.json"),
                &format!(
                    "{{\"ready\": true, \"limitsFetchedAt\": {now_ms}, \"limits\": \
                     [{{\"label\": \"Weekly (7-day)\", \"percent\": {used}, \
                     \"resetsAt\": \"2099-01-01T00:00:00+00:00\"}}]}}"
                ),
            );
        }

        fn path(&self) -> std::ffi::OsString {
            std::env::join_paths(
                std::iter::once(self.bin.clone()).chain(std::env::split_paths(&offline_path())),
            )
            .unwrap()
        }

        fn midas(&self) -> Command {
            let mut c = midas();
            c.env_clear()
                .env("PATH", self.path())
                .env("HOME", &self.home)
                .env("XDG_CONFIG_HOME", self.home.join(".config"))
                .env("XDG_STATE_HOME", self.home.join(".local/state"))
                .env("TMPDIR", &self.home)
                .env("GIT_CEILING_DIRECTORIES", self._keep.path())
                .arg("--root")
                .arg(&self.project)
                .current_dir(&self.project);
            if self.no_systemd.load(std::sync::atomic::Ordering::Relaxed) {
                c.env("MIDAS_NO_SYSTEMD", "1");
            }
            c
        }

        fn log(&self) -> String {
            fs::read_to_string(&self.log).unwrap_or_default()
        }
    }

    fn json(out: &std::process::Output) -> serde_json::Value {
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not JSON ({e}):\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
    }

    const CODEX_OK: &str = "cat > /dev/null\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"-o\" ]; then printf 'FAKE ANSWER' > \"$2\"; fi\n  shift\ndone\necho transcript";

    #[test]
    fn explicit_root_controls_policy_outcomes_adapter_execution_and_change_detection() {
        let a = Sandbox::new();
        let b = Sandbox::new();
        for (repo, permission) in [(&a, "workspace-write"), (&b, "read-only")] {
            init_git(&repo.project);
            git(&repo.project, &["branch", "-M", "main"], None);
            write(&repo.project, "midas.toml", &format!("[flow]\ntrunk='main'\n[agents.permissions]\ndefault='{permission}'\nmax='{permission}'\n"));
            git(&repo.project, &["add", "midas.toml"], None);
            git(&repo.project, &["commit", "-qm", "policy"], None);
        }
        b.local(&["codex"], &[]);
        b.fake("codex", "cat >/dev/null; touch evidence; pwd");
        let invoke = |cmd: &str| {
            b.midas()
                .current_dir(&a.project)
                .args(["--json", "agent", cmd, "-p", "inspect", "-a", "codex"])
                .output()
                .unwrap()
        };
        let explain = json(&invoke("explain"));
        let root = b.project.canonicalize().unwrap();
        assert_eq!(explain["permission"], "read-only");
        assert_eq!(explain["outcome_project"], root.to_str().unwrap());
        assert!(explain["command"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == root.to_str().unwrap()));
        let run = invoke("run");
        assert_eq!(run.status.code(), Some(2));
        assert_eq!(json(&run)["read_only_violation"], true);
        assert!(b.project.join("evidence").exists());
        assert!(!a.project.join("evidence").exists());
    }

    #[test]
    fn losing_git_after_a_successful_agent_exit_fails_closed() {
        for permission in ["read-only", "workspace-write"] {
            let s = Sandbox::new();
            init_git(&s.project);
            s.local(&["claude"], &[]);
            s.fake("claude", "cat >/dev/null; mv .git saved-git; echo done");
            let out = s
                .midas()
                .args([
                    "agent",
                    "run",
                    "--json",
                    "-p",
                    "inspect",
                    "--permission",
                    permission,
                    "-a",
                    "claude",
                ])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(2), "{out:?}");
            let report = json(&out);
            assert_eq!(report["attempts"][0]["exit_code"], 0);
            assert_eq!(report["attempts"][0]["result"], "failed");
            assert_eq!(report["read_only_violation"], permission == "read-only");
        }
    }

    #[test]
    fn forced_agent_cannot_be_excluded_and_keeps_its_model() {
        let s = Sandbox::new();
        s.fake("codex", CODEX_OK);
        s.local(&["codex"], &[]);
        for cmd in ["run", "explain"] {
            let args = [
                "agent",
                cmd,
                "--json",
                "-p",
                "hello",
                "--agent",
                "codex",
                "--model",
                "custom-model",
            ];
            s.midas()
                .args([
                    "agent",
                    cmd,
                    "-p",
                    "hello",
                    "--agent",
                    "codex",
                    "--exclude",
                    "codex",
                ])
                .assert()
                .code(2);
            s.midas()
                .args(args)
                .args(["--exclude", "claude,codex"])
                .assert()
                .code(2)
                .stderr(predicate::str::contains(
                    "--agent codex conflicts with --exclude codex",
                ));
            let out = s.midas().args(args).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            assert_eq!(json(&out)["model"], "custom-model");
        }
        assert_eq!(s.log().lines().count(), 1);
        assert!(s.log().contains("-m custom-model"));
    }

    #[test]
    fn config_check_reports_what_is_in_effect() {
        let s = Sandbox::new();
        s.fake("codex", "exit 0");
        write(
            &s.project,
            "midas.toml",
            "[agents.permissions]\ndefault = \"read-only\"\nmax = \"workspace-write\"\n",
        );
        s.local(&["codex"], &[("claude", "premium = true")]);

        s.midas()
            .args(["agent", "config", "check"])
            .assert()
            .success()
            .stdout(predicate::str::contains("agent config ok"))
            .stdout(predicate::str::contains("default read-only"));

        let out = s
            .midas()
            .args(["--json", "agent", "config", "check"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let v = json(&out);
        assert_eq!(v["ok"], true);
        assert_eq!(v["shared"]["config"]["permissions"]["default"], "read-only");
        assert_eq!(v["agents"]["codex"]["enabled"], true);
        assert_eq!(v["agents"]["codex"]["installed"], true);
        assert_eq!(v["agents"]["claude"]["premium"], true);
        assert_eq!(v["agents"]["grok"]["enabled"], false);
        assert!(v["local"]["path"]
            .as_str()
            .unwrap()
            .ends_with("midas.local.toml"));
    }

    #[test]
    fn agy_cannot_run_read_only_even_when_forced_or_the_only_choice() {
        let s = Sandbox::new();
        s.fake("agy", "echo forbidden");
        s.fake("claude", "cat");
        s.local(&["agy", "claude"], &[]);
        write(
            &s.project,
            "midas.toml",
            "[agents.permissions]\ndefault = \"read-only\"\n",
        );
        let reason = "not eligible for read-only runs";
        for args in [vec!["config", "check"], vec!["explain", "-p", "android"]] {
            s.midas()
                .arg("agent")
                .args(args)
                .assert()
                .success()
                .stdout(predicate::str::contains(reason));
        }
        for cmd in ["run", "explain"] {
            s.midas()
                .args([
                    "agent",
                    cmd,
                    "-p",
                    "android",
                    "-a",
                    "agy",
                    "--permission",
                    "read-only",
                ])
                .assert()
                .code(2)
                .stderr(predicate::str::contains(reason));
        }
        s.midas()
            .args(["agent", "run", "-p", "android", "--exclude", "claude"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(reason));
        assert!(s.log().is_empty());
        s.midas()
            .args([
                "agent",
                "run",
                "-p",
                "android",
                "-a",
                "agy",
                "--permission",
                "workspace-write",
            ])
            .assert()
            .success();
        assert!(s.log().contains("--mode accept-edits --sandbox"));
    }

    #[test]
    fn a_missing_local_file_warns_and_still_passes() {
        let s = Sandbox::new();
        s.fake("codex", "exit 0");
        let out = s
            .midas()
            .args(["--json", "agent", "config", "check"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let v = json(&out);
        assert!(v["local"]["path"].is_null());
        assert!(v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("midas.local.toml")));
        assert_eq!(v["agents"]["codex"]["premium"], true);
        assert_eq!(v["agents"]["claude"]["reserve"], 0.15);
        assert_eq!(v["agents"]["grok"]["premium"], false);
        assert_eq!(v["agents"]["agy"]["reserve"], 0.0);
    }

    /// Config fails closed: a typo is exit 2 from `config check` and a refusal from `run`.
    #[test]
    fn bad_config_is_an_error_everywhere() {
        let s = Sandbox::new();
        s.fake("codex", CODEX_OK);
        write(
            &s.project,
            "midas.toml",
            "[agents.permissions]\nmaxx = \"full\"\n",
        );
        let out = s
            .midas()
            .args(["--json", "agent", "config", "check"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let v = json(&out);
        assert_eq!(v["ok"], false);
        assert!(v["errors"][0].as_str().unwrap().contains("maxx"));

        s.midas()
            .args(["agent", "run", "-p", "hi", "--permission", "full", "-y"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains("agent config is invalid"));
        assert_eq!(s.log(), "", "nothing may run on a broken config");

        // The personal file fails closed too.
        write(&s.project, "midas.toml", "");
        write(
            &s.project,
            "midas.local.toml",
            "[agents.codex]\npremium = \"yes\"\n",
        );
        s.midas()
            .args(["agent", "config", "check"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error(s)"));
    }

    #[test]
    fn explain_routes_on_quota_and_launches_nothing() {
        let s = Sandbox::new();
        s.fake("codex", CODEX_OK);
        s.fake("grok", "exit 0");
        s.local(&["codex", "grok"], &[]);
        s.usage_file("codex", 0.99);
        s.usage_file("grok", 0.10);

        let out = s
            .midas()
            .args(["--json", "agent", "explain", "--permission", "read-only"])
            .args(["-p", "refactor the parser and debug the deadlock"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v = json(&out);
        // Codex fits the task best but is over the limit.
        assert_eq!(v["selected"], "grok");
        assert_eq!(v["classification"]["task"], "deep_code");
        assert_eq!(v["fallback_order"], serde_json::json!(["grok"]));
        assert_eq!(v["permission"], "read-only");
        let args: Vec<&str> = v["command"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert!(
            args.windows(2).any(|w| w == ["--sandbox", "read-only"]),
            "{args:?}"
        );
        let ranking = v["ranking"].as_array().unwrap();
        assert_eq!(ranking.len(), 4);
        let codex = ranking.iter().find(|r| r["agent"] == "codex").unwrap();
        assert_eq!(codex["eligible"], false);
        assert_eq!(codex["blocked"], "exhausted");
        assert_eq!(s.log(), "", "explain must not start any agent");
    }

    #[test]
    fn run_returns_the_agents_answer_and_passes_the_profile_flags() {
        let s = Sandbox::new();
        s.fake("codex", CODEX_OK);
        s.local(&["codex"], &[("codex", "model = \"gpt-6.3-astra\"")]);

        let out = s
            .midas()
            .args([
                "--json",
                "agent",
                "run",
                "--permission",
                "read-only",
                "-p",
                "say hi",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v = json(&out);
        assert_eq!(v["agent"], "codex");
        assert_eq!(v["model"], "gpt-6.3-astra");
        assert_eq!(v["output"], "FAKE ANSWER");
        assert_eq!(v["exit_code"], 0);
        assert_eq!(v["attempts"][0]["result"], "ok");
        let log = s.log();
        assert!(
            log.contains("codex exec -m gpt-6.3-astra -s read-only"),
            "{log}"
        );
        assert!(
            log.trim_end().ends_with("-"),
            "prompt comes from stdin: {log}"
        );

        // Human mode prints just the answer on stdout.
        s.midas()
            .args(["agent", "run", "--permission", "read-only", "-p", "say hi"])
            .assert()
            .success()
            .stdout("FAKE ANSWER\n");
    }

    #[test]
    fn run_falls_back_on_a_real_rate_limit() {
        let s = Sandbox::new();
        s.fake(
            "grok",
            "echo 'Error: rate limit exceeded, try again later' >&2\nexit 1",
        );
        s.fake("codex", CODEX_OK);
        s.local(&["codex", "grok"], &[]);
        let out = s
            .midas()
            .args(["--json", "agent", "run", "--permission", "read-only"])
            .args(["-p", "search the web for the latest news about rust"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v = json(&out);
        assert_eq!(v["attempts"][0]["agent"], "grok");
        assert_eq!(v["attempts"][0]["result"], "fallback");
        assert_eq!(v["agent"], "codex");
        assert_eq!(v["output"], "FAKE ANSWER");
        assert!(String::from_utf8_lossy(&out.stderr).contains("falling back"));
    }

    /// A failing test suite that prints "401"/"quota" is not a reason to re-run the task elsewhere.
    #[test]
    fn run_does_not_fall_back_on_ordinary_failures() {
        let s = Sandbox::new();
        s.fake(
            "grok",
            "echo 'AssertionError: expected capacity 10 got 9' >&2\necho 'HTTP 401 Unauthorized from api under test' >&2\necho 'test_quota failed' >&2\nexit 1",
        );
        s.fake("codex", CODEX_OK);
        s.local(&["codex", "grok"], &[]);
        s.midas()
            .args(["agent", "run", "--permission", "read-only"])
            .args(["-p", "search the web for the latest news about rust"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "without a rate-limit or auth signal",
            ));
        assert!(
            !s.log().contains("codex"),
            "codex must not be started: {}",
            s.log()
        );
    }

    /// The agent edited files, then hit its limit: a second agent must not redo the work.
    #[test]
    fn run_does_not_fall_back_once_the_tree_changed() {
        let s = Sandbox::new();
        let ok = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&s.project)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        s.fake(
            "grok",
            "echo partial > half-done.txt\necho 'Error: rate limit exceeded' >&2\nexit 1",
        );
        s.fake("codex", CODEX_OK);
        s.local(&["codex", "grok"], &[]);
        s.midas()
            .args([
                "agent",
                "run",
                "-p",
                "search the web for the latest news about rust",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("working tree changed"));
        assert!(
            !s.log().contains("codex"),
            "codex must not be started: {}",
            s.log()
        );
    }

    #[test]
    fn run_kills_a_hung_agent_and_never_retries_it() {
        let s = Sandbox::new();
        s.fake("grok", "sleep 60");
        s.fake("codex", CODEX_OK);
        s.local(&["codex", "grok"], &[]);
        let started = std::time::Instant::now();
        let out = s
            .midas()
            .args([
                "--json",
                "agent",
                "run",
                "--permission",
                "read-only",
                "--timeout",
                "1",
            ])
            .args(["-p", "search the web for the latest news about rust"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        let v = json(&out);
        assert_eq!(v["exit_code"], 124);
        assert_eq!(v["attempts"].as_array().unwrap().len(), 1);
        assert_eq!(v["attempts"][0]["result"], "timeout");
        assert!(!s.log().contains("codex"));
    }

    #[test]
    fn run_enforces_the_permission_ceiling_and_the_recursion_guard() {
        let s = Sandbox::new();
        s.fake("codex", CODEX_OK);
        s.local(&["codex"], &[]);
        // The default policy tops out at workspace-write.
        s.midas()
            .args(["agent", "run", "-p", "hi", "--permission", "full", "-y"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains("ceiling"));
        // Launched from inside an agent midas started: refused.
        s.midas()
            .env("MIDAS_AGENT_DEPTH", "1")
            .env("MIDAS_AGENT_PARENT", "codex")
            .args(["agent", "run", "-p", "hi"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("nested"));
        // A model without an agent would leak to whichever provider wins: a usage error.
        s.midas()
            .args(["agent", "run", "-p", "hi", "--model", "opus"])
            .assert()
            .failure();
        assert_eq!(s.log(), "");
    }

    #[test]
    fn full_permission_needs_the_policy_and_a_confirmation() {
        let s = Sandbox::new();
        s.fake("codex", CODEX_OK);
        s.local(&["codex"], &[]);
        write(
            &s.project,
            "midas.toml",
            "[agents.permissions]\nmax = \"full\"\n",
        );
        // Allowed by policy, but no TTY and no --yes: a would-prompt usage error.
        s.midas()
            .args(["agent", "run", "-p", "hi", "--permission", "full"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains("--yes"));
        assert_eq!(s.log(), "");
        s.midas()
            .args(["agent", "run", "-p", "hi", "--permission", "full", "-y"])
            .assert()
            .success();
        assert!(s
            .log()
            .contains("--dangerously-bypass-approvals-and-sandbox"));
    }

    #[test]
    fn status_lists_agents_and_windows() {
        let s = Sandbox::new();
        s.fake("codex", "exit 0");
        s.fake("agy", "exit 0");
        s.local(&["codex", "agy"], &[]);
        s.usage_file("codex", 0.25);
        let out = s
            .midas()
            .args(["--json", "agent", "status"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let v = json(&out);
        let codex = v["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "codex")
            .unwrap();
        assert_eq!(codex["installed"], true);
        assert_eq!(codex["stale"], false);
        assert_eq!(codex["windows"][0]["label"], "Weekly (7-day)");
        assert_eq!(codex["windows"][0]["duration_seconds"], 604800);
        s.midas()
            .args(["agent", "status"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Weekly (7-day)"))
            .stdout(predicate::str::is_match(r"agy\s+ready · write-only \(not used for read-only jobs, councils or reviews\)").unwrap())
            .stdout(predicate::str::contains("25%"));
    }

    /// `midas sync` is the managed mechanism that keeps the personal file out of git.
    #[test]
    fn sync_git_ignores_the_local_file() {
        let s = Sandbox::new();
        assert!(std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&s.project)
            .status()
            .unwrap()
            .success());
        write(&s.project, ".gitignore", "/target\n");
        s.midas().args(["sync", "--check"]).assert().code(2);
        s.midas()
            .arg("sync")
            .assert()
            .success()
            .stderr(predicate::str::contains(".gitignore"));
        let ignore = fs::read_to_string(s.project.join(".gitignore")).unwrap();
        assert!(ignore.starts_with("/target\n"));
        assert!(ignore.lines().any(|l| l == "midas.local.toml"));
        s.midas().args(["sync", "--check"]).assert().success();

        // A tracked local file is an error; an ignored one is fine.
        s.fake("codex", "exit 0");
        s.local(&["codex"], &[]);
        s.midas()
            .args(["agent", "config", "check"])
            .assert()
            .success();
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&s.project)
            .args(["add", "-f", "midas.local.toml"])
            .status()
            .unwrap()
            .success());
        s.midas()
            .args(["agent", "config", "check"])
            .assert()
            .code(2)
            .stdout(predicate::str::contains("tracked by git"));
    }
}

#[test]
fn job_inspection_uses_private_xdg_state_and_needs_no_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let cmd = || {
        let mut c = midas();
        c.current_dir(tmp.path())
            .env_clear()
            .env("PATH", offline_path())
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .arg("job");
        c
    };
    cmd()
        .args(["status", "--json"])
        .assert()
        .success()
        .stdout("[]\n");
    cmd()
        .arg("status")
        .assert()
        .success()
        .stdout("No local jobs.\n");
    for sub in ["status", "logs", "report"] {
        cmd()
            .args([sub, "../../missing"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("unknown job"));
    }
    let path = tmp.path().join("state/midas/state.sqlite3");
    assert!(fs::read(&path).unwrap().starts_with(b"SQLite format 3"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
}
