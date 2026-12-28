//! `trellis tag` — compare each releasable member's gleam.toml version
//! against existing tags and reconcile the difference, in topological order.
//!
//! A member's `package_tags` list names the tags it maintains, and each entry
//! falls into one of two lifecycles: the `exact` level writes an immutable
//! `exact_tag_format` tag, created once and never touched again, and every
//! series level moves a `series_tag_format` tag to the release commit each
//! time that package releases in the series. An optional repository tag
//! follows one anchor package's manifest version, independently of any
//! package's list. Only immutable tags can carry a GitHub Release.

use crate::config::TagLevel;
use crate::git::{git_output, git_stdout, git_with_identity};
use crate::github::GitHubClient;
use crate::gleam::GleamManifest;
use crate::json::{MissingRelease, OutstandingRelease, TagPlanDocument};
use crate::workspace::{Member, Workspace};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Which tag lifecycle a planned tag belongs to. The serialized names are wire
/// format — see `crate::json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TagKind {
    /// An immutable `tag_format` tag naming one version.
    Exact,
    /// A moving `series_tag_format` tag naming a release series.
    Series,
    /// A moving repository tag whose lifecycle is anchored to one package.
    RepositorySeries,
}

/// The work `tag create` would do for a planned tag, from local state alone.
/// The serialized names are wire format — see `crate::json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TagAction {
    /// The tag does not exist locally.
    Create,
    /// A series tag exists locally but points somewhere other than HEAD.
    Move,
    /// The tag already points where it should; only the remote may need work.
    UpToDate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ForceMode {
    /// Adopt legacy repository aliases without bypassing other safety checks
    Adopt,
}

#[derive(Debug)]
pub struct PlannedTag {
    /// Index into `workspace.members`.
    pub member: usize,
    pub version: String,
    pub tag: String,
    pub kind: TagKind,
    pub action: TagAction,
}

/// Every tag the current versions call for, in topological order, each with
/// the work it needs. A legacy repository-wide package series tag (a
/// `series_tag_format` without `{name}`) is still claimed only once, by the
/// first member that would produce it, so it is moved once rather than once
/// per package.
///
/// A series tag moves only when its own package released — see
/// [`series_tag_is_current`] — so a commit that touches one package does not
/// drag every other package's series tags to it.
///
/// Read-only — no git ref is written and no remote is queried. Pushes supply
/// a fetched snapshot of origin's series tags, which wins over local refs;
/// local previews use local refs.
fn plan_tags(
    workspace: &Workspace,
    force: Option<ForceMode>,
    remote_tags: &HashMap<String, String>,
) -> Result<Vec<PlannedTag>> {
    let existing = git_stdout(&workspace.root, &["tag", "--list"])?;
    let existing: HashSet<&str> = existing
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let mut planned: Vec<PlannedTag> = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();
    let mut claim = |planned: &mut Vec<PlannedTag>, entry: PlannedTag| {
        if claimed.insert(entry.tag.clone()) {
            planned.push(entry);
        }
    };
    for (index, member) in workspace
        .members
        .iter()
        .enumerate()
        .filter(|(_, member)| member.releasable())
    {
        if member.tags.contains(&TagLevel::Exact) {
            let tag = workspace.config.exact_tag(&member.name, member.version());
            let action = if existing.contains(tag.as_str()) {
                TagAction::UpToDate
            } else {
                TagAction::Create
            };
            claim(
                &mut planned,
                PlannedTag {
                    member: index,
                    version: member.version().to_string(),
                    tag,
                    kind: TagKind::Exact,
                    action,
                },
            );
        }
        // A prerelease belongs to no series, and so moves no tag.
        if member.tags.iter().any(|level| level.is_series()) {
            for tag in workspace
                .config
                .series_tags(&member.name, member.version(), &member.tags)
            {
                let revision = match remote_tags.get(&tag) {
                    Some(oid) => Some(oid.as_str()),
                    None => existing.contains(tag.as_str()).then_some(tag.as_str()),
                };
                let action = match revision {
                    None => TagAction::Create,
                    Some(revision) if series_tag_is_current(workspace, member, revision) => {
                        TagAction::UpToDate
                    }
                    Some(_) => TagAction::Move,
                };
                claim(
                    &mut planned,
                    PlannedTag {
                        member: index,
                        version: member.version().to_string(),
                        tag,
                        kind: TagKind::Series,
                        action,
                    },
                );
            }
        }
    }
    if let Some((index, anchor_version, tags)) = repository_series_target(workspace)? {
        for tag in tags {
            reject_repository_tag_package_collision(workspace, &tag)?;
            let anchor = &workspace.members[index];
            let action = if let Some(oid) = remote_tags.get(&tag) {
                repository_series_action(workspace, anchor, &anchor_version, &tag, oid, force)?
            } else if existing.contains(tag.as_str()) {
                repository_series_action(
                    workspace,
                    anchor,
                    &anchor_version,
                    &tag,
                    &format!("refs/tags/{tag}"),
                    force,
                )?
            } else {
                TagAction::Create
            };
            planned.push(PlannedTag {
                member: index,
                version: anchor_version.clone(),
                tag,
                kind: TagKind::RepositorySeries,
                action,
            });
        }
    }
    Ok(planned)
}

/// Does the series tag at `revision` (its name, or origin's tag object)
/// already name `member`'s current version?
///
/// The release signal is the member's manifest version stored at the tag, not
/// the tag's position: a series tag follows its own package's releases, so an
/// unrelated commit — another package's release, a docs change — must not drag
/// it forward. This is the rule the repository tag has always used, applied
/// to package series tags.
///
/// A manifest that cannot be read at the tag (a package that has since moved,
/// or a tag predating it) falls back to moving the tag, which is what trellis
/// did for every series tag before the signal was scoped.
fn series_tag_is_current(
    workspace: &Workspace,
    member: &crate::workspace::Member,
    revision: &str,
) -> bool {
    manifest_version_at_revision(workspace, member, revision)
        .is_ok_and(|version| version == member.version())
}

