//! End-to-end tests for `trellis publish`.

mod common;

use common::{copy_fixture_to, install_fake_gleam, trellis_with_local_http as trellis, write};
use predicates::prelude::*;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write as IoWrite};
use std::net::TcpListener;
use std::path::Path;

fn mock_hex(versions: Vec<(&'static str, Vec<&'static str>)>) -> String {
    serve_hex(move |path| {
        let package = path.rsplit('/').next()?;
        let (_, released) = versions.iter().find(|(name, _)| *name == package)?;
        let releases: Vec<_> = released
            .iter()
            .map(|v| serde_json::json!({"version":v}))
            .collect();
        Some(
            serde_json::json!({"releases":releases})
                .to_string()
                .into_bytes(),
        )
    })
}

fn serve_hex(response: impl Fn(&str) -> Option<Vec<u8>> + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/api", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let mut request = Vec::new();
            // Read until end of headers (requests have no body).
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        request.extend_from_slice(&buf[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let request = String::from_utf8_lossy(&request);
            let path = request.split_whitespace().nth(1).unwrap_or("");
            let auth = request
                .lines()
                .find(|line| line.to_lowercase().starts_with("authorization:"));
            assert_eq!(
                auth.map(|line| line.split_once(':').unwrap().1.trim()),
                path.ends_with("/staged").then_some("test-key")
            );
            let body = response(path);
            let status = if body.as_deref() == Some(b"forbidden") {
                "403 Forbidden"
            } else if body.is_some() {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let body = body.unwrap_or_default();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });
    base
}
// ---- publish --------------------------------------------------------------

#[test]
fn publish_rewrites_path_deps_and_restores_the_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);
    let hex = mock_hex(vec![("lat_core", vec!["1.2.0"])]); // lat_mid: 404

    let original = fs::read_to_string(root.join("packages/lat_mid/gleam.toml")).unwrap();
    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "lat_mid"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "rewrote lat_core -> \">= 1.2.0 and < 2.0.0\"",
        ))
        .stdout(predicate::str::contains("[lat_mid] published 0.5.0"));

    // Validation and publish ran, in order, in the package directory.
    let log = fs::read_to_string(root.join(".fake/gleam-log")).unwrap();
    assert_eq!(
        log,
        concat!(
            "lat_mid gleam format --check\n",
            "lat_mid gleam deps download\n",
            "lat_mid gleam build --warnings-as-errors\n",
            "lat_mid gleam test\n",
            "lat_mid gleam deps download\n",
            "lat_mid gleam publish --yes\n",
        )
    );
    // gleam publish saw the rewritten manifest…
    let published = fs::read_to_string(root.join(".fake/published-lat_mid.toml")).unwrap();
    assert!(published.contains("lat_core = \">= 1.2.0 and < 2.0.0\""));
    assert!(!published.contains("path"));
    // …but the repo shows the original afterwards.
    assert_eq!(
        fs::read_to_string(root.join("packages/lat_mid/gleam.toml")).unwrap(),
        original
    );
}

#[test]
fn publish_restores_the_pre_validation_lockfile_or_its_absence() {
    for step in ["success", "build", "publish", "INT", "TERM", "deps-INT"] {
        for present in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            copy_fixture_to(root);
            let member = root.join("packages/lat_mid");
            let manifest = member.join("gleam.toml");
            let original = fs::read(&manifest).unwrap();
            let lock = member.join("manifest.toml");
            if !present {
                fs::remove_file(&lock).unwrap();
            }
            let before = present.then(|| fs::read(&lock).unwrap());
            let gleam = root.join("fake-gleam.sh");
            write(
                &gleam,
                r#"#!/bin/sh
set -eu
case "$1" in
  deps)
    if [ "$STEP" = deps-INT ] && grep -Fq 'lat_core = ">= 1.2.0' gleam.toml; then
      echo 'source = "hex"' > manifest.toml
      kill -INT "$PPID"; sleep 0.1; echo late > manifest.toml
    fi ;;
  build) echo validated > manifest.toml ;;
  publish)
    grep -q 'lat_core = ">= 1.2.0' gleam.toml
    echo 'source = "hex"' > manifest.toml
    touch published
    case "$STEP" in
      INT) kill -INT "$PPID"; sleep 0.1; echo late > manifest.toml ;;
      TERM)
        # A launcher waits for Gleam instead of replacing itself with exec.
        sh -c 'kill -TERM "$1"; sleep 0.2; echo late > manifest.toml' gleam "$PPID"
        wait ;;
    esac ;;
