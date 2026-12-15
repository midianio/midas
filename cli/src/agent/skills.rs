//! Council skills supply instructions and lens names only. The runner owns permissions,
//! agent selection and synthesis. A project cannot replace a built-in on its own authority.

use super::config::LoadedShared;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::Path;

pub struct Skill {
    pub lenses: Vec<String>,
    pub instructions: String,
    pub source: String,
    pub ignored_override: bool,
}

fn builtin(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "code-review" => ("arch,ux,security", "Review the supplied changes against the spec and repository conventions. If no diff was supplied, inspect local changes with git status and git diff. Check test coverage, compatibility and opportunities to simplify. Separate defects from preferences."),
        "architecture-audit" => ("arch,security,simplicity", "Audit module boundaries, dependencies and resilience. Cite concrete costs and suggest the smallest useful refactors."),
        "design-critique" => ("ux,arch,product", "Challenge the design's feasibility, error states, edge cases and scope. Offer an alternative for each major objection."),
        "research" => ("mechanics,alternatives,risks", "Compare approaches using verifiable evidence. Explain trade-offs, uncertainties and the next experiment."),
        _ => return None,
    })
}

pub fn is_builtin(name: &str) -> bool {
    builtin(name).is_some()
}

pub fn lens(name: &str) -> String {
    let focus = match name {
        "arch" => "Check architecture, invariants, module boundaries, concurrency and correctness.",
        "security" => {
            "Check trust boundaries, input validation, permissions and sensitive data handling."
        }
        "ux" => "Evaluate UX, defaults, accessibility, error messages and recovery paths.",
        "simplicity" => "Find unnecessary abstraction, duplicate logic and simpler alternatives.",
        "testing" => "Identify missing edge cases and brittle tests. Suggest behavioral tests.",
        "perf" => "Examine hot paths, memory growth, redundant I/O and scaling limits.",
        "product" => "Check user goals, missing workflows, assumptions and scope.",
        "docs" => "Check terminology, examples, setup instructions and failure modes.",
        "mechanics" => "Explain the underlying mechanisms, APIs and invariants.",
        "alternatives" => "Compare alternatives on maturity, maintenance cost and adoption.",
        "risks" => "Look for operational failure modes and migration pitfalls.",
        _ => "Analyze this perspective and prioritize specific recommendations.",
    };
    format!("- {name} — {focus}")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    lenses: Vec<String>,
}

pub fn load(root: &Path, policy: &LoadedShared, name: &str) -> Result<Skill> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid council skill name {name:?}");
    }
    let path = root.join(".midas/skills").join(name).join("SKILL.md");
    if let Some((lenses, instructions)) = builtin(name) {
        let allowed = policy.trusted
            && policy
                .config
                .review
                .allow_skill_overrides
                .iter()
                .any(|s| s == name);
        if !allowed || !path.try_exists()? {
            return Ok(Skill {
                lenses: lenses.split(',').map(str::to_owned).collect(),
                instructions: instructions.into(),
                ignored_override: !allowed && path.try_exists()?,
                source: format!("builtin/{name}"),
            });
        }
    }
    let file = path
        .canonicalize()
        .with_context(|| format!("cannot load council skill {}", path.display()))?;
    if !file.starts_with(root) || !file.is_file() {
        bail!("skill must be a regular file inside the project");
    }
    let text = std::fs::read_to_string(&file)?.replace("\r\n", "\n");
    let (header, body) = text
        .strip_prefix("+++\n")
        .and_then(|s| s.split_once("\n+++\n"))
        .context("expected +++ TOML header with lenses in SKILL.md")?;
    let header: Header = toml::from_str(header)?;
    if header.lenses.is_empty() || body.trim().is_empty() {
        bail!("a council skill requires lenses and instructions");
    }
    Ok(Skill {
        lenses: header.lenses,
        instructions: body.trim().into(),
        ignored_override: false,
        source: path.display().to_string(),
    })
}

#[test]
fn trusted_primary_policy_can_authorize_an_override_without_a_ref() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let dir = root.join(".midas/skills/research");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), "+++\nlenses=['arch']\n+++\ncustom").unwrap();
    let mut policy = LoadedShared {
        config: Default::default(),
        source: "primary".into(),
        trusted: true,
        base_ref: None,
        warnings: vec![],
    };
    policy
        .config
        .review
        .allow_skill_overrides
        .push("research".into());
    assert_eq!(
        load(&root, &policy, "research").unwrap().instructions,
        "custom"
    );
    policy.trusted = false;
    assert!(load(&root, &policy, "research").unwrap().ignored_override);
}