/// The anchor member's index, its committed (HEAD) version, and the repository
/// tags that version calls for — one per configured series level. `None` when
/// the feature is unconfigured or the anchor is on a prerelease.
fn repository_series_target(workspace: &Workspace) -> Result<Option<(usize, String, Vec<String>)>> {
    let Some(index) = workspace.repository_series_anchor else {
        return Ok(None);
    };
    let anchor = &workspace.members[index];
    let version = manifest_version_at_revision(workspace, anchor, "HEAD")?;
    let tags = workspace.config.repository_tags(&version);
    if tags.is_empty() {
        return Ok(None);
    }
    Ok(Some((index, version, tags)))
}

/// Does `tag` fall inside the exact or series tag namespace of any releasable
/// package, for any version it could ever be released at?
pub fn repository_tag_collides_with_packages(workspace: &Workspace, tag: &str) -> Result<bool> {
    let all_packages = candidates(workspace, |_| true);
    let exact = match_tag_template(
        &all_packages,
        tag,
        &workspace.config.publish.exact_tag_format,
        "{version}",
        |captured| semver::Version::parse(captured).is_ok(),
    )?;
    let series = match_tag_template(
        &all_packages,
        tag,
        &workspace.config.publish.series_tag_format,
        "{series}",
        is_series,
    )?;
    Ok(!exact.is_empty() || !series.is_empty())
}

/// A repository tag must never occupy a package-tag namespace. `doctor`
/// reports the same configuration mistake, but mutating commands defend the
/// immutable package tags even when users have not run it first.
fn reject_repository_tag_package_collision(workspace: &Workspace, tag: &str) -> Result<()> {
    if repository_tag_collides_with_packages(workspace, tag)? {
        bail!(
            "repository tag `{tag}` collides with a package tag namespace; \
             choose a distinct `repository_tag_format`"
        );
    }
    Ok(())
}

fn anchor_manifest_path(workspace: &Workspace, anchor: &Member) -> String {
    let manifest_rel = workspace.manifest_rel();
    if anchor.rel_path == "." {
        manifest_rel.to_string()
    } else {
        format!("{}/{manifest_rel}", anchor.rel_path)
    }
}

/// The committed manifest version, not exact tags, is the repository alias's
/// release signal.
fn manifest_version_at_revision(
    workspace: &Workspace,
    anchor: &crate::workspace::Member,
    revision: &str,
) -> Result<String> {
    let manifest = anchor_manifest_path(workspace, anchor);
    // `./` makes the path relative to the workspace root git runs in, not to
    // the repository root, which differs when the workspace is a subdirectory.
    let object = format!("{revision}:./{manifest}");
    let text = git_stdout(&workspace.root, &["show", &object]).with_context(|| {
        format!("cannot read repository tag anchor manifest `{manifest}` at revision `{revision}`")
    })?;
    let parsed = || -> Result<String> {
        Ok(match workspace.adapter() {
            Some(adapter) => {
                crate::manifest::read_string(&text, adapter.format()?, &adapter.version)?
                    .with_context(|| format!("no `{}` field", adapter.version))?
            }
            None => GleamManifest::parse(&text)?.version,
        })
    };
    parsed().with_context(|| {
        format!("cannot parse repository tag anchor manifest `{manifest}` at revision `{revision}`")
    })
}

fn repository_series_action(
    workspace: &Workspace,
    anchor: &Member,
    anchor_version: &str,
    tag: &str,
    revision: &str,
    force: Option<ForceMode>,
) -> Result<TagAction> {
    let manifest = anchor_manifest_path(workspace, anchor);
    let commit = git_stdout(
        &workspace.root,
        &["rev-parse", "--verify", &format!("{revision}^{{commit}}")],
    )?;
    let commit = commit.trim();
    // Relative to the workspace root, like the `git log` pathspec below; a
    // `--full-tree` lookup would miss it in a workspace below the repo root.
    let path = format!(":(literal){manifest}");
    let entry = git_stdout(
        &workspace.root,
        &["ls-tree", "--name-only", commit, "--", &path],
    )
    .with_context(|| format!("cannot inspect anchor manifest `{manifest}` at tag `{tag}`"))?;
    if entry.is_empty() {
        let context =
            format!("cannot read repository tag anchor manifest `{manifest}` at revision `{tag}`");
        if force != Some(ForceMode::Adopt) {
            bail!(
                "{context}; use --force=adopt only to adopt an ancestor alias that predates this manifest"
            );
        }
        if git_stdout(&workspace.root, &["rev-parse", "--is-shallow-repository"])?.trim() == "true"
        {
            bail!(
                "{context}; cannot prove legacy alias history in a shallow repository; fetch complete history first"
            );
        }
        if !crate::git::is_ancestor(&workspace.root, commit, "HEAD")? {
            bail!("{context}; refusing to adopt `{tag}` because it is not an ancestor of HEAD");
        }
        let history = git_stdout(
            &workspace.root,
            &[
                "log",
                "--full-history",
                "--format=%H",
                "-1",
                commit,
                "--",
                &path,
            ],
        )?;
        if !history.is_empty() {
            bail!(
                "{context}; refusing to adopt `{tag}` because its history already contains the anchor manifest"
            );
        }
        return Ok(TagAction::Move);
    }
    let version = manifest_version_at_revision(workspace, anchor, commit)?;
    let parsed = semver::Version::parse(&version)
        .with_context(|| format!("invalid anchor package version `{version}` at tag `{tag}`"))?;
    let head_version = semver::Version::parse(anchor_version)
        .with_context(|| format!("invalid anchor package version `{anchor_version}` at HEAD"))?;
    if parsed > head_version {
        let location = if revision.starts_with("refs/tags/") {
            ""
        } else {
            " on origin"
        };
        bail!(
            "repository tag `{tag}`{location} is anchored at newer {} version \
             `{version}`; refusing to move it backward to `{anchor_version}`",
            anchor.name
        );
    }
    Ok(if version == anchor_version {
        TagAction::UpToDate
    } else {
        TagAction::Move
    })
}