esac
test "$1" != "$STEP"
"#,
            );
            common::make_executable(&gleam);
            let mut cmd = trellis(root);
            cmd.env("TRELLIS_GLEAM_BIN", &gleam)
                .env("TRELLIS_HEX_API_URL", mock_hex(vec![]))
                .env("STEP", step)
                .args(["publish", "lat_mid"]);
            match step {
                "success" => cmd.assert().success(),
                "INT" | "TERM" | "deps-INT" => cmd
                    .assert()
                    .code(3)
                    .stderr(predicate::str::contains("publish interrupted")),
                _ => cmd.assert().code(3),
            };
            assert_eq!(
                member.join("published").exists(),
                !matches!(step, "build" | "deps-INT")
            );
            assert_eq!(fs::read(&manifest).unwrap(), original, "{step}");
            match before {
                Some(bytes) => assert_eq!(fs::read(&lock).unwrap(), bytes, "{step}"),
                None => assert!(!lock.try_exists().unwrap(), "{step}"),
            }
        }
    }
}

#[test]
fn publish_preserves_edits_to_gleam_toml_during_validation() {
    for status in ["0", "1"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        copy_fixture_to(root);
        let member = root.join("packages/lat_mid");
        let manifest = member.join("gleam.toml");
        let original = fs::read_to_string(&manifest).unwrap();
        let gleam = root.join("fake-gleam.sh");
        write(
            &gleam,
            r#"#!/bin/sh
case "$1" in
  format) echo '# local edit' >> gleam.toml; exit "$FORMAT_STATUS" ;;
  publish) touch published ;;
esac
"#,
        );
        common::make_executable(&gleam);
        trellis(root)
            .env("TRELLIS_GLEAM_BIN", &gleam)
            .env("TRELLIS_HEX_API_URL", mock_hex(vec![]))
            .env("FORMAT_STATUS", status)
            .args(["publish", "lat_mid"])
            .assert()
            .code(3);
        assert_eq!(
            fs::read_to_string(&manifest).unwrap(),
            format!("{original}# local edit\n")
        );
        assert!(!member.join("published").exists());
    }
}

#[test]
fn publish_refuses_to_validate_if_the_lockfile_cannot_be_saved() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let lock = root.join("packages/lat_mid/manifest.toml");
    fs::remove_file(&lock).unwrap();
    std::os::unix::fs::symlink("missing", &lock).unwrap();
    trellis(root)
        .env("TRELLIS_GLEAM_BIN", install_fake_gleam(root))
        .env("TRELLIS_HEX_API_URL", mock_hex(vec![]))
        .args(["publish", "lat_mid"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("manifest.toml"));
    assert!(lock.is_symlink());
    assert!(!root.join(".fake/gleam-log").exists());
}

#[test]
fn publish_clears_the_stale_dependency_tree_before_publishing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);
    let hex = mock_hex(vec![("lat_core", vec!["1.2.0"])]); // lat_mid: 404

    // Stand in for what validation leaves behind: a dependency tree gleam
    // resolved while lat_core was still a path dep, alongside compiled output.
    let packages = root.join("packages/lat_mid/build/packages");
    fs::create_dir_all(&packages).unwrap();
    write(&packages.join("lat_core.config_fingerprint"), "stale");
    let compiled = root.join("packages/lat_mid/build/dev/erlang/lat_mid");
    fs::create_dir_all(&compiled).unwrap();
    write(&compiled.join("lat_mid.app"), "compiled");

    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "lat_mid"])
        .assert()
        .success();

    // The second download must start without the stale path dependencies.
    // The fake Gleam logs the state but does not populate build/packages.
    let state = fs::read_to_string(root.join(".fake/build-state")).unwrap();
    assert_eq!(
        state,
        concat!(
            "lat_mid format present\n",
            "lat_mid deps present\n",
            "lat_mid build present\n",
            "lat_mid test present\n",
            "lat_mid deps absent\n",
            "lat_mid publish absent\n",
        )
    );
    // Only the resolved-dependency half is stale; compiled output survives.
    assert!(
        compiled.join("lat_mid.app").exists(),
        "clearing the dependency tree must not throw away compiled artifacts"
    );
}

#[test]
fn publish_keeps_the_dependency_tree_when_nothing_is_rewritten() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);
    let hex = mock_hex(vec![]); // nothing published yet

    // lat_core has no path deps, so its manifest is published as-is and its
    // dependency tree stays valid throughout — no reason to pay for a refetch.
    let packages = root.join("packages/lat_core/build/packages");
    fs::create_dir_all(&packages).unwrap();
    write(&packages.join("gleam.lock"), "");

    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "lat_core"])
        .assert()
        .success();

    let state = fs::read_to_string(root.join(".fake/build-state")).unwrap();
    assert!(
        state.contains("lat_core publish present"),
        "unrewritten package should keep its dependency tree:\n{state}"
    );
    assert!(packages.join("gleam.lock").exists());
}

#[test]
fn publish_skips_versions_already_on_hex() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);
    let hex = mock_hex(vec![("lat_core", vec!["1.1.0", "1.2.0"])]);

    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "lat_core"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "1.2.0 is already on Hex; skipping",
        ));
    assert!(
        !root.join(".fake/gleam-log").exists(),
        "no gleam command should run"
    );
}

