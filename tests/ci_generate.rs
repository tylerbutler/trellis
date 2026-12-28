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

/// A reusable workflow with string inputs and, optionally, artifact outputs.
fn called(root: &Path, file: &str, inputs: &[&str], artifact: bool) {
    let mut text = "on:\n  pull_request:\n  workflow_call:\n    inputs:\n".to_string();
    for input in inputs {
        text.push_str(&format!("      {input}:\n        type: string\n"));
    }
    if artifact {
        text.push_str("    outputs:\n");
        for output in ["artifact_id", "artifact_digest"] {
            text.push_str(&format!(
                "      {output}:\n        value: ${{{{ jobs.build.outputs.{output} }}}}\n"
            ));
        }
    }
    write(
        &root.join(".github/workflows").join(file),
        &format!("{text}jobs: {{}}\n"),
    );
}

fn refuses(root: &Path, message: &str) {
    trellis(root)
        .args(["ci", "generate"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains(message));
}

/// The text of one job in a generated workflow.
fn job<'a>(workflow: &'a str, name: &str) -> &'a str {
    let start = workflow.find(&format!("\n  {name}:\n")).unwrap() + 1;
    let rest = &workflow[start..];
    let end = rest
        .match_indices("\n  ")
        .skip(1)
        .find(|(at, _)| rest[at + 3..].starts_with(|c: char| c.is_ascii_lowercase()))
        .map_or(rest.len(), |(at, _)| at);
    &rest[..end]
}

const QUALIFY: &str = "workflows = [\"release\"]\n[tools.trellis.ci.qualify]\n\
     workflow = \"./.github/workflows/ci.yml\"";
const FINALIZE: &str = "workflows = [\"release\"]\n[tools.trellis.ci.finalize]\n\
     workflow = \"./.github/workflows/sign.yml\"";

#[test]
fn qualification_must_accept_the_release_revision() {
    let tmp = repo(QUALIFY);
    let root = tmp.path();
    refuses(root, "ci.yml");
    called(root, "ci.yml", &[], false);
    refuses(root, "a string input `ref`");
    called(root, "ci.yml", &["ref"], false);
    generate(root);
    let text = read(root, RELEASE);
    assert!(text.contains("uses: ./.github/workflows/ci.yml"));
    assert!(job(&text, "publish").contains("needs: qualify"));
    assert!(!text.contains("ci unpack"));
}

#[test]
fn a_qualified_artifact_is_checked_before_publishing() {
    let tmp = repo(&format!(
        "{QUALIFY}\nartifact_paths = [\"packages/lat_core/priv/*.so\"]"
    ));
    let root = tmp.path();
    called(root, "ci.yml", &["ref"], false);
    refuses(root, "an output `artifact_id`, an output `artifact_digest`");
    called(root, "ci.yml", &["ref"], true);
    generate(root);
    let text = read(root, RELEASE);
    let publish = job(&text, "publish");
    let position = |needle: &str| publish.find(needle).unwrap_or_else(|| panic!("{publish}"));
    assert!(position("sha256sum --check") < position("trellis ci unpack"));
    assert!(position("trellis ci unpack") < position("trellis publish"));
    assert!(!job(&text, "tag").contains("ci unpack"));
}

#[test]
fn nothing_is_tagged_or_prepared_unless_finalization_succeeds() {
    let tmp = repo(FINALIZE);
    let root = tmp.path();
    called(root, "sign.yml", &["ref"], true);
    refuses(root, "a string input `packages`");
    called(root, "sign.yml", &["ref", "packages"], true);
    generate(root);
    let text = read(root, RELEASE);
    let tag = job(&text, "tag");
    assert!(tag.contains("needs: [publish, finalize]"));
    assert!(tag.contains(
        "(needs.finalize.result == 'success' || needs.publish.outputs.packages == '[]')"
    ));
    assert!(tag.contains("trellis release finalize"));
    assert!(job(&text, "publish").contains("trellis release handoff"));
    // Preparation follows tagging, never publication alone.
    let prepare = job(&text, "prepare");
    assert!(prepare.contains("needs.tag.result == 'success'"));
    assert!(!prepare.contains("needs.publish.result"));
}

#[test]
fn finalization_needs_a_github_release_for_every_version() {
    let tmp = repo(FINALIZE);
    let root = tmp.path();
    called(root, "sign.yml", &["ref", "packages"], true);
    let config = read(root, "gleam.toml");
    write(
        &root.join("gleam.toml"),
        &format!("{config}\n[tools.trellis.publish]\npackage_tags = [\"major\"]\n"),
    );
    refuses(root, "needs an `exact` tag");
}

