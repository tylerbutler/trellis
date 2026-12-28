//! `trellis ci pack` and `trellis ci unpack` — hand files built by the
//! `ci.qualify` workflow to the job that publishes them.
//!
//! The inventory names the commit the files were built from and every file's
//! digest. Unpacking checks all of it before the first write, and never
//! replaces a tracked file, so what is published is the release commit plus
//! exactly the files `ci.qualify.artifact_paths` allows.

use crate::git::{git_stdout, slash_path};
use crate::workspace::Workspace;
use anyhow::{Context, Result, bail, ensure};
use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

const INVENTORY: &str = "trellis-artifact.json";
const FILES: &str = "files";
const SCHEMA: &str = "trellis.ci_artifact/1";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
struct Inventory {
    schema: String,
    /// The commit the files were built from.
    revision: String,
    /// By path relative to the workspace root.
    files: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
struct Entry {
    sha256: String,
    /// Uploading an artifact drops file modes.
    executable: bool,
}

pub fn pack(workspace: &Workspace, out: &Path) -> Result<()> {
    let root = &workspace.root;
    let patterns = Patterns::new(workspace)?;
    let changed = git_stdout(root, &["status", "--porcelain", "--untracked-files=no"])?;
    ensure!(
        changed.trim().is_empty(),
        "tracked files differ from HEAD, so the artifact would not describe a commit:\n{changed}"
    );
    if out.exists() && std::fs::read_dir(out)?.next().is_some() {
        bail!("{} is not empty", out.display());
    }
    // Collected before the output exists, in case it is inside the workspace.
    let files = walk(root, |path| patterns.matches(path))?;
    patterns.check(files.keys())?;
    refuse_tracked(root, files.keys())?;

    let mut inventory = Inventory {
        schema: SCHEMA.to_string(),
        revision: head(root)?,
        files: BTreeMap::new(),
    };
    for (path, executable) in files {
        let target = out.join(FILES).join(&path);
        copy(&root.join(&path), &target)?;
        let sha256 = sha256(&target)?;
        inventory.files.insert(path, Entry { sha256, executable });
    }
    std::fs::write(
        out.join(INVENTORY),
        serde_json::to_string_pretty(&inventory)? + "\n",
    )?;
    crate::status!(
        "{} {} files from {}",
        crate::term::ok("packed"),
        inventory.files.len(),
        inventory.revision
    );
    Ok(())
}

pub fn unpack(workspace: &Workspace, dir: &Path) -> Result<()> {
    let root = &workspace.root;
    let patterns = Patterns::new(workspace)?;
    let path = dir.join(INVENTORY);
    let text = std::fs::read_to_string(&path).with_context(|| {
        format!(
            "cannot read {}; create the artifact with `trellis ci pack`",
            path.display()
        )
    })?;
    let inventory: Inventory =
        serde_json::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
    ensure!(
        inventory.schema == SCHEMA,
        "unsupported artifact schema `{}`",
        inventory.schema
    );
    let head = head(root)?;
    ensure!(
        inventory.revision == head,
        "the artifact was built from {}, but this checkout is {head}",
        inventory.revision
    );

    let listed: BTreeSet<&String> = inventory.files.keys().collect();
    let files = walk(&dir.join(FILES), |_| true)?;
    let present: BTreeSet<&String> = files.keys().collect();
    if let Some(path) = listed.symmetric_difference(&present).next() {
        bail!("`{path}` is not in both the artifact and its inventory");
    }
    patterns.check(inventory.files.keys())?;
    refuse_tracked(root, inventory.files.keys())?;
    let canonical = root.canonicalize()?;
    for (path, entry) in &inventory.files {
        ensure!(
            sha256(&dir.join(FILES).join(path))? == entry.sha256,
            "`{path}` does not match its recorded SHA-256"
        );
        let target = root.join(path);
        ensure!(
            target.symlink_metadata().is_err(),
            "`{path}` already exists in the checkout"
        );
        // An existing parent must not lead out through a symbolic link.
        let parent = target
            .ancestors()
            .skip(1)
            .find(|parent| parent.exists())
            .context("no parent directory")?;
        let relative = parent.strip_prefix(root)?;
        ensure!(
            parent.canonicalize()? == canonical.join(relative),
            "`{path}` would be written through a symbolic link"
        );
    }

    for (path, entry) in &inventory.files {
        let target = root.join(path);
        copy(&dir.join(FILES).join(path), &target)?;
        set_executable(&target, entry.executable)?;
    }
    crate::status!(
        "{} {} files built from {head}",
        crate::term::ok("unpacked"),
        inventory.files.len()
    );
    Ok(())
}

/// `ci.qualify.artifact_paths`: both what may be handed over and what must be.
struct Patterns(Vec<GlobMatcher>);

impl Patterns {
    fn new(workspace: &Workspace) -> Result<Self> {
        let paths = workspace
            .config
            .ci
            .as_ref()
            .and_then(|ci| ci.qualify.as_ref())
            .map(|qualify| qualify.artifact_paths.as_slice())
            .unwrap_or_default();
        ensure!(
            !paths.is_empty(),
            "`ci.qualify.artifact_paths` lists no files to hand over"
        );
        Ok(Self(
            paths
                .iter()
                .map(|path| {
                    Ok(GlobBuilder::new(path)
                        .literal_separator(true)
                        .build()?
                        .compile_matcher())
                })
                .collect::<Result<_>>()?,
        ))
    }