#[test]
fn publish_all_untagged_goes_in_topological_order_and_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);
    // lat_core already published at the current version; the others aren't.
    let hex = mock_hex(vec![("lat_core", vec!["1.2.0"])]);

    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "--all-untagged"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "[lat_core] 1.2.0 is already on Hex",
        ))
        .stdout(predicate::str::contains("[lat_mid] published 0.5.0"))
        .stdout(predicate::str::contains("[lat_cli] published 0.3.1"));

    let log = fs::read_to_string(root.join(".fake/gleam-log")).unwrap();
    let mid = log.find("lat_mid gleam publish").unwrap();
    let cli = log.find("lat_cli gleam publish").unwrap();
    assert!(
        mid < cli,
        "dependency must publish before dependent:\n{log}"
    );
    assert!(
        !log.contains("package_a"),
        "@release-excluded members never publish"
    );
}

#[test]
fn publish_then_tag_recovers_partial_hex_and_github_success_on_the_same_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    common::add_fragment(root, "lat_core", "Added", "release candidate");
    trellis(root)
        .args(["version", "apply", "--pre", "rc"])
        .assert()
        .success();
    common::init_repo(root);
    let remote = common::bare_origin(root);
    let approved = common::commit_of(root, "HEAD");
    let api = common::mock_github(root);
    let gleam = root.join("fake-gleam.sh");
    write(
        &gleam,
        &format!(
            "#!/bin/sh\nset -eu\nroot='{}'\n\
             echo \"$(basename \"$PWD\") gleam $*\" >> \"$root/.fake/gleam-log\"\n\
             if [ \"$1\" = publish ]; then\n\
               if [ -f \"$root/.fake/fail-publish\" ] && [ \"$(basename \"$PWD\")\" = lat_mid ]; then exit 1; fi\n\
               cp gleam.toml \"$root/.fake/published-$(basename \"$PWD\").toml\"\n\
             fi\n",
            root.display()
        ),
    );
    common::make_executable(&gleam);
    write(&root.join(".fake/fail-publish"), "");
    let run = |hex: &str| {
        let mut command = std::process::Command::new("bash");
        command
            .current_dir(root)
            .args(["-e", "-c", "\"$TRELLIS_BIN\" publish --all-untagged\n\"$TRELLIS_BIN\" tag create --push --github-release"])
            .env("TRELLIS_BIN", assert_cmd::cargo::cargo_bin!("trellis"))
            .env("TRELLIS_GLEAM_BIN", &gleam)
            .env("TRELLIS_HEX_API_URL", hex)
            .env("TRELLIS_GITHUB_API_URL", &api)
            .env("TRELLIS_GITHUB_REPO", "example/repo")
            .env("GITHUB_TOKEN", "test-token");
        for var in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            command.env_remove(var);
        }
        command.output().unwrap()
    };
    let failed = run(&mock_hex(vec![]));
    assert!(!failed.status.success());
    assert!(root.join(".fake/published-lat_core.toml").exists());
    assert!(!root.join(".fake/published-lat_mid.toml").exists());
    assert_eq!(common::git_stdout(remote.path(), &["tag", "--list"]), "");
    assert!(!root.join(".fake/github-log").exists());
    assert_eq!(common::version_of(root, "lat_mid"), "0.5.1-rc.0");

    fs::remove_file(root.join(".fake/fail-publish")).unwrap();
    write(&root.join(".fake/fail-release-lat_mid-v0.5.1-rc.0"), "");
    let failed_tagging = run(&mock_hex(vec![("lat_core", vec!["1.3.0-rc.0"])]));
    assert!(!failed_tagging.status.success());
    assert!(String::from_utf8_lossy(&failed_tagging.stderr).contains("release unavailable"));
    assert!(root.join(".fake/published-lat_cli.toml").exists());
    assert!(root.join(".fake/release-lat_core-v1.3.0-rc.0").exists());
    assert_eq!(
        common::commit_of(remote.path(), "lat_mid-v0.5.1-rc.0"),
        approved
    );
    let log = fs::read_to_string(root.join(".fake/gleam-log")).unwrap();
    assert_eq!(log.matches("lat_core gleam publish").count(), 1);
    assert!(
        log.rfind("lat_mid gleam publish").unwrap() < log.find("lat_cli gleam publish").unwrap()
    );

    fs::remove_file(root.join(".fake/fail-release-lat_mid-v0.5.1-rc.0")).unwrap();
    let published = mock_hex(vec![
        ("lat_core", vec!["1.3.0-rc.0"]),
        ("lat_mid", vec!["0.5.1-rc.0"]),
        ("lat_cli", vec!["0.3.2-rc.0"]),
    ]);
    for _ in 0..2 {
        let retry = run(&published);
        assert!(
            retry.status.success(),
            "{}",
            String::from_utf8_lossy(&retry.stderr)
        );
    }
    assert_eq!(
        fs::read_to_string(root.join(".fake/gleam-log")).unwrap(),
        log
    );
    for tag in [
        "lat_core-v1.3.0-rc.0",
        "lat_mid-v0.5.1-rc.0",
        "lat_cli-v0.3.2-rc.0",
    ] {
        assert_eq!(common::commit_of(remote.path(), tag), approved);
        assert!(root.join(format!(".fake/release-{tag}")).exists());
    }
    assert_eq!(common::commit_of(root, "HEAD"), approved);
}