/// A new or moved tag points at HEAD, so the version it names must be the one
/// HEAD commits: an uncommitted bump would tag a commit that still says the
/// old version, and an exact tag is never rewritten. Up-to-date tags write
/// nothing, and the repository tag already reads its version from HEAD.
fn refuse_uncommitted_versions<'a>(
    workspace: &Workspace,
    planned: impl IntoIterator<Item = &'a PlannedTag>,
) -> Result<()> {
    for planned in planned {
        if planned.action == TagAction::UpToDate || planned.kind == TagKind::RepositorySeries {
            continue;
        }
        let member = &workspace.members[planned.member];
        let committed = match manifest_version_at_revision(workspace, member, "HEAD") {
            Ok(version) => version,
            Err(err) => bail!(
                "`{}` has no readable version at HEAD ({}); commit it before tagging",
                member.name,
                err.root_cause()
            ),
        };
        if committed != planned.version {
            bail!(
                "`{}` is {} in the working tree but {committed} at HEAD; commit the version \
                 before tagging",
                member.name,
                planned.version
            );
        }
    }
    Ok(())
}

pub fn plan(workspace: &Workspace, json: bool, force: Option<ForceMode>) -> Result<()> {
    let pending: Vec<PlannedTag> = plan_tags(workspace, force, &HashMap::new())?
        .into_iter()
        .filter(|planned| planned.action != TagAction::UpToDate)
        .collect();
    refuse_uncommitted_versions(workspace, &pending)?;
    if json {
        let document = TagPlanDocument {
            schema: TagPlanDocument::SCHEMA,
            tags: pending
                .iter()
                .map(|planned| {
                    let member = &workspace.members[planned.member];
                    crate::json::PlannedTag {
                        name: &member.name,
                        version: &planned.version,
                        tag: &planned.tag,
                        kind: planned.kind,
                        action: planned.action,
                    }
                })
                .collect(),
        };
        println!("{}", serde_json::to_string_pretty(&document)?);
    } else if pending.is_empty() {
        crate::status!("every releasable package version is already tagged");
    } else {
        for planned in &pending {
            let member = &workspace.members[planned.member];
            let verb = match planned.action {
                TagAction::Move => "moves tag",
                _ => "needs tag",
            };
            crate::status!(
                "{}: {} {verb} {}",
                crate::term::package(&member.name),
                planned.version,
                planned.tag
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct CreateOptions {
    pub push: bool,
    pub github_release: bool,
    /// Report every planned action without doing anything (a conflicting tag
    /// still fails the command).
    pub dry_run: bool,
    pub force: Option<ForceMode>,
    pub release: Option<PackageReleaseOptions>,
}

#[derive(Debug, Clone)]
pub struct PackageReleaseOptions {
    pub package: String,
    pub assets: Vec<PathBuf>,
    pub draft: bool,
    pub replace_assets: bool,
}

pub fn create(workspace: &Workspace, options: &CreateOptions) -> Result<()> {
    if let Some(release) = &options.release {
        return create_package_release(workspace, options.dry_run, release);
    }
    // A GitHub Release needs the tag on origin, so it implies a push.
    let options = CreateOptions {
        push: options.push || options.github_release,
        ..options.clone()
    };
    let push = options.push;
    let repository_oids = if push {
        reconcile_remote_repository_series_tag(workspace)?
    } else {
        HashMap::new()
    };
    let mut remote_series = repository_oids.clone();
    if push {
        remote_series.extend(remote_package_series_tags(workspace)?);
    }
    let planned = plan_tags(workspace, options.force, &remote_series)?;
    // Without a remote to reconcile, a tag that already points where it
    // should is nothing to do; with one, it may still be missing from origin.
    let targets: Vec<&PlannedTag> = planned
        .iter()
        .filter(|planned| push || planned.action != TagAction::UpToDate)
        .collect();
    if targets.is_empty() {
        crate::status!("every releasable package version is already tagged");
        return Ok(());
    }
    refuse_uncommitted_versions(workspace, targets.iter().copied())?;

    // Resolved once, up front: a missing token or non-GitHub origin should
    // fail before any tag is created or pushed, not between two of them.
    let github = if options.github_release {
        Some(GitHubClient::for_repo(&workspace.root)?)
    } else {
        None
    };
    if let Some(github) = &github {
        primary_latest_target(workspace, github)?;
    }

    // One `ls-remote` answers "what does origin have?" for every planned tag
    // at once — a single network round trip that the conflict preflight and
    // the per-tag actions below all read from.
    let remote_oids = if push {
        let tags: Vec<&str> = targets.iter().map(|planned| planned.tag.as_str()).collect();
        remote_tag_oids(&workspace.root, &tags)?
    } else {
        HashMap::new()
    };

    // Check immutable conflicts and the validated repository-alias snapshot
    // before writing any tags, rather than leaving an earlier package half-tagged.
    if push {
        let mut conflicts = Vec::new();
        for planned in &targets {
            if planned.kind == TagKind::RepositorySeries {
                if remote_oids.get(&planned.tag) != repository_oids.get(&planned.tag) {
                    bail!(
                        "repository tag `{}` changed on origin during preflight; retry the command",
                        planned.tag
                    );
                }
                continue;
            }
            if planned.kind != TagKind::Exact {
                continue;
            }
            let tag = &planned.tag;
            if let (Some(local), Some(remote)) =
                (local_tag_oid(&workspace.root, tag)?, remote_oids.get(tag))
                && local != *remote
            {
                conflicts.push(format!(
                    "tag `{tag}` points to different objects locally ({local}) and on origin ({remote})"
                ));
            }
        }
        if !conflicts.is_empty() {
            bail!("{}", conflicts.join("; "));
        }
    }

    for planned in targets {
        let remote_oid = remote_oids.get(&planned.tag).map(String::as_str);
        match planned.kind {
            TagKind::Exact => {
                create_exact_tag(workspace, planned, &options, github.as_ref(), remote_oid)?
            }
            TagKind::Series | TagKind::RepositorySeries => {
                move_series_tag(workspace, planned, &options, remote_oid)?
            }
        }
    }
    if let Some(github) = &github {
        reconcile_primary_latest(workspace, github, options.dry_run)?;
    }
    Ok(())
}

fn primary_latest_target(
    workspace: &Workspace,
    github: &GitHubClient,
) -> Result<Option<(crate::github::release::ReleaseSummary, bool)>> {
    let Some(primary) = &workspace.config.publish.primary_package else {
        return Ok(None);
    };
    let current = github.latest_release()?;
    let mut winner: Option<(crate::github::release::ReleaseSummary, semver::Version)> = None;
    let packages = candidates(workspace, |tags| tags.contains(&TagLevel::Exact));
    for release in github.release_summaries()? {
        let matches = match_tag_template(
            &packages,
            &release.tag_name,
            &workspace.config.publish.exact_tag_format,
            "{version}",
            |version| semver::Version::parse(version).is_ok(),
        )?;
        if matches.len() > 1
            && matches
                .iter()
                .any(|(index, _)| &workspace.members[*index].name == primary)
        {
            bail!(
                "GitHub release `{}` has ambiguous primary package ownership",
                release.tag_name
            );
        }
        let Some((index, version)) = matches.into_iter().next() else {
            continue;
        };
        let version = semver::Version::parse(&version)?;
        if &workspace.members[index].name != primary
            || release.draft
            || release.prerelease
            || !version.pre.is_empty()
        {
            continue;
        }
        let is_current = current.as_ref().is_some_and(|r| r.id == release.id);
        let replace = winner.as_ref().is_none_or(|(previous, previous_version)| {
            match version.cmp_precedence(previous_version) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Less => false,
                std::cmp::Ordering::Equal => {
                    is_current
                        || (current.as_ref().is_none_or(|r| r.id != previous.id)
                            && release.tag_name < previous.tag_name)
                }
            }
        });
        if replace {
            winner = Some((release, version));
        }
    }
    Ok(winner.map(|(release, _)| {
        let is_current = current
            .as_ref()
            .is_some_and(|r| r.id == release.id && r.tag_name == release.tag_name);
        (release, is_current)
    }))
}

fn reconcile_primary_latest(
    workspace: &Workspace,
    github: &GitHubClient,
    dry_run: bool,
) -> Result<()> {
    let Some(primary) = &workspace.config.publish.primary_package else {
        return Ok(());
    };
    let target = primary_latest_target(workspace, github)?;
    if dry_run {
        crate::status!(
            "would reconcile Latest to the highest published stable release of `{primary}` after publication{}",
            target.as_ref().map_or(String::new(), |(r, _)| format!(
                " (currently {})",
                r.tag_name
            ))
        );
    } else if let Some((release, is_current)) = target {
        if !is_current {
            github.make_release_latest(&release)?;
            crate::status!("Latest GitHub release: {}", release.tag_name);
        }
    } else {
        crate::status!(
            "primary package `{primary}` has no published stable release; not promoting a secondary release to Latest"
        );
    }
    Ok(())
}

pub(super) fn create_package_release(
    workspace: &Workspace,
    dry_run: bool,
    options: &PackageReleaseOptions,
) -> Result<()> {
    use crate::github::release::{LocalAsset, ReleaseRequest};

    let member_index = workspace
        .members
        .iter()
        .position(|m| m.name == options.package)
        .with_context(|| format!("unknown package `{}`", options.package))?;
    let member = &workspace.members[member_index];
    if !member.releasable() || !member.tags.contains(&TagLevel::Exact) {
        bail!(
            "package `{}` must be releasable with exact tags",
            member.name
        );
    }
    let tag = workspace.config.exact_tag(&member.name, member.version());
    if workspace.members.iter().any(|other| {
        other.name != member.name
            && other.releasable()
            && other.tags.contains(&TagLevel::Exact)
            && workspace.config.exact_tag(&other.name, member.version()) == tag
    }) {
        bail!(
            "exact tag `{tag}` has ambiguous package ownership; include {{name}} in exact_tag_format"
        );
    }
    let mut names = HashSet::new();
    let mut assets = Vec::new();
    for path in &options.assets {
        let asset = LocalAsset::read(path)?;
        if !names.insert(asset.name.clone()) {
            bail!("multiple assets have the same file name `{}`", asset.name);
        }
        assets.push(asset);
    }
    let github = GitHubClient::for_repo(&workspace.root)?;
    if !options.draft {
        primary_latest_target(workspace, &github)?;
    }
    let revision = git_stdout(&workspace.root, &["rev-parse", "HEAD^{commit}"])?
        .trim()
        .to_string();
    if manifest_version_at_revision(workspace, member, "HEAD")? != member.version() {
        bail!(
            "package version differs from the qualified revision at HEAD; commit it before release"
        );
    }
    let planned = plan_tags(workspace, None, &HashMap::new())?;
    let planned = planned
        .iter()
        .find(|p| p.member == member_index && p.kind == TagKind::Exact)
        .context("package has no exact tag")?;
    let reference = format!("refs/tags/{}", planned.tag);
    let peeled = format!("{reference}^{{}}");
    let remote = git_stdout(
        &workspace.root,
        &["ls-remote", "--tags", "origin", &reference, &peeled],
    )?;
    // ls-remote prints `<oid>\t<refname>`; key by refname for the lookups.
    let remote: HashMap<_, _> = remote
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(oid, refname)| (refname, oid))
        .collect();
    let remote_commit = remote
        .get(peeled.as_str())
        .or_else(|| remote.get(reference.as_str()));
    if remote_commit.is_some_and(|commit| *commit != revision) {
        bail!(
            "tag `{}` does not identify the qualified revision at HEAD; check out its original release revision",
            planned.tag
        );
    }
    let local = local_tag_oid(&workspace.root, &planned.tag)?;
    if local.is_some() {
        let commit = git_stdout(
            &workspace.root,
            &["rev-parse", &format!("{reference}^{{commit}}")],
        )?;
        if commit.trim() != revision {
            bail!(
                "tag `{}` does not identify the qualified revision at HEAD",
                planned.tag
            );
        }
    }
    let remote_oid = remote.get(reference.as_str()).copied();
    if let (Some(local), Some(remote)) = (local.as_deref(), remote_oid)
        && local != remote
    {
        bail!(
            "tag `{}` points to different objects locally and on origin",
            planned.tag
        );
    }
    let changelog = if member.rel_path == "." {
        "CHANGELOG.md".to_string()
    } else {
        format!("{}/CHANGELOG.md", member.rel_path)
    };
    let output = git_output(&workspace.root, &["show", &format!("HEAD:./{changelog}")])?;
    let notes = if output.status.success() {
        changelog_section(std::str::from_utf8(&output.stdout)?, member.version())
    } else {
        None
    }
    .unwrap_or_else(|| format!("{} {}", member.name, member.version()));
    let request = ReleaseRequest {
        tag: &planned.tag,
        revision: &revision,
        notes: &notes,
        prerelease: !semver::Version::parse(&planned.version)?.pre.is_empty(),
        assets: &assets,
        draft: options.draft,
        replace_assets: options.replace_assets,
        dry_run,
        make_latest: workspace
            .config
            .publish
            .primary_package
            .as_ref()
            .map(|_| false),
    };
    // Validate recorded revision and asset intent before creating or pushing a tag.
    github.check_release(&request)?;
    create_exact_tag(
        workspace,
        planned,
        &CreateOptions {
            push: true,
            github_release: false,
            dry_run,
            force: None,
            release: None,
        },
        None,
        remote_oid,
    )?;
    github.reconcile_release(&request)?;
    if !options.draft {
        reconcile_primary_latest(workspace, &github, dry_run).with_context(|| {
            if dry_run {
                format!("cannot preview Latest for GitHub release `{tag}`; retry the same command")
            } else {
                format!("GitHub release `{tag}` publication completed but Latest reconciliation failed; retry the same command")
            }
        })?;
    }
    if !dry_run {
        crate::status!(
            "{} GitHub release {}",
            if options.draft { "staged" } else { "finalized" },
            planned.tag
        );
    }
    Ok(())
}

/// Fetch repository tag objects without changing local refs. Planning uses
/// this snapshot, and execution leases the same validated objects.
fn reconcile_remote_repository_series_tag(
    workspace: &Workspace,
) -> Result<HashMap<String, String>> {
    let Some((_, _, tags)) = repository_series_target(workspace)? else {
        return Ok(HashMap::new());
    };
    let names: Vec<_> = tags.iter().map(String::as_str).collect();
    let oids = remote_tag_oids(&workspace.root, &names)?;

    for tag in tags {
        let Some(remote_oid) = oids.get(&tag) else {
            continue;
        };

        // Ignore configured ref mappings as well as automatic tag following:
        // validation may fetch objects, but must not write tag refs.
        let reference = format!("refs/tags/{tag}");
        git_stdout(
            &workspace.root,
            &["fetch", "--no-tags", "--refmap=", "origin", &reference],
        )?;
        if git_stdout(&workspace.root, &["rev-parse", "FETCH_HEAD"])?.trim() != remote_oid {
            bail!("repository tag `{tag}` changed on origin during fetch; retry the command");
        }
    }
    Ok(oids)
}

/// Origin's package series tags, for planning a push from a checkout that may
/// have no tags (CI's default). Their objects are fetched so the manifest at
/// each can be read; no tag ref is written. If origin moves a tag between the
/// `ls-remote` and the fetch, the listed object can be missing; the manifest
/// at it is then unreadable, and the plan moves the tag.
fn remote_package_series_tags(workspace: &Workspace) -> Result<HashMap<String, String>> {
    let tags: Vec<String> = workspace
        .members
        .iter()
        .filter(|member| member.releasable())
        .flat_map(|member| {
            workspace
                .config
                .series_tags(&member.name, member.version(), &member.tags)
        })
        .collect();
    if tags.is_empty() {
        return Ok(HashMap::new());
    }
    let names: Vec<&str> = tags.iter().map(String::as_str).collect();
    let oids = remote_tag_oids(&workspace.root, &names)?;
    if !oids.is_empty() {
        let refs: Vec<String> = oids.keys().map(|tag| format!("refs/tags/{tag}")).collect();
        let mut args = vec!["fetch", "--quiet", "--no-tags", "--refmap=", "origin"];
        args.extend(refs.iter().map(String::as_str));
        git_stdout(&workspace.root, &args)?;
    }
    Ok(oids)
}

/// What the released versions in this checkout still lack: an exact tag or
/// moving tag on origin, or, when `github` is given, a published GitHub
/// Release. Empty means the last release finished.
///
/// Tags are the last thing a release writes, so nothing else has to record
/// that one completed. Versions without a rendered changelog section were
/// never released by trellis (a package that has just been added, say) and
/// are not outstanding.
///
/// A moving tag already at a newer version is not outstanding either: this
/// checkout is an older release, and moving the tag would take it backward.
pub(super) fn outstanding<'a>(
    workspace: &'a Workspace,
    github: Option<&GitHubClient>,
) -> Result<Vec<OutstandingRelease<'a>>> {
    let released = |member: &Member| {
        member.releasable()
            && crate::changelog::has_version_section(workspace, &member.name, member.version())
    };
    let members: Vec<&Member> = workspace.members.iter().filter(|m| released(m)).collect();
    if members.is_empty() {
        return Ok(Vec::new());
    }
    let exact: Vec<(&Member, String)> = members
        .iter()
        .filter(|member| member.tags.contains(&TagLevel::Exact))
        .map(|&member| {
            let tag = workspace.config.exact_tag(&member.name, member.version());
            (member, tag)
        })
        .collect();
    let mut outstanding = Vec::new();
    if !exact.is_empty() {
        let names: Vec<&str> = exact.iter().map(|(_, tag)| tag.as_str()).collect();
        let oids = remote_tag_oids(&workspace.root, &names)?;
        for (member, tag) in exact {
            let missing = if !oids.contains_key(&tag) {
                MissingRelease::Tag
            } else if let Some(github) = github
                && !github.release_published(&tag)?
            {
                MissingRelease::GithubRelease
            } else if let Some(github) = github
                && !finalized(workspace, github, &tag)?
            {
                MissingRelease::Finalization
            } else {
                continue;
            };
            outstanding.push(OutstandingRelease {
                name: &member.name,
                version: member.version().to_string(),
                tag,
                missing,
            });
        }
    }

    let mut moving: Vec<(&Member, String, String)> = Vec::new();
    for member in members {
        let version = member.version();
        for tag in workspace
            .config
            .series_tags(&member.name, version, &member.tags)
        {
            moving.push((member, version.to_string(), tag));
        }
    }
    let mut oids = remote_package_series_tags(workspace)?;
    if let Some((anchor, version, tags)) = repository_series_target(workspace)?
        && released(&workspace.members[anchor])
    {
        oids.extend(reconcile_remote_repository_series_tag(workspace)?);
        for tag in tags {
            moving.push((&workspace.members[anchor], version.clone(), tag));
        }
    }
    for (member, version, tag) in moving {
        let current = semver::Version::parse(&version)?;
        // An unreadable manifest at the tag means `tag create` moves it.
        let reached = oids.get(&tag).is_some_and(|oid| {
            manifest_version_at_revision(workspace, member, oid)
                .ok()
                .and_then(|version| semver::Version::parse(&version).ok())
                .is_some_and(|tagged| tagged >= current)
        });
        if !reached {
            outstanding.push(OutstandingRelease {
                name: &member.name,
                version,
                tag,
                missing: MissingRelease::SeriesTag,
            });
        }
    }
    Ok(outstanding)
}

