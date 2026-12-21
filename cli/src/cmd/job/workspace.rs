//! Local Git only. Use flow's worktree primitives without its fetch, env or data setup.
use super::{Brief, Job, Permission};
use crate::agent::config::{self, Env, Settings};
use crate::flow::{
    config as flow, git,
    instance::{Instance, Repo},
};
use anyhow::{bail, ensure, Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub(super) fn git_cmd(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("--no-optional-locks");
    cmd
}

pub(super) fn git(root: &Path, args: &[&str]) -> Result<String> {
    git_output(git_cmd(root), args)
}

fn git_output(cmd: Command, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8(git_bytes(cmd, args)?)?
        .trim_end_matches('\n')
        .to_owned())
}

pub(super) fn git_bytes(mut cmd: Command, args: &[&str]) -> Result<Vec<u8>> {
    let out = cmd.args(args).output()?;
    ensure!(
        out.status.success(),
        "git {} failed: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

pub(super) fn branch(path: &Path) -> Result<String> {
    git(path, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .context("job requires a checked-out branch")
}

/// Resolve a real branch, then read its policy by immutable commit ID. Never use
/// the job checkout's trunk declaration, even when that checkout already exists.
pub(super) fn policy(repo: &Repo, project: &Path) -> Result<(String, config::LoadedShared)> {
    let primary = &repo.main_worktree;
    let mut shared = config::load_shared(&primary.join(project))?;
    let rel = project
        .join("midas.toml")
        .to_string_lossy()
        .replace('\\', "/");
    let base = shared
        .base_ref
        .as_deref()
        .context("jobs need a local policy trunk ref")?;
    let reference = if base.starts_with("origin/") {
        format!("refs/remotes/{base}")
    } else {
        format!("refs/heads/{base}")
    };
    let sha = git(
        primary,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
    )?;
    let text = git(primary, &["show", &format!("{sha}:{rel}")])
        .context("base branch must contain midas.toml")?;
    shared.config = config::parse_shared(&text)?;
    shared.source = format!("{reference}@{sha}:{rel}");
    Ok((sha, shared))
}

pub(super) fn local(repo: &Repo, project: &Path, env: &Env) -> Result<config::LoadedLocal> {
    let primary = repo.main_worktree.join(project);
    ensure!(
        primary.canonicalize()? == primary,
        "invalid primary project path"
    );
    let candidates = config::local_candidates(&primary, env);
    for file in &candidates {
        if let Ok(rel) = file.strip_prefix(&repo.main_worktree) {
            ensure!(
                git(
                    &repo.main_worktree,
                    &[
                        "ls-files",
                        "--",
                        rel.to_str().context("non-UTF8 config path")?
                    ]
                )?
                .is_empty(),
                "tracked midas.local.toml is not personal config"
            );
        }
    }
    config::load_local(&candidates)
}

pub(super) fn settings(
    repo: &Repo,
    project: &Path,
    env: &Env,
    shared: config::LoadedShared,
) -> Result<Settings> {
    let local = local(repo, project, env)?;
    let detection = config::detect_machine(&local.config, env);
    Ok(Settings::resolve(shared, local, detection))
}

pub(super) fn validate_config(root: &Path, project: &Path) -> Result<()> {
    let path = root.join(project);
    ensure!(path.canonicalize()? == path, "invalid job project path");
    // Validate the branch policy for syntax only. Its commands are never used.
    if path.join("midas.toml").try_exists()? {
        config::parse_shared(&fs::read_to_string(path.join("midas.toml"))?)?;
    }
    ensure!(
        git(&path, &["ls-files", "--", "midas.local.toml"])?.is_empty(),
        "tracked midas.local.toml is not personal config"
    );
    Ok(())
}

pub(super) fn local_state(job: &Job) -> Result<String> {
    let mut state =
        crate::agent::exec::local_state(&job.worktree).context("cannot inspect local files")?;
    if !job.project.as_os_str().is_empty() {
        state.push_str(
            &crate::agent::exec::local_state(&job.worktree.join(&job.project))
                .context("cannot inspect project files")?,
        );
    }
    Ok(state)
}

pub(super) fn check_local(job: &Job) -> Result<()> {
    if let Some(before) = &job.local_state {
        ensure!(
            *before == local_state(job)?,
            "protected .env, .env.local or midas.local.toml changed; restore before resuming"
        );
    }
    Ok(())
}

pub(super) fn locate(
    mut repo: Repo,
    name: &str,
    siblings: &[PathBuf],
) -> Result<(Repo, Option<PathBuf>)> {
    ensure!(!name.starts_with('-') && !name.is_empty(), "invalid branch");
    git(
        &repo.toplevel,
        &["check-ref-format", &format!("refs/heads/{name}")],
    )?;
    // A global config must never redirect unrelated projects to another clone.
    let roots = if siblings
        .iter()
        .any(|p| p.canonicalize().ok().as_ref() == Some(&repo.main_worktree))
    {
        siblings.to_vec()
    } else {
        vec![repo.main_worktree.clone()]
    };
    for root in roots {
        let other = Repo::at(&root)?;
        if let Some(path) = git::worktree_of_branch(&other.main_worktree, name) {
            let path = path
                .canonicalize()
                .context("registered worktree is missing")?;
            ensure!(branch(&path)? == name, "worktree branch changed");
            return Ok((other, Some(path)));
        }
        ensure!(
            !other.load()?.instances.iter().any(|i| i.branch == name),
            "flow instance for {name} disagrees with Git; inspect midas flow instances"
        );
        if other.common_dir == repo.common_dir {
            repo = other;
        }
    }
    Ok((repo, None))
}

pub(super) fn new_path(repo: &Repo, name: &str) -> Result<PathBuf> {
    let slug = flow::slugify(name).replace('_', "-");
    flow::validate_slug(&slug)?;
    let root = &repo.main_worktree;
    let path = root
        .parent()
        .context("missing worktree parent")?
        .join(format!("{}-{slug}", repo.project()));
    Ok(path)
}

pub(super) struct Created {
    instance: Instance,
    new_tip: Option<String>,
}

impl Created {
    pub fn rollback(self, repo: &Repo) -> Result<()> {
        let instance = self.instance;
        ensure!(
            branch(&instance.path)? == instance.branch,
            "checkout branch changed during setup"
        );
        remove_checkout(
            repo,
            &instance.path,
            &instance.branch,
            self.new_tip,
            Some(&instance),
        )
    }
}

/// The caller holds the per-path checkout lock, including during Git hooks.
pub(super) fn create(
    repo: &Repo,
    name: &str,
    base: &str,
    state: &Path,
    project: &Path,
    path: &Path,
) -> Result<Created> {
    let slug = flow::slugify(name).replace('_', "-");
    let root = &repo.main_worktree;
    ensure!(
        !path.try_exists()? && !state.starts_with(path),
        "worktree path is occupied or contains state: {}",
        path.display()
    );
    repo.load()?.add(&slug, path, name)?;
    let mut new_tip = None;
    let reference = format!("refs/heads/{name}");

    let remote = format!("origin/{name}");
    if git(root, &["show-ref", "--verify", "--quiet", &reference]).is_ok() {
        git::worktree_add_existing(root, path, name, None)?;
    } else if let Ok(sha) = git(
        root,
        &[
            "show-ref",
            "--verify",
            "--hash",
            &format!("refs/remotes/{remote}"),
        ],
    ) {
        git::worktree_add_existing(root, path, name, Some(&remote))?;
        new_tip = Some(sha);
    } else {
        git::worktree_add(root, path, name, base)?;
        new_tip = Some(base.to_owned());
    }
    let result =
        validate_config(path, project).and_then(|()| repo.update(|reg| reg.add(&slug, path, name)));
    match result {
        Ok(instance) => Ok(Created { instance, new_tip }),
        Err(error) => {
            remove_checkout(repo, path, name, new_tip, None)
                .with_context(|| format!("{error:#}; could not roll back {}", path.display()))?;
            Err(error)
        }
    }
}

fn remove_checkout(
    repo: &Repo,
    path: &Path,
    name: &str,
    new_tip: Option<String>,
    registered: Option<&Instance>,
) -> Result<()> {
    let root = &repo.main_worktree;
    // Never force removal of a dirty checkout. Only unregister the instance we added.
    git::worktree_remove(root, path)?;
    if let Some(ours) = registered {
        repo.update(|reg| {
            reg.instances.retain(|i| i != ours);
            Ok(())
        })?;
    }
    if let Some(tip) = new_tip {
        let reference = format!("refs/heads/{name}");
        let checkouts = git(root, &["worktree", "list", "--porcelain"])?;
        if !checkouts
            .lines()
            .any(|l| l == format!("branch {reference}"))
        {
            git(root, &["update-ref", "-d", &reference, &tip])?;
        }
    }
    Ok(())
}

pub(super) fn validate(job: &Job) -> Result<()> {
    let path = &job.worktree;
    let repo = Repo::at(path)?;
    ensure!(
        repo.toplevel == *path
            && repo.main_worktree == job.repository
            && branch(path)? == job.branch,
        "job worktree or branch changed"
    );
    ensure!(
        job.permission == Permission::ReadOnly || !repo.is_main(),
        "refusing a writing job in the primary checkout"
    );
    ensure!(
        git(path, &["rev-parse", "HEAD"])? == job.base_sha,
        "job HEAD changed; jobs must leave changes uncommitted"
    );
    Ok(())
}

pub(super) fn allowed(brief: &Brief) -> Result<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for pat in &brief.allowed_paths {
        ensure!(
            !pat.is_empty()
                && !Path::new(pat).is_absolute()
                && !pat.split('/').any(|p| p == ".." || p == ".")
                && !pat.contains('\\'),
            "invalid allowed path {pat:?}"
        );
        let pat = if pat.ends_with('/') {
            format!("{pat}**")
        } else {
            pat.clone()
        };
        set.add(GlobBuilder::new(&pat).literal_separator(true).build()?);
    }
    Ok(set.build()?)
}

// Keep new blobs and trees with the attempt. Read the repository only as an alternate.
fn snapshot_cmd(job: &Job, dir: &Path) -> Result<Command> {
    let objects = dir.join("objects");
    super::store::private_dir(&objects)?;
    let alternate = git(
        &job.worktree,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ],
    )?;
    let mut cmd = git_cmd(&job.worktree);
    cmd.env("GIT_OBJECT_DIRECTORY", objects).env(
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        std::env::join_paths([alternate])?,
    );
    Ok(cmd)
}

/// Construct the prospective commit tree from tracked and nonignored untracked
/// files. Use a private index so the user's staging area is never disturbed.
pub(super) fn tree(job: &Job, dir: &Path) -> Result<String> {
    let root = &job.worktree;
    ensure!(
        git(root, &["ls-files", "-u", "-z"])?.is_empty(),
        "unmerged files in job checkout"
    );
    let index = dir.join("snapshot.index");
    let run = |args: &[&str]| -> Result<String> {
        let out = snapshot_cmd(job, dir)?
            .env("GIT_INDEX_FILE", &index)
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "snapshot {} failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(String::from_utf8(out.stdout)?.trim().into())
    };
    run(&["read-tree", &job.base_sha])?;
    run(&["add", "-A", "--", "."])?;
    let result = run(&["write-tree"])?;
    fs::remove_file(index)?;
    Ok(result)
}

fn write_patch(job: &Job, dir: &Path, result: &str, patch: &Path) -> Result<()> {
    let status = snapshot_cmd(job, dir)?
        .args([
            "diff",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--no-renames",
            &job.base_sha,
            result,
            "--",
        ])
        .stdout(Stdio::from(File::create(patch)?))
        .status()?;
    ensure!(status.success(), "could not write job patch");
    Ok(())
}

pub(super) fn require_clean(job: &Job) -> Result<()> {
    ensure!(
        git_bytes(
            git_cmd(&job.worktree),
            &["status", "--porcelain", "-z", "--untracked-files=all"]
        )?
        .is_empty(),
        "restore the original clean worktree and index before resuming a read-only job"
    );
    Ok(())
}

/// Keep evidence separate from the patch and tree used to authorize resume.
pub(super) fn record_violation(job: &Job, dir: &Path) -> Result<()> {
    let result = tree(job, dir)?;
    write_patch(job, dir, &result, &dir.join("violation.patch"))?;
    let staged = git_bytes(
        git_cmd(&job.worktree),
        &[
            "diff",
            "--cached",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            &job.base_sha,
            "--",
        ],
    )?;
    if !staged.is_empty() {
        fs::write(dir.join("violation-index.patch"), staged)?;
    }
    Ok(())
}

/// Bound the read, authenticate the original bytes, and pass those same bytes
/// to the reviewer. Never reopen the file between verification and decoding.
pub(super) fn review_patch(job: &Job, dir: &Path) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(dir.join("changes.patch"))?
        .take(crate::agent::council::MAX_DIFF_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= crate::agent::council::MAX_DIFF_BYTES,
        "review diff exceeds 1 MiB"
    );
    let digest = format!("{:x}", Sha256::digest(&bytes));
    ensure!(
        job.patch_sha256.as_ref() == Some(&digest),
        "changes.patch digest mismatch"
    );
    Ok(bytes)
}

