use crate::git::{git_stdout, git_with_identity, ls_remote_commit};
use crate::github::{GitHubClient, ReleasePr};
use crate::workspace::Workspace;
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::path::Path;

const MARKER: &str = "Trellis-Lockfile-Base: ";
const TREE_MARKER: &str = "Trellis-Lockfile-Tree: ";
const TITLE: &str = "chore: refresh Gleam lockfiles";

struct Destination<'a> {
    base: &'a str,
    branch: &'a str,
    reference: String,
    expected: Option<String>,
    pending: Option<ReleasePr>,
    github: GitHubClient,
}

impl Destination<'_> {
    fn check(&self, root: &Path) -> Result<()> {
        if ls_remote_commit(root, "origin", &self.reference)? != self.expected {
            bail!("lockfile branch changed during preparation; retry");
        }
        if let Some(pr) = &self.pending {
            self.github.check_open_pr(pr, self.branch, self.base)?;
        }
        Ok(())
    }

    fn publish(&self, root: &Path, base_commit: &str) -> Result<()> {
        self.check(root)?;
        let tree = git_stdout(root, &["write-tree"])?;
        if let Some(previous) = &self.expected
            && git_stdout(root, &["rev-parse", &format!("{previous}^{{tree}}")])? == tree
            && !git_stdout(
                root,
                &["rev-list", "-n", "1", previous, "--not", base_commit],
            )?
            .trim()
            .is_empty()
        {
            if self.pending.is_some() {
                crate::status!("lockfile PR is unchanged");
                return Ok(());
            }
        } else {
            git_with_identity(
                root,
                &[
                    "commit",
                    "-m",
                    TITLE,
                    "-m",
                    &format!("{MARKER}{base_commit}\n{TREE_MARKER}{}", tree.trim()),
                ],
            )?;
            owned_destination(root, "HEAD").context(
                "lockfile commit changed while running commit hooks; no candidate was pushed",
            )?;
            self.check(root)?;
            let lease = format!(
                "--force-with-lease={}:{}",
                self.reference,
                self.expected.as_deref().unwrap_or(""),
            );
            git_stdout(
                root,
                &[
                    "push",
                    &lease,
                    "origin",
                    &format!("HEAD:{}", self.reference),
                ],
            )?;
        }
        let body = format!("Refresh native Gleam lockfiles from `{base_commit}`.\n");
        let result = (|| {
            if let Some(pr) = &self.pending {
                let head = git_stdout(root, &["rev-parse", "HEAD"])?;
                self.github
                    .wait_for_pushed_pr(pr, head.trim(), self.branch, self.base)?;
                self.github.update_pr(pr.number, TITLE, &body)
            } else {
                self.github
                    .create_pr(self.base, self.branch, TITLE, &body)
                    .map(|_| ())
            }
        })();
        result.with_context(|| {
            format!("lockfile branch `{}` was pushed, but PR finalization failed; retry after checking its state", self.branch)
        })?;
        crate::status!("lockfile PR is ready");
        Ok(())
    }
}

fn owned_destination(root: &Path, revision: &str) -> Result<()> {
    let message = git_stdout(root, &["show", "-s", "--format=%B", revision])?;
    let bases = message
        .lines()
        .filter_map(|line| line.strip_prefix(MARKER))
        .collect::<Vec<_>>();
    let parents = git_stdout(root, &["rev-list", "--parents", "-n", "1", revision])?;
    let parents = parents.split_whitespace().collect::<Vec<_>>();
    let trees = message
        .lines()
        .filter_map(|line| line.strip_prefix(TREE_MARKER))
        .collect::<Vec<_>>();
    let actual_tree = git_stdout(root, &["show", "-s", "--format=%T", revision])?;
    if bases.len() != 1
        || parents.len() != 2
        || bases[0] != parents[1]
        || trees.as_slice() != [actual_tree.trim()]
    {
        bail!(
            "destination is not a trellis lockfile commit; preserve it and choose another --branch"
        );
    }
    Ok(())
}