/// Whether a tagged release has the evidence `ci.finalize` promises.
///
/// The configuration at the tag decides: releases made before the workspace
/// adopted finalization have no evidence and never will.
fn finalized(workspace: &Workspace, github: &GitHubClient, tag: &str) -> Result<bool> {
    let configured =
        |ci: Option<&crate::config::CiConfig>| ci.is_some_and(|c| c.finalize.is_some());
    if !configured(workspace.config.ci.as_ref()) {
        return Ok(true);
    }
    let root = &workspace.root;
    let reference = format!("refs/tags/{tag}");
    git_stdout(root, &["fetch", "--no-tags", "origin", &reference])
        .with_context(|| format!("cannot read tag `{tag}` from origin"))?;
    let revision = git_stdout(root, &["rev-parse", "FETCH_HEAD^{commit}"])?;
    let revision = revision.trim();
    let mut adopted = false;
    for file in [crate::workspace::TRELLIS_TOML, "gleam.toml"] {
        let output = git_output(root, &["show", &format!("{revision}:./{file}")])?;
        if !output.status.success() {
            continue;
        }
        let document: toml::Value = toml::from_str(std::str::from_utf8(&output.stdout)?)
            .with_context(|| format!("cannot parse `{file}` at tag `{tag}`"))?;
        adopted |= ["tools", "trellis", "ci", "finalize"]
            .iter()
            .try_fold(&document, |value, key| value.get(key))
            .is_some();
    }
    Ok(!adopted || github.release_finalized(tag, revision)?)
}

