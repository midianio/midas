//! One place that knows each agent CLI's real flags. Pure: a [`RunSpec`] in, an [`Invocation`]
//! (argv + stdin + scratch files) out — so every mapping is unit-tested without running anything.
//!
//! Flags were taken from each CLI's `--help` (claude 2.1, codex-cli 0.175, grok 1.0, agy 1.5):
//!
//! | profile           | claude                           | codex                                        | grok                               | agy                              |
//! | ----------------- | -------------------------------- | -------------------------------------------- | ---------------------------------- | -------------------------------- |
//! | `read-only`       | `--permission-mode plan`         | `-s read-only`                               | `--sandbox read-only --always-approve` | ineligible      |
//! | `workspace-write` | `--permission-mode auto`         | `-s workspace-write`                         | `--sandbox workspace --always-approve` | `--mode accept-edits --sandbox` |
//! | `full`            | `--dangerously-skip-permissions` | `--dangerously-bypass-approvals-and-sandbox` | `--sandbox off --always-approve`   | `--dangerously-skip-permissions` |
//!
//! There is deliberately no "extra args" passthrough: every flag an agent receives is chosen
//! here, so no config value can smuggle a bypass flag onto a read-only run.

use super::{AgentId, Permission};
use std::path::{Path, PathBuf};

/// Linux caps one argv element at 128 KiB (`MAX_ARG_STRLEN`); stay well under it.
pub const MAX_ARGV_PROMPT_BYTES: usize = 96_000;

#[derive(Debug, Clone)]
pub struct RunSpec<'a> {
    pub agent: AgentId,
    pub permission: Permission,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub prompt: &'a str,
    /// Keep even short prompts and review diffs out of process listings.
    pub private_prompt: bool,
    /// The agent's working directory.
    pub cwd: &'a Path,
    /// A private per-attempt directory for prompt/result files (outside the work tree).
    pub scratch: &'a Path,
    /// Whether `cwd` is inside a git work tree.
    pub in_git: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    /// Capture provider JSON privately until the final message is decoded.
    pub structured: bool,
    pub args: Vec<String>,
    /// Piped to the child's stdin; `None` → stdin is closed (`/dev/null`), so a CLI that reads a
    /// non-TTY stdin can never hang on an inherited pipe.
    pub stdin: Option<String>,
    /// Files to write before spawning (a large prompt handed over by path).
    pub files: Vec<(PathBuf, String)>,
    /// Where the CLI writes its final message, when it has a flag for that (codex `-o`).
    pub result_file: Option<PathBuf>,
}

/// A prompt that begins with `-` would be read as a flag by a CLI taking it as an argv value.
fn argv_safe(prompt: &str) -> String {
    if prompt.trim_start().starts_with('-') {
        format!("Prompt:\n{prompt}")
    } else {
        prompt.to_string()
    }
}

pub const AGY_READ_ONLY: &str = "not eligible for read-only runs — agy's plan/sandbox mode is not a reliable read-only guarantee when headless";