fn lockfiles(workspace: &Workspace, checkout: &Path) -> Result<BTreeSet<String>> {
    workspace
        .members
        .iter()
        .map(|member| {
            let path = member.path.join("manifest.toml");
            if !member.path.canonicalize()?.starts_with(checkout) {
                bail!("lockfile package is outside the checkout");
            }
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if !metadata.file_type().is_file() => {
                    bail!("native lockfile must be a regular file: {}", path.display());
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            let relative = path
                .strip_prefix(checkout)?
                .to_str()
                .context("lockfile path must be UTF-8")?;
            Ok(relative.replace(std::path::MAIN_SEPARATOR, "/"))
        })
        .collect()
}

fn prepare(
    workspace: &Workspace,
    checkout: &Path,
    base_commit: &str,
    destination: &Destination<'_>,
    command: Option<&str>,
) -> Result<()> {
    let allowed = lockfiles(workspace, checkout)?;
    super::refresh(workspace, None)?;
    lockfiles(workspace, checkout)?;
    let tracked = git_stdout(checkout, &["diff", "HEAD", "--name-only", "-z"])?;
    let untracked = git_stdout(
        checkout,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    let changed = tracked
        .split('\0')
        .chain(untracked.split('\0'))
        .filter(|path| !path.is_empty())
        .collect::<BTreeSet<_>>();
    if changed.iter().any(|path| !allowed.contains(*path)) {
        bail!("dependency refresh changed files outside native lockfiles");
    }
    if changed.is_empty() {
        crate::status!("native lockfiles are unchanged");
        return Ok(());
    }
    if let Some(command) = command {
        crate::commands::release::run_prepare_command(workspace, command)?;
    }
    git_stdout(checkout, &["add", "-A"])?;
    if git_stdout(checkout, &["write-tree"])?
        == git_stdout(checkout, &["rev-parse", &format!("{base_commit}^{{tree}}")])?
    {
        return Ok(());
    }
    destination.publish(checkout, base_commit)
}

pub fn run(workspace: &Workspace, base: &str, branch: &str, command: Option<&str>) -> Result<bool> {
    workspace.refuse_under_adapter("lockfile pr")?;
    let root =
        crate::git::repo_root(&workspace.root).context("lockfile pr requires a Git checkout")?;
    if !git_stdout(&root, &["status", "--porcelain"])?
        .trim()
        .is_empty()
    {
        bail!("working tree is not clean; commit or stash before `trellis lockfile pr`");
    }
    git_stdout(&root, &["check-ref-format", "--branch", base])?;
    git_stdout(&root, &["check-ref-format", "--branch", branch])?;
    if base == branch || branch == "release/pending" {
        bail!("lockfile branch must differ from the base and release/pending");
    }
    let base_commit = git_stdout(
        &root,
        &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
    )?;
    let base_commit = base_commit.trim();
    let reference = format!("refs/heads/{branch}");
    let expected = ls_remote_commit(&root, "origin", &reference)?;
    let github = GitHubClient::for_repo(&root)?;
    let pending = github.find_open_pr(branch, base)?;
    if let Some(pr) = &pending
        && expected.as_deref() != Some(&pr.head)
    {
        bail!("lockfile branch differs from the selected PR head; retry");
    }
    if let Some(previous) = &expected {
        git_stdout(&root, &["fetch", "--no-tags", "origin", &reference])?;
        owned_destination(&root, previous)?;
    }
    let destination = Destination {
        base,
        branch,
        reference,
        expected,
        pending,
        github,
    };
    let directory = tempfile::tempdir()?;
    let checkout = directory.path().join("checkout");
    let path = checkout
        .to_str()
        .context("temporary checkout path must be UTF-8")?;
    git_stdout(&root, &["worktree", "add", "--detach", path, base_commit])?;
    let result = (|| {
        let checkout = checkout.canonicalize()?;
        let selected = checkout.join(workspace.root.strip_prefix(&root)?);
        let workspace = Workspace::load(&selected)?;
        prepare(&workspace, &checkout, base_commit, &destination, command)
    })();
    let cleanup = git_stdout(&root, &["worktree", "remove", "--force", path]);
    match (result, cleanup) {
        (Ok(()), Ok(_)) => Ok(true),
        (Err(error), Ok(_)) => Err(error),
        (Ok(()), Err(error)) => Err(error.context("cannot remove temporary lockfile checkout")),
        (Err(error), Err(cleanup)) => {
            bail!("{error:#}; cannot remove temporary lockfile checkout: {cleanup:#}")
        }
    }
}
