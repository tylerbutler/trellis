//! `trellis release status`: release completion derived from changelog
//! sections, origin's tags, and GitHub Releases.

mod common;

use common::*;
use predicates::prelude::*;
use serde_json::Value;
use std::path::Path;

/// `package` at `version`, as a merged release PR leaves it.
fn release(root: &Path, package: &str, version: &str) {
    set_version(root, package, version);
    write(
        &root.join(format!(".changes/{package}/v{version}.md")),
        &format!("## v{version}\n"),
    );
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "release"]);
}

fn status(root: &Path, args: &[&str]) -> Value {
    let output = trellis(root)
        .args(["release", "status", "--json"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn versions_trellis_never_released_do_not_block_preparation() {
    let tmp = tempfile::tempdir().unwrap();
    let _origin = series_repo(tmp.path(), "package_tags = [\"exact\", \"major\"]");
    // Every fixture package is untagged, but none has a rendered section.
    assert_eq!(status(tmp.path(), &["--check"])["complete"], true);
}

#[test]
fn a_released_version_is_outstanding_until_origin_has_its_tag() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _origin = series_repo(root, "");
    release(root, "lat_core", "1.3.0");

    let document = status(root, &[]);
    assert_eq!(document["complete"], false);
    assert_eq!(
        document["outstanding"],
        serde_json::json!([
            {"name": "lat_core", "version": "1.3.0", "tag": "lat_core-v1.3.0", "missing": "tag"}
        ])
    );
    trellis(root)
        .args(["release", "status", "--check"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("lat_core-v1.3.0"))
        .stderr(predicate::str::contains("release bootstrap"));

    // A local tag is not a release: only origin counts.
    git(root, &["tag", "lat_core-v1.3.0"]);
    assert_eq!(status(root, &[])["complete"], false);
    git(root, &["push", "-q", "origin", "lat_core-v1.3.0"]);
    assert_eq!(status(root, &["--check"])["complete"], true);
}

#[test]
fn github_releases_count_only_when_asked_and_only_once_published() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _origin = series_repo(root, "");
    let api = mock_github(root);
    release(root, "lat_core", "1.3.0");
    git(root, &["tag", "lat_core-v1.3.0"]);
    git(root, &["push", "-q", "origin", "lat_core-v1.3.0"]);
    assert_eq!(status(root, &[])["complete"], true);

    let output = |expected: &str| {
        trellis_github(root, &api)
            .args(["release", "status", "--github-release", "--github-output"])
            .assert()
            .success()
            .stdout(predicate::str::contains(expected));
    };
    output("complete=false\n");
    output("\"missing\":\"github_release\"");
    let marker = root.join(".fake/release-lat_core-v1.3.0");
    let release = |draft: bool| {
        format!(
            "{{\"id\":1,\"tag_name\":\"lat_core-v1.3.0\",\"draft\":{draft},\
             \"prerelease\":false,\"target_commitish\":\"main\",\"assets\":[]}}"
        )
    };
    write(&marker, &release(true));
    output("complete=false\n");
    write(&marker, &release(false));
    output("complete=true\n");
}

#[test]
fn series_tags_are_outstanding_when_behind_but_not_when_superseded() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _origin = series_repo(root, "package_tags = [\"exact\", \"major\"]");
    release(root, "lat_core", "1.3.0");
    let first = commit_of(root, "HEAD");
    let create = || {
        trellis(root)
            .args(["tag", "create", "--push"])
            .assert()
            .success();
    };
    create();
    assert_eq!(status(root, &[])["complete"], true);

    release(root, "lat_core", "1.4.0");
    git(root, &["tag", "lat_core-v1.4.0"]);
    git(root, &["push", "-q", "origin", "lat_core-v1.4.0"]);
    let document = status(root, &[]);
    assert_eq!(document["outstanding"][0]["tag"], "lat_core-v1");
    assert_eq!(document["outstanding"][0]["missing"], "series_tag");
    create();
    assert_eq!(status(root, &[])["complete"], true);

    // Rerunning the older release: v1 now names 1.4.0. Reporting it as
    // outstanding would make the rerun drag the tag backward.
    git(root, &["checkout", "-q", &first]);
    assert_eq!(status(root, &["--check"])["complete"], true);
}

#[test]
fn repository_tags_are_outstanding_until_they_reach_the_release() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _origin = series_repo(
        root,
        "repository_tag_package = \"lat_cli\"\nrepository_tag_format = \"v{series}\"\n\
         repository_tags = [\"major\"]",
    );
    release(root, "lat_cli", "1.0.0");
    git(root, &["tag", "lat_cli-v1.0.0"]);
    git(root, &["push", "-q", "origin", "lat_cli-v1.0.0"]);
    let document = status(root, &[]);
    assert_eq!(document["outstanding"][0]["tag"], "v1");
    trellis(root)
        .args(["tag", "create", "--push"])
        .assert()
        .success();
    assert_eq!(status(root, &["--check"])["complete"], true);
}

/// The other tests write the section by hand; this one pins that the file
/// `version apply` really leaves is the one status looks for.
#[test]
fn versions_written_by_version_apply_count_as_released() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _origin = series_repo(root, "");
    for (args, version) in [
        (&["--pre", "rc"][..], "1.3.0-rc.0"),
        (&["--pre", "none"][..], "1.3.0"),
    ] {
        if version.contains('-') {
            add_fragment(root, "lat_core", "Added", "a feature");
        }
        trellis(root)
            .args(["version", "apply"])
            .args(args)
            .assert()
            .success();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "release"]);
        let document = status(root, &[]);
        let tags: Vec<_> = document["outstanding"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["tag"].as_str().unwrap().to_string())
            .collect();
        assert!(tags.contains(&format!("lat_core-v{version}")), "{tags:?}");
        trellis(root)
            .args(["tag", "create", "--push"])
            .assert()
            .success();
        assert_eq!(status(root, &["--check"])["complete"], true);
    }
}
