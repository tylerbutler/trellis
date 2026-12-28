//! `trellis ci generate`: rendering, drift detection, and file ownership.
//! The generated release script is executed here against a fake `trellis`.

mod common;

use common::*;
use predicates::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

const PR: &str = ".github/workflows/trellis-pr.yml";
const RELEASE: &str = ".github/workflows/trellis-release.yml";

fn configure(root: &Path, ci: &str) {
    write(
        &root.join("gleam.toml"),
        &format!(
            "[tools.trellis]\nmembers = [\"packages/*\", \"examples/*\"]\n\
             exclude = {{ \"@release\" = [\"examples/*\"] }}\n\n[tools.trellis.ci]\n{ci}\n"
        ),
    );
}

fn repo(ci: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    copy_fixture_to(tmp.path());
    configure(tmp.path(), ci);
    write(
        &tmp.path().join(".tool-versions"),
        "erlang 28.1\ngleam 1.19.2\n",
    );
    init_repo(tmp.path());
    tmp
}

fn generate(root: &Path) {
    trellis(root).args(["ci", "generate"]).assert().success();
}

fn check(root: &Path) -> assert_cmd::assert::Assert {
    trellis(root).args(["ci", "generate", "--check"]).assert()
}

fn read(root: &Path, file: &str) -> String {
    fs::read_to_string(root.join(file)).unwrap()
}

fn edit(root: &Path, file: &str, from: &str, to: &str) {
    let text = read(root, file);
    assert!(text.contains(from), "{file} has no `{from}`:\n{text}");
    fs::write(root.join(file), text.replace(from, to)).unwrap();
}

#[test]
fn generates_the_configured_workflows_and_detects_drift() {
    let tmp = repo("workflows = [\"pr\", \"release\"]");
    let root = tmp.path();
    check(root)
        .code(1)
        .stdout(predicate::str::contains(PR).and(predicate::str::contains(RELEASE)));
    assert!(!root.join(PR).exists(), "--check must not write");

    generate(root);
    check(root).success();
    edit(root, RELEASE, "release/pending", "release/other");
    check(root)
        .code(1)
        .stdout(predicate::str::contains(RELEASE).and(predicate::str::contains(PR).not()));
    generate(root);
    check(root).success();
}

#[test]
fn updated_pins_are_not_drift_and_survive_regeneration() {
    let tmp = repo("workflows = [\"pr\", \"release\"]");
    let root = tmp.path();
    generate(root);
    let pin = read(root, PR)
        .lines()
        .find_map(|l| l.split_once("actions/checkout@"))
        .unwrap()
        .1
        .to_string();
    let updated = format!("{} # v99.0.0", "a".repeat(40));
    edit(root, PR, &pin, &updated);
    edit(root, PR, env!("CARGO_PKG_VERSION"), "0.0.1");
    check(root).success();

    generate(root);
    let text = read(root, PR);
    assert!(text.contains(&format!("actions/checkout@{updated}")));
    // Regenerating is how the trellis pin moves to the running version.
    assert!(text.contains(env!("CARGO_PKG_VERSION")));
    check(root).success();
}

