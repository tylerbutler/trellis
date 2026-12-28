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
fn mise_installs_the_tools_that_the_repository_pins() {
    let tmp = repo("workflows = [\"pr\", \"release\"]");
    let root = tmp.path();
    generate(root);
    let release = read(root, RELEASE);
    let publish = job(&release, "publish");
    assert!(
        publish.contains("jdx/mise-action@") && !publish.contains("install"),
        "{publish}"
    );
    for text in [release.as_str(), &read(root, PR)] {
        assert!(
            !text.contains("setup-beam") && !text.contains("curl"),
            "{text}"
        );
        assert!(text.contains("TRELLIS_VERSION: \""));
        assert!(text.contains("mise use --global \"github:tylerbutler/trellis@$TRELLIS_VERSION\""));
    }
    // Jobs that only run trellis do not wait for Erlang.
    assert!(job(&release, "tag").contains("install: false"));
    assert!(job(&release, "prepare").contains("install: false"));
    // `doctor` compares the installed Gleam with .tool-versions.
    assert!(read(root, PR).contains("install_args: \"gleam\""));

    // Pins can be spread over the files that mise reads.
    write(&root.join(".tool-versions"), "erlang 28.1\n");
    refuses(root, "`gleam`");
    write(&root.join(".mise.toml"), "[tools]\ngleam = \"1.19.2\"\n");
    generate(root);
    assert!(read(root, PR).contains("install: false"));
}

#[test]
fn a_trellis_pin_in_mise_is_the_only_one() {
    for (key, table) in [
        (
            "github:tylerbutler/trellis",
            "[tools.\"github:tylerbutler/trellis\"]\nversion = \"1.10.0\"\n",
        ),
        ("trellis", "[tools]\ntrellis = \"1.10.0\"\n"),
    ] {
        let tmp = repo("workflows = [\"pr\", \"release\"]");
        let root = tmp.path();
        generate(root);
        write(&root.join("mise.toml"), table);
        check(root).code(1);
        generate(root);
        check(root).success();
        let release = read(root, RELEASE);
        for text in [release.as_str(), &read(root, PR)] {
            assert!(!text.contains("TRELLIS_VERSION:"), "{text}");
            assert!(!text.contains("mise use"), "{text}");
        }
        for name in ["tag", "prepare"] {
            assert!(job(&release, name).contains(&format!("install_args: \"{key}\"")));
        }
        assert!(read(root, PR).contains(&format!("install_args: \"gleam {key}\"")));
    }
}