pub fn build(spec: &RunSpec) -> std::io::Result<Invocation> {
    let mut args: Vec<String> = Vec::new();
    let mut push = |parts: &[&str]| args.extend(parts.iter().map(|s| s.to_string()));
    let large = spec.prompt.len() > MAX_ARGV_PROMPT_BYTES;
    let mut stdin = None;
    let mut files = Vec::new();
    let mut result_file = None;
    let cwd = spec.cwd.to_string_lossy().into_owned();

    match spec.agent {
        AgentId::Claude => {
            // `claude -p` reads the prompt from stdin: no argv size limit, no flag confusion.
            push(&["-p", "--output-format", "text"]);
            match spec.permission {
                Permission::ReadOnly => push(&["--permission-mode", "plan"]),
                Permission::WorkspaceWrite => push(&["--permission-mode", "auto"]),
                Permission::Full => push(&["--dangerously-skip-permissions"]),
            }
            if let Some(m) = spec.model {
                push(&["--model", m]);
            }
            if let Some(e) = spec.effort {
                push(&["--effort", e]);
            }
            stdin = Some(spec.prompt.to_string());
        }
        AgentId::Codex => {
            // `codex exec … -C <dir> -o <file> -` — prompt on stdin, final message to the file.
            push(&["exec"]);
            if let Some(m) = spec.model {
                push(&["-m", m]);
            }
            if let Some(e) = spec.effort {
                let effort = format!("model_reasoning_effort={e}");
                push(&["-c", &effort]);
            }
            match spec.permission {
                Permission::ReadOnly => push(&["-s", "read-only"]),
                Permission::WorkspaceWrite => push(&["-s", "workspace-write"]),
                Permission::Full => push(&["--dangerously-bypass-approvals-and-sandbox"]),
            }
            if !spec.in_git {
                push(&["--skip-git-repo-check"]);
            }
            let out = spec.scratch.join("last-message.txt");
            let out_arg = out.to_string_lossy().into_owned();
            push(&["-C", &cwd, "-o", &out_arg, "-"]);
            result_file = Some(out);
            stdin = Some(spec.prompt.to_string());
        }
        AgentId::Grok => {
            push(&["--cwd", &cwd, "--output-format", "plain"]);
            match spec.permission {
                Permission::ReadOnly => push(&["--sandbox", "read-only", "--always-approve"]),
                Permission::WorkspaceWrite => push(&["--sandbox", "workspace", "--always-approve"]),
                Permission::Full => push(&["--sandbox", "off", "--always-approve"]),
            }
            if let Some(m) = spec.model {
                push(&["-m", m]);
            }
            if let Some(e) = spec.effort {
                push(&["--reasoning-effort", e]);
            }
            if spec.private_prompt && cfg!(unix) {
                push(&["--prompt-file", "/dev/stdin"]);
                stdin = Some(spec.prompt.to_string());
            } else if large || spec.private_prompt {
                let file = spec.scratch.join("prompt.md");
                let file_arg = file.to_string_lossy().into_owned();
                push(&["--prompt-file", &file_arg]);
                files.push((file, spec.prompt.to_string()));
            } else {
                push(&["-p", &argv_safe(spec.prompt)]);
            }
        }
        AgentId::Agy => {
            push(&["--output-format", "text"]);
            match spec.permission {
                Permission::ReadOnly => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        AGY_READ_ONLY,
                    ))
                }
                Permission::WorkspaceWrite => push(&["--mode", "accept-edits", "--sandbox"]),
                Permission::Full => push(&["--dangerously-skip-permissions"]),
            }
            if let Some(m) = spec.model {
                push(&["--model", m]);
            }
            if let Some(e) = spec.effort {
                push(&["--effort", e]);
            }
            if large || spec.private_prompt {
                // agy has no prompt-file flag: a short pointer in argv, the body on stdin.
                push(&["-p", "Follow the instructions provided on stdin."]);
                stdin = Some(spec.prompt.to_string());
            } else {
                push(&["-p", &argv_safe(spec.prompt)]);
            }
        }
    }

    Ok(Invocation {
        structured: false,
        program: spec.agent.as_str().to_string(),
        args,
        stdin,
        files,
        result_file,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec<'a>(agent: AgentId, permission: Permission, prompt: &'a str) -> RunSpec<'a> {
        RunSpec {
            agent,
            permission,
            model: None,
            effort: None,
            prompt,
            private_prompt: false,
            cwd: Path::new("repo"),
            scratch: Path::new("scratch"),
            in_git: true,
        }
    }

    fn args(agent: AgentId, permission: Permission) -> Vec<String> {
        build(&spec(agent, permission, "do the thing"))
            .unwrap()
            .args
    }

    fn has_seq(args: &[String], seq: &[&str]) -> bool {
        args.windows(seq.len())
            .any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
    }

    #[test]
    #[cfg(unix)]
    fn private_prompts_use_stdin_with_exact_read_only_arguments() {
        let result = Path::new("scratch").join("last-message.txt");
        let codex = format!("exec -s read-only -C repo -o {} -", result.display());
        for (agent, expected) in [
            (AgentId::Grok, "--cwd repo --output-format plain --sandbox read-only --always-approve --prompt-file /dev/stdin"),
            (AgentId::Claude, "-p --output-format text --permission-mode plan"),
            (AgentId::Codex, codex.as_str()),
        ] {
            let inv = build(&RunSpec {private_prompt: true, ..spec(agent, Permission::ReadOnly, "private")}).unwrap();
            assert_eq!(inv.args, expected.split_whitespace().collect::<Vec<_>>());
            assert_eq!(inv.stdin.as_deref(), Some("private"));
            assert!(inv.files.is_empty());
        }
    }

    const BYPASS_FLAGS: &[&str] = &[
        "--dangerously-skip-permissions",
        "--dangerously-bypass-approvals-and-sandbox",
        "bypassPermissions",
        "danger-full-access",
        "off",
    ];

    #[test]
    fn claude_maps_each_profile() {
        let ro = args(AgentId::Claude, Permission::ReadOnly);
        assert_eq!(
            ro,
            ["-p", "--output-format", "text", "--permission-mode", "plan"]
        );
        assert!(has_seq(
            &args(AgentId::Claude, Permission::WorkspaceWrite),
            &["--permission-mode", "auto"]
        ));
        assert!(args(AgentId::Claude, Permission::Full)
            .contains(&"--dangerously-skip-permissions".to_string()));
        // The prompt travels on stdin, never in argv.
        let inv = build(&spec(AgentId::Claude, Permission::ReadOnly, "--help me")).unwrap();
        assert_eq!(inv.stdin.as_deref(), Some("--help me"));
        assert!(!inv.args.iter().any(|a| a.contains("help me")));
    }

    #[test]
    fn codex_runs_exec_with_the_prompt_on_stdin() {
        let mut s = spec(AgentId::Codex, Permission::WorkspaceWrite, "do the thing");
        s.model = Some("gpt-6.3-astra");
        s.effort = Some("high");
        let result = s.scratch.join("last-message.txt");
        let inv = build(&s).unwrap();
        assert_eq!(inv.program, "codex");
        assert_eq!(
            inv.args,
            [
                "exec",
                "-m",
                "gpt-6.3-astra",
                "-c",
                "model_reasoning_effort=high",
                "-s",
                "workspace-write",
                "-C",
                "repo",
                "-o",
                result.to_str().unwrap(),
                "-",
            ]
        );
        assert_eq!(inv.stdin.as_deref(), Some("do the thing"));
        assert_eq!(inv.result_file, Some(result));
        assert!(has_seq(
            &args(AgentId::Codex, Permission::ReadOnly),
            &["-s", "read-only"]
        ));
        assert!(args(AgentId::Codex, Permission::Full)
            .contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
        // Outside git, codex needs to be told that is fine.
        s.in_git = false;
        assert!(build(&s)
            .unwrap()
            .args
            .contains(&"--skip-git-repo-check".to_string()));
    }

    #[test]
    fn grok_maps_each_profile_to_a_sandbox() {
        let ro = args(AgentId::Grok, Permission::ReadOnly);
        assert!(has_seq(
            &ro,
            &["--sandbox", "read-only", "--always-approve"]
        ));
        assert!(has_seq(&ro, &["--cwd", "repo"]));
        assert!(has_seq(&ro, &["-p", "do the thing"]));
        assert!(has_seq(
            &args(AgentId::Grok, Permission::WorkspaceWrite),
            &["--sandbox", "workspace"]
        ));
        assert!(has_seq(
            &args(AgentId::Grok, Permission::Full),
            &["--sandbox", "off"]
        ));
    }

    #[test]
    fn agy_maps_each_profile() {
        assert_eq!(
            build(&spec(AgentId::Agy, Permission::ReadOnly, "hi"))
                .unwrap_err()
                .to_string(),
            AGY_READ_ONLY
        );
        assert!(has_seq(
            &args(AgentId::Agy, Permission::WorkspaceWrite),
            &["--mode", "accept-edits", "--sandbox"]
        ));
        assert!(args(AgentId::Agy, Permission::Full)
            .contains(&"--dangerously-skip-permissions".to_string()));
        let mut s = spec(AgentId::Agy, Permission::WorkspaceWrite, "hi");
        s.model = Some("gemini-4-neon-high");
        assert!(has_seq(
            &build(&s).unwrap().args,
            &["--model", "gemini-4-neon-high"]
        ));
    }

    /// Regression from air: air's only read-only control for reviews was prompt text. Here no
    /// restricted profile, for any agent, ever carries a bypass flag.
    #[test]
    fn restricted_profiles_never_carry_a_bypass_flag() {
        for agent in AgentId::ALL {
            for permission in [Permission::ReadOnly, Permission::WorkspaceWrite] {
                if agent == AgentId::Agy && permission == Permission::ReadOnly {
                    continue;
                }
                let a = args(agent, permission);
                for flag in BYPASS_FLAGS {
                    assert!(
                        !a.iter().any(|x| x == flag),
                        "{agent} {permission} carries {flag}: {a:?}"
                    );
                }
            }
        }
    }

    /// Regression from air: a large prompt in argv is E2BIG. It must leave argv for every agent.
    #[test]
    fn a_large_prompt_never_rides_in_argv() {
        let big = "x".repeat(MAX_ARGV_PROMPT_BYTES + 1);
        for agent in AgentId::ALL {
            let inv = build(&spec(agent, Permission::WorkspaceWrite, &big)).unwrap();
            assert!(
                inv.args.iter().all(|a| a.len() < 1000),
                "{agent} put the prompt in argv"
            );
            let on_stdin = inv.stdin.as_deref() == Some(big.as_str());
            let in_file = inv.files.iter().any(|(_, body)| body == &big);
            assert!(on_stdin || in_file, "{agent} lost the prompt");
        }
        let s = spec(AgentId::Grok, Permission::ReadOnly, &big);
        let prompt = s.scratch.join("prompt.md");
        let grok = build(&s).unwrap();
        assert!(has_seq(
            &grok.args,
            &["--prompt-file", prompt.to_str().unwrap()]
        ));
        assert_eq!(grok.files, [(prompt, big)]);
    }

    #[test]
    fn a_dash_leading_prompt_cannot_be_read_as_a_flag() {
        for agent in [AgentId::Grok, AgentId::Agy] {
            let inv = build(&spec(
                agent,
                Permission::WorkspaceWrite,
                "--sandbox off please",
            ))
            .unwrap();
            let prompt_arg = inv.args.last().unwrap();
            assert!(
                prompt_arg.starts_with("Prompt:\n"),
                "{agent}: {prompt_arg:?}"
            );
        }
    }

    #[test]
    fn small_prompts_leave_stdin_closed_for_argv_agents() {
        for agent in [AgentId::Grok, AgentId::Agy] {
            assert_eq!(
                build(&spec(agent, Permission::WorkspaceWrite, "hi"))
                    .unwrap()
                    .stdin,
                None
            );
        }
    }
}