/// An immutable tag: created once, fetched when origin already has it, and
/// never rewritten. Local and remote disagreeing about what it names is a
/// history problem trellis refuses to paper over.
fn create_exact_tag(
    workspace: &Workspace,
    planned: &PlannedTag,
    options: &CreateOptions,
    github: Option<&GitHubClient>,
    remote_oid: Option<&str>,
) -> Result<()> {
    let member = &workspace.members[planned.member];
    let tag = &planned.tag;
    // `plan_tags` already read the local tag list, so `action` says whether
    // the tag exists here; local/remote divergence was rejected by `create`'s
    // preflight.
    if planned.action == TagAction::Create {
        if remote_oid.is_some() {
            if options.dry_run {
                crate::status!("{}", crate::term::dim(&format!("would fetch {tag}")));
            } else {
                git_stdout(&workspace.root, &["fetch", "origin", "tag", tag])?;
                crate::status!("{} {tag}", crate::term::ok("fetched"));
            }
        } else if options.dry_run {
            crate::status!("{}", crate::term::dim(&format!("would tag {tag}")));
        } else {
            let message = format!("{} {}", member.name, planned.version);
            git_with_identity(&workspace.root, &["tag", "-a", tag, "-m", &message])?;
            crate::status!("{} {tag}", crate::term::ok("tagged"));
        }
    }
    if options.push && remote_oid.is_none() {
        if options.dry_run {
            crate::status!("{}", crate::term::dim(&format!("would push {tag}")));
        } else {
            git_stdout(&workspace.root, &["push", "origin", tag])
                .with_context(|| format!("failed to push tag {tag}"))?;
            crate::status!("{} {tag}", crate::term::ok("pushed"));
        }
    }
    if let Some(github) = github {
        if github.release_exists(tag)? {
            crate::status!(
                "{}",
                crate::term::dim(&format!("GitHub release {tag} already exists; skipping"))
            );
        } else if options.dry_run {
            crate::status!(
                "{}",
                crate::term::dim(&format!("would create GitHub release {tag}"))
            );
        } else {
            let notes = release_notes(member, member.version())
                .unwrap_or_else(|| format!("{} {}", member.name, member.version()));
            let version = semver::Version::parse(&planned.version)?;
            github.create_release(
                tag,
                tag,
                &notes,
                !version.pre.is_empty(),
                workspace
                    .config
                    .publish
                    .primary_package
                    .as_ref()
                    .map(|_| false),
            )?;
            crate::status!("{} GitHub release {tag}", crate::term::ok("created"));
        }
        reconcile_primary_latest(workspace, github, options.dry_run).with_context(|| {
            if options.dry_run {
                format!("cannot preview Latest for GitHub release `{tag}`; retry the same command")
            } else {
                format!("GitHub release `{tag}` exists but Latest reconciliation failed; retry the same command")
            }
        })?;
    }
    Ok(())
}