#[test]
fn refuses_to_replace_newer_output() {
    let tmp = repo("workflows = [\"pr\"]");
    let root = tmp.path();
    generate(root);
    edit(root, PR, env!("CARGO_PKG_VERSION"), "999.0.0");
    trellis(root)
        .args(["ci", "generate"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("999.0.0"));
}

#[test]
fn never_overwrites_a_handwritten_file_without_force() {
    let tmp = repo("workflows = [\"pr\", \"release\"]");
    let root = tmp.path();
    write(&root.join(RELEASE), "name: mine\n");
    trellis(root)
        .args(["ci", "generate"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("--force"));
    assert_eq!(read(root, RELEASE), "name: mine\n");
    assert!(!root.join(PR).exists(), "nothing is written on refusal");
    trellis(root)
        .args(["ci", "generate", "--force"])
        .assert()
        .success();
    check(root).success();
}

#[test]
fn removes_only_generated_files_that_are_no_longer_configured() {
    let tmp = repo("workflows = [\"pr\", \"release\"]");
    let root = tmp.path();
    generate(root);
    configure(root, "workflows = [\"pr\"]");
    check(root)
        .code(1)
        .stdout(predicate::str::contains(RELEASE));
    generate(root);
    assert!(!root.join(RELEASE).exists());

    write(&root.join(RELEASE), "name: mine\n");
    check(root).success();
    generate(root);
    assert_eq!(read(root, RELEASE), "name: mine\n");
}

#[test]
fn toolchain_comes_from_the_repository_pins() {
    let tmp = repo("workflows = [\"release\"]");
    let root = tmp.path();
    generate(root);
    assert!(read(root, RELEASE).contains("version-file: \".tool-versions\""));

    fs::remove_file(root.join(".tool-versions")).unwrap();
    trellis(root)
        .args(["ci", "generate"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains(".tool-versions"));

    write(
        &root.join(".mise.toml"),
        "[tools]\ngleam = \"1.19.2\"\nerlang = \"28\"\n",
    );
    generate(root);
    let text = read(root, RELEASE);
    assert!(text.contains("jdx/mise-action@") && !text.contains("setup-beam"));
}

#[test]
fn workspaces_without_hex_packages_do_not_publish_or_need_a_toolchain() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write(
        &root.join("trellis.toml"),
        "[tools.trellis]\nmembers = [\"plugins/*\"]\n\
         [tools.trellis.adapter]\nmanifest = \"plugin.json\"\n\
         [tools.trellis.ci]\nworkflows = [\"pr\", \"release\"]\n",
    );
    write(
        &root.join("plugins/alpha/plugin.json"),
        "{\"name\":\"alpha\",\"version\":\"1.0.0\"}\n",
    );
    init_repo(root);
    generate(root);
    let text = read(root, RELEASE);
    assert!(!text.contains("HEXPM") && !text.contains("setup-beam"));
    assert!(text.contains("trellis tag create --push --github-release"));
}

#[test]
fn a_workspace_below_the_repository_root_runs_in_its_own_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let workspace = root.join("gleam");
    copy_fixture_to(&workspace);
    configure(&workspace, "workflows = [\"release\"]");
    write(
        &workspace.join(".tool-versions"),
        "erlang 28.1\ngleam 1.19.2\n",
    );
    init_repo(root);
    generate(&workspace);
    let text = read(root, RELEASE);
    assert!(text.contains("working-directory: \"gleam\""), "{text}");
    assert!(text.contains("version-file: \"gleam/.tool-versions\""));
    check(&workspace).success();
}

#[test]
fn qualification_must_accept_the_release_revision() {
    let tmp = repo("workflows = [\"release\"]\nqualify = \"./.github/workflows/ci.yml\"");
    let root = tmp.path();
    let refused = |message: &str| {
        trellis(root)
            .args(["ci", "generate"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains(message));
    };
    refused("ci.yml");
    write(
        &root.join(".github/workflows/ci.yml"),
        "on:\n  workflow_call:\njobs: {}\n",
    );
    refused("workflow_call");
    write(
        &root.join(".github/workflows/ci.yml"),
        "on:\n  pull_request:\n  workflow_call:\n    inputs:\n      ref:\n        type: string\njobs: {}\n",
    );
    generate(root);
    let text = read(root, RELEASE);
    assert!(text.contains("uses: ./.github/workflows/ci.yml"));
    assert!(text.contains("needs: qualify"));
    assert!(!text.contains("secrets: inherit"));
}

#[test]
fn invalid_configuration_is_rejected() {
    for (ci, message) in [
        ("workflows = [\"deploy\"]", "deploy"),
        ("workflows = [\"pr\"]\nbase = \"a b\"", "ci.base"),
        (
            "workflows = [\"release\"]\nqualify = \"ci.yml\"",
            "ci.qualify",
        ),
        (
            "workflows = [\"pr\"]\nqualify = \"./.github/workflows/ci.yml\"",
            "release",
        ),
    ] {
        let tmp = repo(ci);
        trellis(tmp.path())
            .args(["ci", "generate"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains(message));
    }
    let tmp = tempfile::tempdir().unwrap();
    copy_fixture_to(tmp.path());
    init_repo(tmp.path());
    trellis(tmp.path())
        .args(["ci", "generate"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("[tools.trellis.ci]"));
}

#[test]
fn doctor_warns_about_drift_without_failing() {
    let tmp = repo("workflows = [\"release\"]");
    let root = tmp.path();
    let doctor = || {
        trellis(root)
            .args(["doctor", "--format", "json"])
            .assert()
            .success()
    };
    doctor().stdout(predicate::str::contains("ci_workflow"));
    generate(root);
    doctor().stdout(predicate::str::contains("ci_workflow").not());
}

/// The `run: |` block of the step called `name`, dedented.
fn script(workflow: &str, name: &str) -> String {
    let step = workflow
        .split_once(&format!("- name: {name}\n"))
        .unwrap_or_else(|| panic!("no step `{name}`"))
        .1;
    let body = step.split_once("run: |\n").unwrap().1;
    body.lines()
        .take_while(|line| line.is_empty() || line.starts_with("          "))
        .map(|line| line.get(10..).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A `trellis` on PATH that logs one argument per line.
fn fake_trellis(root: &Path) -> (PathBuf, PathBuf) {
    let bin = root.join("bin");
    let log = root.join("args");
    write(
        &bin.join("trellis"),
        &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n", log.display()),
    );
    make_executable(&bin.join("trellis"));
    (bin, log)
}

#[test]
fn manual_inputs_reach_trellis_as_literal_arguments() {
    let tmp = repo("workflows = [\"release\"]");
    generate(tmp.path());
    let workflow = read(tmp.path(), RELEASE);
    let script = script(&workflow, "Create or update the release PR");
    assert!(!script.contains("${{"), "inputs must arrive through env");

    let work = tempfile::tempdir().unwrap();
    let (bin, log) = fake_trellis(work.path());
    let run = |pre: &str, set: &str, bump: &str| {
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let output = std::process::Command::new("bash")
            .args(["-eo", "pipefail", "-c", &script])
            .current_dir(work.path())
            .env("PATH", path)
            .envs([("INPUT_PRE", pre), ("INPUT_SET", set), ("INPUT_BUMP", bump)])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let base = [
        "release",
        "pr",
        "--base",
        "main",
        "--branch",
        "release/pending",
        "--resume",
        "--auto-pre",
        "--skip-unchanged",
    ];
    assert_eq!(run("", "", ""), base);
    let args = run(
        "rc",
        "core=1.1.0\r\n\ncli=2.0.0\r\n",
        "$(touch bad)\ncli=minor",
    );
    assert_eq!(
        args[base.len()..],
        [
            "--pre",
            "rc",
            "--set",
            "core=1.1.0",
            "--set",
            "cli=2.0.0",
            "--bump",
            "$(touch bad)",
            "--bump",
            "cli=minor",
        ]
    );
    assert!(!work.path().join("bad").exists());
}

/// The published example is generator output; only its pins may differ.
#[test]
fn the_checked_in_example_is_current() {
    let tmp = repo("workflows = [\"release\"]");
    let root = tmp.path();
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/trellis-release.yml");
    write(
        &root.join(RELEASE),
        &fs::read_to_string(example).unwrap_or_default(),
    );
    check(root).success();
}
