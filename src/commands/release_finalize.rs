//! `trellis release handoff` and `trellis release finalize` — the two sides of
//! a `ci.finalize` workflow.
//!
//! The handoff names what was published, with digests read back from Hex, so a
//! rerun describes the original upload rather than a rebuild. Finalizing keeps
//! the workflow's evidence on each GitHub Release together with a record that
//! `release status` requires: a tag alone does not show that signing finished.

use super::ci_artifact::sha256;
use super::tag::{self, CreateOptions, PackageReleaseOptions};
use crate::git::git_stdout;
use crate::github::GitHubClient;
use crate::github::release::FINALIZATION_RECORD;
use crate::hex::HexClient;
use crate::json::{FinalizationRecord, HandoffPackage, MissingRelease, ReleaseHandoffDocument};
use crate::tools;
use crate::workspace::{Member, Workspace};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub fn handoff(workspace: &Workspace, github_output: bool) -> Result<()> {
    let github = GitHubClient::for_repo(&workspace.root)?;
    let document = ReleaseHandoffDocument {
        schema: ReleaseHandoffDocument::SCHEMA.to_string(),
        packages: pending(workspace, &github)?
            .into_iter()
            .map(|member| describe(workspace, member))
            .collect::<Result<_>>()?,
    };
    if github_output {
        println!("packages={}", serde_json::to_string(&document.packages)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&document)?);
    }
    Ok(())
}

/// Released packages whose GitHub Release is not finished. A moving tag that
/// is merely behind needs no new evidence.
fn pending<'a>(workspace: &'a Workspace, github: &GitHubClient) -> Result<Vec<&'a Member>> {
    let names: BTreeSet<&str> = tag::outstanding(workspace, Some(github))?
        .into_iter()
        .filter(|entry| entry.missing != MissingRelease::SeriesTag)
        .map(|entry| entry.name)
        .collect();
    Ok(workspace
        .members
        .iter()
        .filter(|member| names.contains(member.name.as_str()))
        .collect())
}

fn describe(workspace: &Workspace, member: &Member) -> Result<HandoffPackage> {
    let (name, version) = (&member.name, member.version());
    let sha256 = if member.publishes_to_hex() {
        let hex = HexClient::from_env();
        let release = tools::with_retry(
            &workspace.config.publish.retry,
            &format!("read {name} {version} from Hex"),
            || hex.release(name, version),
        )
        .with_context(|| format!("{name} {version} is not public on Hex"))?;
        Some(release.checksum.to_ascii_lowercase())
    } else {
        None
    };
    Ok(HandoffPackage {
        name: name.clone(),
        version: version.to_string(),
        tag: workspace.config.exact_tag(name, version),
        sha256,
    })
}

/// `packages` is the handoff the finalize workflow received; `evidence` holds
/// one directory of files per package.
pub fn finalize(workspace: &Workspace, packages: &str, evidence: &Path) -> Result<()> {
    let packages: Vec<HandoffPackage> =
        serde_json::from_str(packages).context("--packages is not a release handoff")?;
    ensure!(!packages.is_empty(), "the release handoff is empty");
    let github = GitHubClient::for_repo(&workspace.root)?;

    // Everything is checked before the first tag.
    let mut names = BTreeSet::new();
    for package in &packages {
        ensure!(
            names.insert(package.name.as_str()),
            "the handoff lists `{}` twice",
            package.name
        );
        let index = workspace
            .member_index(&package.name)
            .with_context(|| format!("unknown package `{}`", package.name))?;
        let current = describe(workspace, &workspace.members[index])?;
        ensure!(
            *package == current,
            "`{}` changed after the handoff; rerun the release",
            package.name
        );
    }
    for member in pending(workspace, &github)? {
        ensure!(
            names.contains(member.name.as_str()),
            "`{}` was released but is not in the handoff",
            member.name
        );
    }
    let mut files = read_evidence(evidence, &names)?;

    let revision = git_stdout(&workspace.root, &["rev-parse", "HEAD"])?;
    let records = tempfile::tempdir()?;
    let mut releases = Vec::new();
    for package in packages {
        let mut assets = files.remove(&package.name).unwrap_or_default();
        let record = FinalizationRecord {
            schema: FinalizationRecord::SCHEMA,
            revision: revision.trim(),
            evidence: assets
                .iter()
                .map(|path| Ok((file_name(path)?, sha256(path)?)))
                .collect::<Result<_>>()?,
            package: &package,
        };
        let path = records.path().join(&package.name).join(FINALIZATION_RECORD);
        std::fs::create_dir_all(path.parent().context("no parent directory")?)?;
        std::fs::write(&path, serde_json::to_string_pretty(&record)? + "\n")?;
        assets.push(path);
        releases.push(PackageReleaseOptions {
            package: package.name,
            assets,
            draft: false,
            replace_assets: false,
        });
    }
    for release in &releases {
        tag::create_package_release(workspace, false, release)?;
    }
    // Moving tags, and Latest.
    tag::create(
        workspace,
        &CreateOptions {
            push: true,
            github_release: true,
            dry_run: false,
            force: None,
            release: None,
        },
    )
}

fn read_evidence(dir: &Path, names: &BTreeSet<&str>) -> Result<BTreeMap<String, Vec<PathBuf>>> {
    let mut found = BTreeMap::new();
    for path in entries(dir)? {
        let name = file_name(&path)?;
        ensure!(
            names.contains(name.as_str()),
            "evidence `{name}` does not name a package in the handoff"
        );
        let files = entries(&path)?;
        for file in &files {
            ensure!(
                file.symlink_metadata()?.is_file(),
                "evidence `{}` is not a regular file",
                file.display()
            );
            if file_name(file)? == FINALIZATION_RECORD {
                bail!("evidence cannot use the reserved name `{FINALIZATION_RECORD}`");
            }
        }
        if !files.is_empty() {
            found.insert(name, files);
        }
    }
    for name in names {
        ensure!(found.contains_key(*name), "no evidence for `{name}`");
    }
    Ok(found)
}

fn entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = std::fs::read_dir(dir)
        .with_context(|| format!("cannot read evidence directory {}", dir.display()))?
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

fn file_name(path: &Path) -> Result<String> {
    Ok(path
        .file_name()
        .and_then(|name| name.to_str())
        .context("evidence must have UTF-8 file names")?
        .to_string())
}