/// A series tag is the one ref trellis rewrites: it is force-moved to the
/// release commit and force-pushed. Local and remote pointing at different
/// objects is the normal state between releases, not an error, and no GitHub
/// Release is ever attached — it would silently retarget on the next move.
fn move_series_tag(
    workspace: &Workspace,
    planned: &PlannedTag,
    options: &CreateOptions,
    remote_oid: Option<&str>,
) -> Result<()> {
    let member = &workspace.members[planned.member];
    let tag = &planned.tag;
    let moved = planned.action != TagAction::UpToDate;
    // Planned from origin's tag, which is current: adopt it rather than push
    // over it. This also restores a tag missing from a tagless checkout.
    if !moved
        && let Some(remote_oid) = remote_oid
        && local_tag_oid(&workspace.root, tag)?.as_deref() != Some(remote_oid)
    {
        if options.dry_run {
            crate::status!("{}", crate::term::dim(&format!("would fetch {tag}")));
            return Ok(());
        }
        git_stdout(
            &workspace.root,
            &["update-ref", &format!("refs/tags/{tag}"), remote_oid],
        )?;
        crate::status!("{} {tag}", crate::term::ok("fetched"));
    }
    if moved {
        let (verb, done) = if planned.action == TagAction::Create {
            ("tag", "tagged")
        } else {
            ("move", "moved")
        };
        if options.dry_run {
            crate::status!("{}", crate::term::dim(&format!("would {verb} {tag}")));
        } else {
            let message = format!("{} {}", member.name, member.version());
            git_with_identity(&workspace.root, &["tag", "-f", "-a", tag, "-m", &message])?;
            crate::status!("{} {tag}", crate::term::ok(done));
        }
    }
    if options.push {
        // Re-read after any move: a re-tag writes a fresh annotated object, so
        // it never matches origin (in a dry run `moved` stands in for that);
        // the comparison also catches "already where it belongs, but origin
        // disagrees".
        let local_oid = local_tag_oid(&workspace.root, tag)?;
        if moved || local_oid.as_deref() != remote_oid {
            let verb = if remote_oid.is_none() {
                "push"
            } else {
                "force-push"
            };
            if options.dry_run {
                crate::status!("{}", crate::term::dim(&format!("would {verb} {tag}")));
            } else {
                if planned.kind == TagKind::RepositorySeries {
                    let lease = format!(
                        "--force-with-lease=refs/tags/{tag}:{}",
                        remote_oid.unwrap_or("")
                    );
                    git_stdout(&workspace.root, &["push", &lease, "origin", tag])
                        .with_context(|| format!("failed to push tag {tag}"))?;
                } else {
                    git_stdout(&workspace.root, &["push", "--force", "origin", tag])
                        .with_context(|| format!("failed to push tag {tag}"))?;
                }
                crate::status!("{} {tag}", crate::term::ok(&format!("{verb}ed")));
            }
        }
    }
    Ok(())
}