#[test]
fn publish_dry_run_reports_without_running_gleam() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);
    let hex = mock_hex(vec![]);

    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "lat_mid", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[lat_mid] would publish 0.5.0"))
        .stdout(predicate::str::contains(
            "lat_core -> \">= 1.2.0 and < 2.0.0\"",
        ));
    assert!(!root.join(".fake/gleam-log").exists());
}

#[test]
fn report_skips_dry_runs_and_existing_versions_and_requires_a_fresh_path() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);
    let hex = mock_hex(vec![("lat_core", vec!["1.2.0"])]);
    let run = || {
        let mut cmd = trellis(root);
        cmd.env("TRELLIS_GLEAM_BIN", &gleam)
            .env("TRELLIS_HEX_API_URL", &hex)
            .args(["publish", "--report", "report.json"]);
        cmd
    };
    run()
        .args(["--all-untagged", "--dry-run"])
        .assert()
        .success();
    let path = root.join("report.json");
    let report = fs::read(&path).unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&report).unwrap();
    assert_eq!(doc["schema"], "trellis.publish/1");
    let rows = doc["packages"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .all(|row| row["outcome"] == "skipped" && row.get("sha256").is_none())
    );
    run().arg("lat_mid").assert().failure();
    assert_eq!(fs::read(path).unwrap(), report);
    fs::create_dir(root.join("packages/lat_mid/priv")).unwrap();
    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args([
            "publish",
            "lat_mid",
            "--report",
            "packages/lat_mid/priv/report.json",
        ])
        .assert()
        .failure();
    assert!(!root.join("packages/lat_mid/priv/report.json").exists());
    trellis(&root.join("packages/lat_mid"))
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "--dry-run", "lat_mid", "--report", "nested.json"])
        .assert()
        .success();
    assert!(root.join("nested.json").exists());
    assert!(!root.join(".fake/gleam-log").exists());
}

fn report_fixture(root: &Path, scenario: &'static str) -> assert_cmd::Command {
    copy_fixture_to(root);
    let script = root.join("fake-gleam.sh");
    write(
        &script,
        r#"#!/bin/sh
set -eu
package=${PWD##*/}
if [ "$1" = publish ]; then
  echo 'source = "hex"' > manifest.toml
  if [ "$CASE" = restore_failed ]; then mv manifest.toml saved; mkdir manifest.toml; fi
fi
cd "$FAKE_ROOT"
if [ "$1" = format ] && [ "$package" = "${FAIL_VALIDATION:-}" ]; then exit 1; fi
if [ "$1" = --version ]; then
  if [ "$CASE" = unsupported ]; then echo 'gleam 9.0.0'; else echo 'gleam 1.19.2'; fi
  exit 0
fi
reject() {
  echo 'error: Hex API failure' >&2
  echo 'There was a problem when using the Hex API.' >&2
  echo 'This was error from the Hex client library:' >&2
  if [ "$CASE" = ambiguous ]; then echo 'Unexpected response from Hex:' >&2; fi
  echo '    The rate limit for the Hex API has been exceeded' >&2
  exit 1
}
case "$*" in
  "publish --yes")
    if [ "$CASE" = approval ] || [ "$CASE" = docs_stage ]; then
      echo "$package" >> calls
      touch "$package-upload"
      case "$package" in
        lat_mid) version=0.5.0 ;;
        lat_cli) version=0.3.1 ;;
        *) version=1.0.0 ;;
      esac
      echo " INFO Generated Hex package inner checksum checksum=$INNER" >&2
      echo " Publishing $package v$version" >&2
      echo ' INFO Publishing package, replace: false' >&2
      echo ' Publishing documentation' >&2
      echo ' INFO publishing_documentation' >&2
      echo ' Published package and documentation' >&2
      exit 0
    fi
    echo package >> calls
    [ "$package" = lat_mid ] || exit 1
    [ "$CASE" != noop ] || exit 0
    [ "$GLEAM_LOG" = gleam_cli::publish=info,gleam_core::hex=info ]
    echo " INFO Generated Hex package inner checksum checksum=$INNER" >&2
    if [ "$CASE" = duplicate_checksum ]; then echo " INFO Generated Hex package inner checksum checksum=$INNER" >&2; fi
    echo ' Publishing lat_mid v0.5.0' >&2
    echo ' INFO Publishing package, replace: false' >&2
    [ "$CASE" != ambiguous ] || reject
    [ "$CASE" != exhausted ] || reject
    if [ "$CASE" = reject ] || [ "$CASE" = race ] || [ "$CASE" = staged_race ]; then
      if [ ! -f rejected ]; then touch rejected; reject; fi
    fi
    [ "$CASE" != lost_before ] || exit 1
    echo accepted >> writes
    [ "$CASE" != lost_after ] || exit 1
    if [ "$CASE" != missing_docs_event ]; then echo ' Publishing documentation' >&2; fi
    echo ' INFO publishing_documentation' >&2
    [ "$CASE" != missing_docs_event ] || reject
    [ "$CASE" != docs_failed ] || exit 1
    [ "$CASE" != docs_rejected ] || reject
    [ "$CASE" != docs_race ] || reject
    [ "$CASE" != docs_replaced ] || reject
    [ "$CASE" != existing_docs ] || { touch docs; reject; }
    touch docs
    [ "$CASE" != lost_docs ] || exit 1
    [ "$CASE" != missing_completion ] || exit 0
    echo '  Published package and documentation' >&2
    if [ "$CASE" = conflicting ]; then echo 'error: conflicting result' >&2; fi
    if [ "$CASE" = duplicate ]; then echo '  Published package and documentation' >&2; fi
    ;;
  "docs publish")
    echo docs >> calls
    echo ' Publishing documentation' >&2
    echo ' INFO publishing_documentation' >&2
    touch docs
    echo '  Published documentation' >&2
    ;;