/// Each credential appears only in the job that needs it.
#[test]
fn credentials_stay_in_their_own_jobs() {
    let tmp = repo(&format!(
        "{QUALIFY}\npermissions = {{ id-token = \"write\" }}\n\
         [tools.trellis.ci.finalize]\nworkflow = \"./.github/workflows/sign.yml\"\n\
         permissions = {{ attestations = \"write\" }}"
    ));
    let root = tmp.path();
    called(root, "ci.yml", &["ref"], false);
    called(root, "sign.yml", &["ref", "packages"], true);
    generate(root);
    let text = read(root, RELEASE);
    for (needle, jobs) in [
        ("HEXPM_API_KEY", vec!["publish"]),
        ("RELEASE_APP", vec!["prepare"]),
        ("contents: write", vec!["tag"]),
        ("id-token: write", vec!["qualify"]),
        ("attestations: write", vec!["finalize"]),
        ("secrets: inherit", vec![]),
    ] {
        let found: Vec<&str> = ["qualify", "publish", "finalize", "tag", "prepare"]
            .into_iter()
            .filter(|name| {
                job(&text, name)
                    .lines()
                    .any(|line| line.contains(needle) && !line.contains("permission-contents"))
            })
            .collect();
        assert_eq!(found, jobs, "{needle}");
    }
}

#[test]
fn invalid_configuration_is_rejected() {
    let hook = |key: &str, body: &str| {
        format!("workflows = [\"release\"]\n[tools.trellis.ci.{key}]\n{body}")
    };
    let ci = "workflow = \"./.github/workflows/ci.yml\"";
    for (config, message) in [
        ("workflows = [\"deploy\"]".to_string(), "deploy"),
        (
            "workflows = [\"pr\"]\nbase = \"a b\"".to_string(),
            "ci.base",
        ),
        (
            hook("qualify", "workflow = \"ci.yml\""),
            "ci.qualify.workflow",
        ),
        (
            hook("finalize", "workflow = \"other/repo/x.yml@v1\""),
            "ci.finalize.workflow",
        ),
        (
            QUALIFY.replace("release", "pr"),
            "`ci.qualify` applies only to the `release` workflow",
        ),
        (
            hook(
                "qualify",
                &format!("{ci}\npermissions = {{ contents = \"write\" }}"),
            ),
            "cannot grant `contents: write`",
        ),
        (
            hook("qualify", &format!("{ci}\nartifact_paths = [\"../x\"]")),
            "inside the workspace",
        ),
        (
            "workflows = [\"release\"]\nprepare_command = \"echo ${{ secrets.X }}\"".to_string(),
            "ci.prepare_command",
        ),
        (
            "workflows = [\"pr\"]\nprepare_command = \"just prepare\"".to_string(),
            "`ci.prepare_command` applies only",
        ),
    ] {
        let tmp = repo(&config);
        refuses(tmp.path(), message);
    }
    let tmp = tempfile::tempdir().unwrap();
    copy_fixture_to(tmp.path());
    init_repo(tmp.path());
    refuses(tmp.path(), "[tools.trellis.ci]");
}

#[test]
fn the_prepare_command_runs_without_the_app_token() {
    let tmp =
        repo("workflows = [\"release\"]\nprepare_command = \"env > seen && echo \\\"$HOME\\\"\"");
    generate(tmp.path());
    let workflow = read(tmp.path(), RELEASE);
    assert!(job(&workflow, "prepare").contains("setup-beam"));
    assert!(workflow.contains(r#"PREPARE_COMMAND: "env > seen && echo \"$HOME\"""#));

    let work = tempfile::tempdir().unwrap();
    let (bin, log) = fake_trellis(work.path());
    let output = std::process::Command::new("bash")
        .args([
            "-eo",
            "pipefail",
            "-c",
            &script(&workflow, "Create or update the release PR"),
        ])
        .current_dir(work.path())
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .envs([("INPUT_PRE", ""), ("INPUT_SET", ""), ("INPUT_BUMP", "")])
        .env("PREPARE_COMMAND", "env > seen && echo \"$HOME\"")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let args = fs::read_to_string(log).unwrap();
    let command = args.split_once("--prepare-command\n").unwrap().1.trim_end();
    // Run it as `release pr` does.
    let status = std::process::Command::new("sh")
        .args(["-c", command])
        .current_dir(work.path())
        .envs([("GITHUB_TOKEN", "app"), ("GH_TOKEN", "app")])
        .status()
        .unwrap();
    assert!(status.success());
    let seen = fs::read_to_string(work.path().join("seen")).unwrap();
    assert!(!seen.contains("TOKEN=app"), "{seen}");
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