    fn matches(&self, path: &str) -> bool {
        self.0.iter().any(|pattern| pattern.is_match(path))
    }

    /// Nothing outside the patterns, and no pattern without a file.
    fn check<'a>(&self, paths: impl Iterator<Item = &'a String> + Clone) -> Result<()> {
        for path in paths.clone() {
            let plain = Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(name) if name != ".git"));
            ensure!(
                plain && self.matches(path),
                "`{path}` is not allowed by `ci.qualify.artifact_paths`"
            );
        }
        for pattern in &self.0 {
            ensure!(
                paths.clone().any(|path| pattern.is_match(path)),
                "no file matches `{}` in `ci.qualify.artifact_paths`",
                pattern.glob()
            );
        }
        Ok(())
    }
}

/// Wanted regular files below `root` by relative path, and whether each is
/// executable. Anything wanted that is not a regular file is an error.
fn walk(root: &Path, wanted: impl Fn(&str) -> bool) -> Result<BTreeMap<String, bool>> {
    let mut files = BTreeMap::new();
    for entry in ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build()
    {
        let entry = entry?;
        let path = slash_path(entry.path().strip_prefix(root)?);
        let kind = entry.file_type().context("unknown file type")?;
        if kind.is_dir() || !wanted(&path) {
            continue;
        }
        ensure!(kind.is_file(), "`{path}` is not a regular file");
        files.insert(path, is_executable(&entry.metadata()?));
    }
    Ok(files)
}

fn refuse_tracked<'a>(root: &Path, paths: impl Iterator<Item = &'a String>) -> Result<()> {
    let tracked = git_stdout(root, &["ls-files", "-z"])?;
    let tracked: BTreeSet<&str> = tracked.split('\0').collect();
    for path in paths {
        ensure!(
            !tracked.contains(path.as_str()),
            "`{path}` is tracked; an artifact can only add files to the release commit"
        );
    }
    Ok(())
}

fn head(root: &Path) -> Result<String> {
    Ok(git_stdout(root, &["rev-parse", "HEAD"])?.trim().to_string())
}

fn copy(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to.parent().context("no parent directory")?)?;
    std::fs::copy(from, to)
        .with_context(|| format!("cannot copy {} to {}", from.display(), to.display()))?;
    Ok(())
}

pub(super) fn sha256(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    let mut file =
        std::fs::File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    std::io::copy(&mut file, &mut HashWriter(&mut hash))?;
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

struct HashWriter<'a>(&'a mut Sha256);

impl std::io::Write for HashWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(unix)]
fn is_executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn set_executable(path: &Path, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_: &Path, _: bool) -> Result<()> {
    Ok(())
}