esac
"#,
    );
    common::make_executable(&script);
    let inner: String = Sha256::digest(b"3metacontents")
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect();
    let mut tar = tar::Builder::new(Vec::new());
    for (name, value) in [
        ("VERSION", "3"),
        ("metadata.config", "meta"),
        ("contents.tar.gz", "contents"),
        ("CHECKSUM", &inner),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(value.len() as u64);
        tar.append_data(&mut header, name, value.as_bytes())
            .unwrap();
        if scenario == "duplicate_entry" && name == "VERSION" {
            tar.append_data(&mut header, name, value.as_bytes())
                .unwrap();
        }
    }
    let bytes = tar.into_inner().unwrap();
    let outer: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    write(&root.join("expected-sha256"), &outer);
    let dir = root.to_owned();
    let api = serve_hex(move |path| {
        let stage = |kind: &str, status: &str| {
            Some(serde_json::json!({
                "name":"lat_mid", "version":"0.5.0", "kind":kind, "status":status, "checksum":outer
            }).to_string().into_bytes())
        };
        let approved = dir.join("approved").exists();
        match path {
            "/api/packages/lat_core/releases/1.2.0" => Some(
                serde_json::json!({
                    "version":"1.2.0", "package_url":"https://hex.pm/api/packages/lat_core",
                    "checksum":outer, "has_docs":true
                })
                .to_string()
                .into_bytes(),
            ),
            "/api/packages/lat_mid/releases/0.5.0/staged" => match scenario {
                "approval" if dir.join("lat_mid-upload").exists() => {
                    stage("release", if approved { "approved" } else { "staged" })
                }
                "staged_race" if dir.join("rejected").exists() => stage("release", "staged"),
                "expired" | "rejected" | "invalid" => stage("release", scenario),
                "missing_approved" => stage("release", "approved"),
                "wrong_kind" => stage("docs", "staged"),
                "forbidden" => {
                    let mut requests = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(dir.join("stage-requests"))
                        .unwrap();
                    writeln!(requests, "stage").unwrap();
                    Some(b"forbidden".to_vec())
                }
                _ => None,
            },
            "/api/packages/lat_mid/releases/0.5.0/docs/staged" => match scenario {
                "docs_stage" if dir.join("lat_mid-upload").exists() => {
                    stage("docs", if approved { "approved" } else { "staged" })
                }
                "docs_race" if dir.join("writes").exists() => stage("docs", "staged"),
                _ => None,
            },
            _ if matches!(scenario, "approval" | "docs_stage") => {
                if path.starts_with("/api/tarballs/") {
                    return Some(bytes.clone());
                }
                let (name, version) = path
                    .strip_prefix("/api/packages/")?
                    .split_once("/releases/")?;
                if version.contains('/')
                    || !dir.join(format!("{name}-upload")).exists()
                    || (scenario == "approval" && name == "lat_mid" && !approved)
                {
                    return None;
                }
                Some(serde_json::json!({
                    "version":version, "package_url":format!("https://hex.pm/api/packages/{name}"),
                    "checksum":outer, "has_docs": name != "lat_mid" || approved
                }).to_string().into_bytes())
            }
            "/api/packages/lat_mid/releases/0.5.0" => {
                if scenario == "race" && dir.join("rejected").exists() {
                    return Some(
                        serde_json::json!({
                            "version":"0.5.0", "package_url":"https://hex.pm/api/packages/lat_mid",
                            "checksum":outer, "has_docs":true
                        })
                        .to_string()
                        .into_bytes(),
                    );
                }
                if !dir.join("calls").exists() {
                    return None;
                }
                let checked = dir.join("read-release");
                let prior_read = checked.exists();
                write(&checked, "");
                if !dir.join("writes").exists() || scenario == "staged" {
                    return None;
                }
                if scenario == "delayed" && !prior_read {
                    return None;
                }
                let checksum = if (scenario == "wrong_outer" && !prior_read)
                    || (scenario == "docs_replaced" && prior_read)
                {
                    "0".repeat(64)
                } else {
                    outer.clone()
                };
                let package_url = if scenario == "wrong_release" {
                    "https://hex.pm/api/packages/lat_core"
                } else {
                    "https://hex.pm/api/packages/lat_mid"
                };
                Some(serde_json::json!({
                    "version":"0.5.0", "package_url":package_url,
                    "checksum":checksum, "has_docs":dir.join("docs").exists() && scenario != "no_docs"
                }).to_string().into_bytes())
            }
            "/api/tarballs/lat_mid-0.5.0.tar" => Some(bytes.clone()),
            _ => None,
        }
    });
    let mut cmd = trellis(root);
    cmd.env("TRELLIS_GLEAM_BIN", script)
        .env("HEXPM_API_KEY", "test-key")
        .env("TRELLIS_HEX_API_URL", &api)
        .env("TRELLIS_HEX_REPO_URL", &api)
        .env("FAKE_ROOT", root)
        .env("CASE", scenario)
        .env(
            "INNER",
            if scenario == "wrong_inner" {
                "A".repeat(64)
            } else {
                inner
            },
        )
        .args(["publish", "--report", "report.json"]);
    cmd
}