fn local_tag_oid(root: &Path, tag: &str) -> Result<Option<String>> {
    let reference = format!("refs/tags/{tag}");
    let output = git_output(root, &["rev-parse", "--verify", "--quiet", &reference])?;
    match output.status.code() {
        Some(0) => output
            .stdout
            .split(u8::is_ascii_whitespace)
            .find(|part| !part.is_empty())
            .map(|oid| String::from_utf8_lossy(oid).into_owned())
            .map(Some)
            .context("git rev-parse returned no object ID"),
        Some(1) => Ok(None),
        _ => bail!("git rev-parse failed while checking `{tag}`"),
    }
}

/// The object each requested tag names on origin, from one `ls-remote` for
/// the whole batch. Tags origin doesn't have are absent from the map. Peeled
/// `^{}` entries are skipped so the oid is the tag object itself — the same
/// object `local_tag_oid` reports.
fn remote_tag_oids(root: &Path, tags: &[&str]) -> Result<HashMap<String, String>> {
    let refs: Vec<String> = tags.iter().map(|tag| format!("refs/tags/{tag}")).collect();
    let mut args = vec!["ls-remote", "--tags", "origin"];
    args.extend(refs.iter().map(String::as_str));
    let stdout = git_stdout(root, &args)?;
    let mut oids = HashMap::new();
    for line in stdout.lines() {
        if let Some((oid, reference)) = line.split_once('\t')
            && let Some(tag) = reference.strip_prefix("refs/tags/")
            && !tag.ends_with("^{}")
        {
            oids.insert(tag.to_string(), oid.to_string());
        }
    }
    Ok(oids)
}

/// The member's CHANGELOG section for `version`, if the file has one.
pub(crate) fn release_notes(member: &Member, version: &str) -> Option<String> {
    std::fs::read_to_string(member.path.join("CHANGELOG.md"))
        .ok()
        .and_then(|text| changelog_section(&text, version))
}

/// Extract the `## …` section whose heading names `version`, using the same
/// tolerant heading forms as the doctor check (`## 1.2.3`, `## [1.2.3]`,
/// `## name-v1.2.3 - date`).
pub fn changelog_section(text: &str, version: &str) -> Option<String> {
    let Ok(wanted) = semver::Version::parse(version) else {
        return None;
    };
    let mut section: Option<String> = None;
    for line in text.lines() {
        if let Some(heading) = line.strip_prefix("## ") {
            if section.is_some() {
                break; // next section starts; we're done
            }
            if crate::changelog::heading_version(heading).as_ref() == Some(&wanted) {
                section = Some(String::new());
            }
        } else if let Some(section) = section.as_mut() {
            section.push_str(line);
            section.push('\n');
        }
    }
    section
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// A pushed tag resolved back to the package it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTag {
    /// An immutable tag, carrying the version it claims — which may differ
    /// from gleam.toml; the caller decides whether that's fatal.
    Exact { member: usize, version: String },
    /// A moving series tag, carrying the series it names. It identifies a
    /// package but no particular version.
    Series { member: usize, series: String },
}

impl ResolvedTag {
    pub fn member(&self) -> usize {
        match self {
            ResolvedTag::Exact { member, .. } | ResolvedTag::Series { member, .. } => *member,
        }
    }
}