pub(super) fn snapshot(job: &mut Job, dir: &Path, adopted: bool) -> Result<()> {
    let result = tree(job, dir)?;
    let root = &job.worktree;
    if job.permission == Permission::ReadOnly {
        ensure!(
            result == git(root, &["rev-parse", &format!("{}^{{tree}}", job.base_sha)])?,
            "worktree changed during read-only snapshot"
        );
    }
    let names = git_output(
        snapshot_cmd(job, dir)?,
        &[
            "diff",
            "--no-renames",
            "--name-only",
            "-z",
            &job.base_sha,
            &result,
            "--",
        ],
    )?;
    let filename = if adopted {
        format!("adopted-{result}.patch")
    } else {
        "changes.patch".to_owned()
    };
    let patch = dir.join(&filename);
    write_patch(job, dir, &result, &patch)?;
    fs::copy(&patch, dir.parent().unwrap().join("changes.patch"))?;
    let mut hash = Sha256::new();
    std::io::copy(&mut File::open(&patch)?, &mut hash)?;
    job.patch_file = Some(filename);
    job.patch_sha256 = Some(format!("{:x}", hash.finalize()));
    job.result_tree = Some(result);
    // Also count staged-only edits hidden by a different working copy.
    let staged = git(
        root,
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--name-only",
            "-z",
            &job.base_sha,
            "--",
        ],
    )?;
    job.changed_paths = names
        .split_terminator('\0')
        .chain(staged.split_terminator('\0'))
        .map(str::to_owned)
        .collect();
    job.changed_paths.sort();
    job.changed_paths.dedup();
    let allowed = allowed(&job.brief)?;
    job.scope_drift = job
        .changed_paths
        .iter()
        .filter(|name| !allowed.is_match(name))
        .cloned()
        .collect();
    Ok(())
}

pub(super) fn index_digest(job: &Job) -> Result<String> {
    let index = git_bytes(git_cmd(&job.worktree), &["ls-files", "--stage", "-z"])?;
    Ok(format!("{:x}", Sha256::digest(index)))
}

pub(super) fn unchanged(job: &Job, dir: &Path) -> Result<()> {
    validate(job)?;
    if let Some(index) = &job.pending_review_index {
        ensure!(
            *index == index_digest(job)?,
            "index changed since verification"
        );
    }
    if job.permission == Permission::ReadOnly {
        require_clean(job)?;
    }
    if Some(tree(job, dir)?) != job.result_tree {
        bail!("worktree changed since the checkpoint");
    }
    Ok(())
}