fn read_report(root: &Path) -> serde_json::Value {
    serde_json::from_slice(&fs::read(root.join("report.json")).unwrap()).unwrap()
}

#[test]
fn report_resumes_after_approval_without_replacing_pending_uploads() {
    for scenario in ["approval", "docs_stage"] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut cmd = report_fixture(root, scenario);
        write(
            &root.join("packages/other/gleam.toml"),
            "name = \"other\"\nversion = \"1.0.0\"\n",
        );
        cmd.arg("--all-untagged");
        let release = scenario == "approval";
        for run in 0..2 {
            cmd.assert().code(1);
            let doc = read_report(root);
            let row = |name| {
                doc["packages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| r["package"] == name)
                    .unwrap()
            };
            assert_eq!(row("lat_mid")["outcome"], "staged");
            assert_eq!(
                row("lat_mid")["kind"],
                if release { "release" } else { "docs" }
            );
            assert_eq!(
                row("other")["outcome"],
                if run == 0 { "matched" } else { "skipped" }
            );
            if release {
                assert_eq!(row("lat_cli")["outcome"], "blocked");
                assert_eq!(row("lat_cli")["blocked_by"], serde_json::json!(["lat_mid"]));
            } else {
                assert_eq!(
                    row("lat_cli")["outcome"],
                    if run == 0 { "matched" } else { "skipped" }
                );
            }
            fs::rename(
                root.join("report.json"),
                root.join(format!("run-{run}.json")),
            )
            .unwrap();
        }
        write(&root.join("approved"), "");
        cmd.assert().success();
        let doc = read_report(root);
        for row in doc["packages"].as_array().unwrap() {
            assert_eq!(
                row["outcome"],
                if release && row["package"] == "lat_cli" {
                    "matched"
                } else {
                    "skipped"
                }
            );
        }
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let mut names = calls.lines().collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["lat_cli", "lat_mid", "other"]);
    }
}

#[test]
fn report_blocks_a_single_target_on_a_pending_dependency() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut cmd = report_fixture(root, "approval");
    write(&root.join("lat_mid-upload"), "");
    cmd.arg("lat_cli").assert().code(1);
    assert_eq!(
        read_report(root)["packages"],
        serde_json::json!([
            {"package":"lat_cli", "version":"0.3.1", "outcome":"blocked", "blocked_by":["lat_mid"]}
        ])
    );
    assert!(!root.join("calls").exists());
}

#[test]
fn report_keeps_a_failure_even_when_an_independent_package_is_pending() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut cmd = report_fixture(root, "approval");
    write(
        &root.join("packages/other/gleam.toml"),
        "name = \"other\"\nversion = \"1.0.0\"\n[dependencies]\nlat_cli = { path = \"../lat_cli\" }\n",
    );
    write(
        &root.join("packages/bad/gleam.toml"),
        "name = \"bad\"\nversion = \"1.0.0\"\n",
    );
    cmd.arg("--all-untagged")
        .env("FAIL_VALIDATION", "bad")
        .assert()
        .code(3);
    let doc = read_report(root);
    for (name, outcome) in [
        ("bad", "failed"),
        ("lat_mid", "staged"),
        ("lat_cli", "blocked"),
        ("other", "blocked"),
    ] {
        let row = doc["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["package"] == name)
            .unwrap();
        assert_eq!(row["outcome"], outcome);
    }
    assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "lat_mid\n");
}