#[test]
fn dependencies_that_build_with_rebar3_need_a_pin_for_it() {
    let tmp = repo("workflows = [\"release\"]");
    let root = tmp.path();
    write(
        &root.join("packages/lat_core/manifest.toml"),
        "packages = [\n  { name = \"telemetry\", version = \"1.3.0\", build_tools = [\"rebar3\"] },\n]\n",
    );
    refuses(root, "`rebar`");
    write(
        &root.join(".tool-versions"),
        "erlang 28.1\ngleam 1.19.2\nrebar 3.25.0\n",
    );
    generate(root);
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
    assert!(!text.contains("HEXPM") && text.contains("install: false"));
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
    assert!(text.contains("working_directory: \"gleam\""), "{text}");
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
    assert!(job(&text, "publish").contains("needs: [authorize, qualify]"));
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
    assert!(tag.contains("needs: [authorize, publish, finalize]"));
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
        (
            "workflows = [\"release\"]\nactivation_variable = \"bad-name\"".to_string(),
            "ci.activation_variable",
        ),
        (
            "workflows = [\"pr\"]\nactivation_variable = \"RELEASES_ENABLED\"".to_string(),
            "`ci.activation_variable` applies only",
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
    // It can use every tool that the repository pins.
    assert!(!job(&workflow, "prepare").contains("install: false"));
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
fn activation_requires_literal_true_before_event_access() {
    let tmp = repo("workflows = [\"release\"]\nactivation_variable = \"RELEASES_ENABLED\"");
    generate(tmp.path());
    let workflow = read(tmp.path(), RELEASE);
    let activation = script(&workflow, "Check release activation");
    for (value, expected) in [
        ("", "enabled=false\n"),
        ("false", "enabled=false\n"),
        ("TRUE", "enabled=false\n"),
        ("true ", "enabled=false\n"),
        ("true", "enabled=true\n"),
    ] {
        let output = tmp.path().join("activation-output");
        fs::write(&output, "").unwrap();
        let result = std::process::Command::new("bash")
            .args(["-eo", "pipefail", "-c", &activation])
            .env("ACTIVATION_VALUE", value)
            .env("GITHUB_OUTPUT", &output)
            .env("GITHUB_EVENT_PATH", "/event-must-not-be-read")
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(fs::read_to_string(output).unwrap(), expected);
    }
}

fn release_pr() -> serde_json::Value {
    serde_json::json!({
        "number": 7,
        "state": "closed",
        "merged": true,
        "merged_at": "2026-12-28T00:00:00Z",
        "merge_commit_sha": "a".repeat(40),
        "head": {
            "ref": "release/pending",
            "sha": "b".repeat(40),
            "repo": {"full_name": "owner/demo"}
        },
        "base": {"ref": "main", "repo": {"full_name": "owner/demo"}}
    })
}

fn authorization(
    workflow: &str,
    event_pr: &serde_json::Value,
    live: &serde_json::Value,
    comparison: &str,
    closed: &serde_json::Value,
) -> (bool, String, String) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for (file, value) in [
        (
            "event.json",
            serde_json::json!({"action": "closed", "number": 7, "pull_request": event_pr}),
        ),
        ("pr.json", live.clone()),
        ("comparison.json", serde_json::json!({"status": comparison})),
        ("closed.json", closed.clone()),
    ] {
        write(&root.join(file), &serde_json::to_string(&value).unwrap());
    }
    let bin = root.join("bin");
    write(
        &bin.join("gh"),
        "#!/bin/sh\nprintf '%s\\n' \"$2\" >> \"$FAKE_API/calls\"\n\
         case \"$2\" in\n\
         repos/owner/demo/pulls/7) cat \"$FAKE_API/pr.json\";;\n\
         repos/owner/demo/compare/*) cat \"$FAKE_API/comparison.json\";;\n\
         repos/owner/demo/pulls\\?*) cat \"$FAKE_API/closed.json\";;\n\
         *) exit 5;;\nesac\n",
    );
    make_executable(&bin.join("gh"));
    let output_path = root.join("outputs");
    write(&output_path, "");
    write(&root.join("calls"), "");
    let result = std::process::Command::new("bash")
        .args([
            "-eo",
            "pipefail",
            "-c",
            &script(workflow, "Authorize release event"),
        ])
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("FAKE_API", root)
        .env("BASE_BRANCH", "main")
        .env("GITHUB_REPOSITORY", "owner/demo")
        .env("GITHUB_EVENT_NAME", "pull_request")
        .env("GITHUB_EVENT_PATH", root.join("event.json"))
        .env("GITHUB_REF", "refs/heads/main")
        .env("GITHUB_OUTPUT", &output_path)
        .output()
        .unwrap();
    (
        result.status.success(),
        fs::read_to_string(output_path).unwrap(),
        fs::read_to_string(root.join("calls")).unwrap(),
    )
}

#[test]
fn only_the_live_exact_merge_can_authorize_publication() {
    let tmp = repo("workflows = [\"release\"]");
    generate(tmp.path());
    let workflow = read(tmp.path(), RELEASE);
    let pr = release_pr();
    let (success, outputs, calls) =
        authorization(&workflow, &pr, &pr, "ahead", &serde_json::json!([pr]));
    assert!(success, "{outputs}\n{calls}");
    assert!(
        outputs.lines().any(|line| line == "publish=true"),
        "{outputs}"
    );

    for field in ["merge_commit_sha", "state", "merged"] {
        let mut changed = pr.clone();
        changed[field] = match field {
            "merge_commit_sha" => serde_json::json!("c".repeat(40)),
            "state" => serde_json::json!("open"),
            _ => serde_json::json!(false),
        };
        let (success, outputs, _) =
            authorization(&workflow, &pr, &changed, "ahead", &serde_json::json!([]));
        assert!(!success, "{field}");
        assert!(!outputs.contains("publish=true"), "{field}: {outputs}");
    }
    let (success, outputs, _) =
        authorization(&workflow, &pr, &pr, "behind", &serde_json::json!([]));
    assert!(!success);
    assert!(!outputs.contains("publish=true"));

    for (event, live, closed) in [
        (pr.clone(), serde_json::Value::Null, serde_json::json!([])),
        (pr.clone(), pr.clone(), serde_json::json!({})),
        (
            pr.clone(),
            pr.clone(),
            serde_json::Value::Array(vec![pr.clone(); 100]),
        ),
        (
            {
                let mut event = pr.clone();
                event["number"] = serde_json::json!(8);
                event
            },
            pr.clone(),
            serde_json::json!([]),
        ),
    ] {
        let (success, outputs, _) = authorization(&workflow, &event, &live, "ahead", &closed);
        assert!(!success);
        assert!(!outputs.contains("publish=true"));
    }

    let mut newer = pr.clone();
    newer["number"] = serde_json::json!(8);
    newer["merge_commit_sha"] = serde_json::json!("c".repeat(40));
    newer["merged_at"] = serde_json::json!("2026-12-28T00:01:00Z");
    let (success, outputs, _) = authorization(
        &workflow,
        &pr,
        &pr,
        "ahead",
        &serde_json::json!([newer, pr]),
    );
    assert!(!success);
    assert!(!outputs.contains("publish=true"));
}

#[test]
fn forked_or_unrelated_events_do_not_contact_github() {
    let tmp = repo("workflows = [\"release\"]");
    generate(tmp.path());
    let workflow = read(tmp.path(), RELEASE);
    for (pointer, value) in [
        ("/head/repo/full_name", serde_json::json!("fork/demo")),
        ("/head/ref", serde_json::json!("feature")),
        ("/base/ref", serde_json::json!("other")),
        ("/merged", serde_json::json!(false)),
    ] {
        let mut pr = release_pr();
        *pr.pointer_mut(pointer).unwrap() = value;
        let (success, outputs, calls) =
            authorization(&workflow, &pr, &pr, "ahead", &serde_json::json!([]));
        assert!(success, "{pointer}");
        assert!(!outputs.contains("publish=true"), "{pointer}: {outputs}");
        assert!(calls.is_empty(), "{pointer}: {calls}");
    }
}

#[test]
fn base_events_prepare_but_cannot_reauthorize_publication() {
    let tmp = repo("workflows = [\"release\"]");
    generate(tmp.path());
    let workflow = read(tmp.path(), RELEASE);
    for event in ["push", "workflow_dispatch"] {
        for require_publish in ["false", "true"] {
            for branch in ["main", "other"] {
                let output = tmp.path().join("base-event-output");
                fs::write(&output, "").unwrap();
                let result = std::process::Command::new("bash")
                    .args([
                        "-eo",
                        "pipefail",
                        "-c",
                        &script(&workflow, "Authorize release event"),
                    ])
                    .env("GITHUB_EVENT_NAME", event)
                    .env("GITHUB_REF", format!("refs/heads/{branch}"))
                    .env("BASE_BRANCH", "main")
                    .env("REQUIRE_PUBLISH", require_publish)
                    .env("GITHUB_EVENT_PATH", "/event-must-not-be-read")
                    .env("GITHUB_OUTPUT", &output)
                    .output()
                    .unwrap();
                let outputs = fs::read_to_string(output).unwrap();
                assert!(!outputs.contains("publish=true"));
                if require_publish == "true" {
                    assert!(!result.status.success(), "{event}: {branch}");
                } else {
                    assert!(result.status.success(), "{result:?}");
                    assert_eq!(
                        outputs,
                        format!("publish=false\nprepare={}\n", branch == "main")
                    );
                }
            }
        }
    }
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