/// Resolve a tag like `lat_core-v1.2.0` or `lat_core-v0.3` to the releasable
/// member it belongs to. Exact tags are tried first; a candidate only counts
/// if what the template captured is actually a version (or, for series tags, a
/// series), so `lat_core-v0.3` doesn't resolve as version "0.3".
pub fn resolve_tag(workspace: &Workspace, tag: &str) -> Result<ResolvedTag> {
    if let Some(format) = &workspace.config.publish.repository_tag_format {
        let anchor = workspace
            .repository_series_anchor
            .map(|index| (index, workspace.members[index].name.as_str()));
        if !match_tag_template(anchor.as_slice(), tag, format, "{series}", is_series)?.is_empty() {
            bail!("tag `{tag}` is a repository tag and does not identify a package release");
        }
    }
    let exact = match_tag_template(
        &candidates(workspace, |tags| tags.contains(&TagLevel::Exact)),
        tag,
        &workspace.config.publish.exact_tag_format,
        "{version}",
        |captured| semver::Version::parse(captured).is_ok(),
    )?;
    if let Some((member, version)) = exact.into_iter().next() {
        return Ok(ResolvedTag::Exact { member, version });
    }

    let series = match_tag_template(
        &candidates(workspace, |tags| tags.iter().any(|level| level.is_series())),
        tag,
        &workspace.config.publish.series_tag_format,
        "{series}",
        is_series,
    )?;
    if let Some((member, series)) = series.into_iter().next() {
        return Ok(ResolvedTag::Series { member, series });
    }

    bail!(
        "tag `{tag}` does not match any releasable package (tag format: {}, series tag format: {})",
        workspace.config.publish.exact_tag_format,
        workspace.config.publish.series_tag_format
    )
}

/// Releasable members whose tag list passes `wanted`, as `match_tag_template`
/// candidates.
fn candidates(workspace: &Workspace, wanted: impl Fn(&[TagLevel]) -> bool) -> Vec<(usize, &str)> {
    workspace
        .members
        .iter()
        .enumerate()
        .filter(|(_, member)| member.releasable() && wanted(&member.tags))
        .map(|(index, member)| (index, member.name.as_str()))
        .collect()
}

/// Match `tag` against `template` once per candidate, with `{name}`
/// substituted, and return what `placeholder` captured. Longest package name
/// first, so `lat_core_extra-v1.0.0` never resolves to `lat_core`.
fn match_tag_template(
    candidates: &[(usize, &str)],
    tag: &str,
    template: &str,
    placeholder: &str,
    accept: impl Fn(&str) -> bool,
) -> Result<Vec<(usize, String)>> {
    let Some((prefix_template, suffix_template)) = template.split_once(placeholder) else {
        bail!("tag format `{template}` has no {placeholder} placeholder");
    };
    let mut matches: Vec<(usize, &str, String)> = Vec::new();
    for (index, name) in candidates {
        let prefix = prefix_template.replace("{name}", name);
        let suffix = suffix_template.replace("{name}", name);
        if tag.len() > prefix.len() + suffix.len()
            && tag.starts_with(&prefix)
            && tag.ends_with(&suffix)
        {
            let captured = &tag[prefix.len()..tag.len() - suffix.len()];
            if accept(captured) {
                matches.push((*index, name, captured.to_string()));
            }
        }
    }
    matches.sort_by_key(|(_, name, _)| std::cmp::Reverse(name.len()));
    Ok(matches
        .into_iter()
        .map(|(index, _, captured)| (index, captured))
        .collect())
}

/// A series is `X` or `X.Y` — one or two all-numeric parts. Requiring the
/// shape is what keeps the two tag formats from claiming each other's tags
/// when they share a prefix, as the defaults do: a version needs three.
fn is_series(token: &str) -> bool {
    let parts: Vec<&str> = token.split('.').collect();
    (1..=2).contains(&parts.len())
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::{changelog_section, is_series, match_tag_template};

    fn packages() -> Vec<(usize, &'static str)> {
        vec![(0, "lat_core"), (1, "lat_core_extra")]
    }

    fn versions(tag: &str) -> Vec<(usize, String)> {
        match_tag_template(&packages(), tag, "{name}-v{version}", "{version}", |c| {
            semver::Version::parse(c).is_ok()
        })
        .unwrap()
    }

    fn series(tag: &str) -> Vec<(usize, String)> {
        match_tag_template(&packages(), tag, "{name}-v{series}", "{series}", is_series).unwrap()
    }

    #[test]
    fn longest_package_name_matches_first() {
        assert_eq!(
            versions("lat_core_extra-v1.0.0"),
            vec![(1, "1.0.0".to_string())]
        );
        assert_eq!(versions("lat_core-v1.2.0"), vec![(0, "1.2.0".to_string())]);
    }

    #[test]
    fn the_two_tag_formats_do_not_claim_each_others_tags() {
        // `lat_core-v0.3` fits the exact template too, but "0.3" is not a
        // version — so only the series template matches it, and vice versa.
        assert!(versions("lat_core-v0.3").is_empty());
        assert_eq!(series("lat_core-v0.3"), vec![(0, "0.3".to_string())]);
        assert!(series("lat_core-v1.2.0").is_empty());
        assert_eq!(series("lat_core-v2"), vec![(0, "2".to_string())]);
    }

    #[test]
    fn unmatched_and_malformed_templates() {
        assert!(versions("some-other-tag").is_empty());
        let err = match_tag_template(&packages(), "v1", "{name}-latest", "{version}", |_| true)
            .unwrap_err();
        assert!(err.to_string().contains("{version}"), "{err:#}");
    }

    #[test]
    fn series_tokens_are_one_or_two_numbers() {
        assert!(is_series("0") && is_series("0.0") && is_series("12") && is_series("0.12"));
        assert!(!is_series("1.2.3"));
        assert!(!is_series("0.0-rc"));
        assert!(!is_series(""));
        assert!(!is_series("0."));
        assert!(!is_series("v1"));
    }

    #[test]
    fn extracts_the_matching_section_only() {
        let text = concat!(
            "# Changelog\n\n",
            "## lat_core-v1.3.0 - 2026-07-01\n\n",
            "### Added\n* new thing\n\n",
            "## [1.2.0]\n\n* older\n",
        );
        assert_eq!(
            changelog_section(text, "1.3.0").unwrap(),
            "### Added\n* new thing"
        );
        assert_eq!(changelog_section(text, "1.2.0").unwrap(), "* older");
        assert_eq!(changelog_section(text, "9.9.9"), None);
    }
}