#[test]
fn report_does_not_retry_over_a_new_stage() {
    for scenario in ["staged_race", "docs_race"] {
        let tmp = tempfile::tempdir().unwrap();
        report_fixture(tmp.path(), scenario)
            .arg("lat_mid")
            .assert()
            .code(1);
        assert_eq!(read_report(tmp.path())["packages"][0]["outcome"], "staged");
        assert_eq!(
            fs::read_to_string(tmp.path().join("calls")).unwrap(),
            "package\n"
        );
    }
}

#[test]
fn report_refuses_terminal_or_invalid_stages_and_missing_credentials() {
    for (scenario, expected) in [
        ("expired", "failed"),
        ("rejected", "failed"),
        ("invalid", "unknown"),
        ("wrong_kind", "unknown"),
        ("missing_approved", "unknown"),
        ("missing_key", "unknown"),
        ("forbidden", "unknown"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let mut cmd = report_fixture(tmp.path(), scenario);
        if scenario == "missing_key" {
            cmd.env_remove("HEXPM_API_KEY");
        }
        cmd.arg("lat_mid").assert().code(3);
        assert_eq!(read_report(tmp.path())["packages"][0]["outcome"], expected);
        assert!(!tmp.path().join("calls").exists());
        if scenario == "forbidden" {
            assert_eq!(
                fs::read_to_string(tmp.path().join("stage-requests")).unwrap(),
                "stage\n"
            );
        }
    }
}

#[test]
fn report_keeps_a_verified_match_when_local_cleanup_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    report_fixture(root, "restore_failed")
        .arg("lat_mid")
        .assert()
        .code(3)
        .stderr(predicate::str::contains("failed to restore"))
        .stderr(predicate::str::contains("could not confirm publication").not());
    assert_eq!(read_report(root)["packages"][0]["outcome"], "matched");
}

#[test]
fn report_verifies_public_bytes_and_retries_only_the_rejected_step() {
    for (scenario, calls) in [
        ("success", "package\n"),
        ("delayed", "package\n"),
        ("reject", "package\npackage\n"),
        ("docs_rejected", "package\ndocs\n"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut cmd = report_fixture(root, scenario);
        let lock = root.join("packages/lat_mid/manifest.toml");
        let original = fs::read(&lock).unwrap();
        cmd.arg("lat_mid").assert().success();
        assert_eq!(fs::read(lock).unwrap(), original);
        assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), calls);
        assert_eq!(
            fs::read_to_string(root.join("writes")).unwrap(),
            "accepted\n"
        );
        let doc = read_report(root);
        assert_eq!(
            doc["packages"][0]["sha256"],
            fs::read_to_string(root.join("expected-sha256")).unwrap()
        );
        assert_eq!(doc["packages"][0]["outcome"], "matched");
        if scenario == "success" {
            insta::assert_json_snapshot!(doc, { ".packages[].sha256" => "[outer SHA-256]" });
        }
    }
}

#[test]
fn report_fails_closed_without_replaying_uncertain_uploads() {
    for scenario in [
        "noop",
        "lost_before",
        "lost_after",
        "docs_failed",
        "lost_docs",
        "existing_docs",
        "docs_replaced",
        "no_docs",
        "missing_docs_event",
        "duplicate_checksum",
        "ambiguous",
        "missing_completion",
        "conflicting",
        "duplicate",
        "race",
        "wrong_inner",
        "wrong_outer",
        "wrong_release",
        "duplicate_entry",
        "staged",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut cmd = report_fixture(root, scenario);
        let manifest = root.join("packages/lat_mid/gleam.toml");
        let original = fs::read(&manifest).unwrap();
        let lock = root.join("packages/lat_mid/manifest.toml");
        fs::remove_file(&lock).unwrap();
        cmd.arg("--all-untagged").assert().code(3);
        assert_eq!(
            fs::read_to_string(root.join("calls")).unwrap(),
            "package\n",
            "{scenario}"
        );
        assert_eq!(
            root.join("writes").exists(),
            !matches!(scenario, "noop" | "lost_before" | "race" | "ambiguous"),
            "{scenario}"
        );
        assert_eq!(fs::read(&manifest).unwrap(), original);
        assert!(!lock.try_exists().unwrap(), "{scenario}");
        if matches!(scenario, "lost_before" | "lost_after" | "docs_failed") {
            assert!(root.join("read-release").exists(), "{scenario}");
        }
        assert_eq!(
            read_report(root)["packages"],
            serde_json::json!([
                {"package":"lat_core","version":"1.2.0","outcome":"skipped"},
                {"package":"lat_mid","version":"0.5.0","outcome":"unknown"},
                {"package":"lat_cli","version":"0.3.1","outcome":"blocked","blocked_by":["lat_mid"]}
            ])
        );
    }
}

#[test]
fn report_keeps_verified_results_when_a_later_package_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    report_fixture(root, "success")
        .arg("--all-untagged")
        .assert()
        .code(3);
    assert_eq!(
        read_report(root)["packages"],
        serde_json::json!([
            {"package":"lat_core","version":"1.2.0","outcome":"skipped"},
            {"package":"lat_mid","version":"0.5.0","outcome":"matched",
             "sha256":fs::read_to_string(root.join("expected-sha256")).unwrap()},
            {"package":"lat_cli","version":"0.3.1","outcome":"unknown"}
        ])
    );
}

#[test]
fn report_stops_after_the_configured_number_of_rejections() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    report_fixture(root, "exhausted")
        .arg("lat_mid")
        .assert()
        .code(3);
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        "package\npackage\n"
    );
    assert!(!root.join("writes").exists());
    assert_eq!(read_report(root)["packages"][0]["outcome"], "failed");
}

#[test]
fn report_rejects_unsupported_gleam_before_upload() {
    let tmp = tempfile::tempdir().unwrap();
    report_fixture(tmp.path(), "unsupported")
        .arg("lat_mid")
        .assert()
        .code(3);
    assert!(!tmp.path().join("calls").exists());
    assert_eq!(read_report(tmp.path())["packages"][0]["outcome"], "failed");
}

#[test]
fn publish_by_tag_refuses_version_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);
    let hex = mock_hex(vec![]);

    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "--tag", "lat_core-v9.9.9"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("refusing to publish"));

    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .env("TRELLIS_HEX_API_URL", &hex)
        .args(["publish", "--tag", "lat_core-v1.2.0"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[lat_core] published 1.2.0"));
}

#[test]
fn publish_retries_only_dependency_downloads() {
    for (failure, expected) in [
        ("build", "format\ndeps\ndeps\nbuild\n"),
        ("test", "format\ndeps\ndeps\nbuild\ntest\n"),
        ("publish", "format\ndeps\ndeps\nbuild\ntest\npublish\n"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        copy_fixture_to(root);
        let gleam = root.join("fake-gleam.sh");
        write(
            &gleam,
            r#"#!/bin/sh
echo "$1" >> attempts
if [ "$1" = deps ] && [ ! -f retried ]; then
  touch retried
  echo 'The rate limit for the Hex API has been exceeded' >&2
  exit 1
fi
if [ "$1" = "$FAIL" ]; then
  echo "failed $1" >&2
  exit 1
fi
"#,
        );
        common::make_executable(&gleam);
        trellis(root)
            .env("TRELLIS_GLEAM_BIN", &gleam)
            .env("TRELLIS_HEX_API_URL", mock_hex(vec![]))
            .env("FAIL", failure)
            .args(["publish", "lat_core"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains(format!("failed {failure}")));
        assert_eq!(
            fs::read_to_string(root.join("packages/lat_core/attempts")).unwrap(),
            expected
        );
    }
}

#[test]
fn publish_restores_manifest_after_download_or_upload_failure() {
    for (failure, expected) in [
        ("deps", "format\ndeps\nbuild\ntest\ndeps\ndeps\n"),
        ("publish", "format\ndeps\nbuild\ntest\ndeps\npublish\n"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        copy_fixture_to(root);
        let gleam = root.join("fake-gleam.sh");
        write(
            &gleam,
            r#"#!/bin/sh
echo "$1" >> attempts
if [ "$1" = "$FAIL" ] && grep -Fq 'lat_core = ">= 1.2.0' gleam.toml; then
  echo 'The rate limit for the Hex API has been exceeded' >&2
  exit 1
fi
"#,
        );
        common::make_executable(&gleam);
        let package = root.join("packages/lat_mid");
        let manifest = package.join("gleam.toml");
        let original = fs::read(&manifest).unwrap();
        trellis(root)
            .env("TRELLIS_GLEAM_BIN", &gleam)
            .env("TRELLIS_HEX_API_URL", mock_hex(vec![]))
            .env("FAIL", failure)
            .args(["publish", "lat_mid"])
            .assert()
            .code(3);
        assert_eq!(
            fs::read_to_string(package.join("attempts")).unwrap(),
            expected
        );
        assert_eq!(fs::read(&manifest).unwrap(), original);
    }
}

#[test]
fn publish_rejects_unreleasable_package() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    trellis(root)
        .args(["publish", "package_a"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "release lifecycle `workspace`, not `hex`",
        ));
}
