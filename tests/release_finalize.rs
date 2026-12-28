//! `trellis release handoff` and `trellis release finalize`, and what
//! `release status` requires of a workspace with `ci.finalize`.

mod common;

use common::*;
use predicates::prelude::*;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write as _};
use std::net::TcpListener;
use std::path::Path;

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const FINALIZE: &str = "\n[tools.trellis.ci]\nworkflows = [\"release\"]\n\n\
     [tools.trellis.ci.finalize]\nworkflow = \"./.github/workflows/sign.yml\"\n";

/// A Hex API on which every version is public.
fn mock_hex() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buffer = [0; 4096];
            let count = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..count]).to_string();
            let path = request.split_whitespace().nth(1).unwrap_or("");
            let parts: Vec<&str> = path.split('/').collect();
            let body = json!({
                "version": parts.last(), "has_docs": true, "checksum": SHA,
                "package_url": format!("https://hex.pm/api/packages/{}", parts[2]),
            })
            .to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

struct Repo {
    tmp: tempfile::TempDir,
    _origin: tempfile::TempDir,
    evidence: tempfile::TempDir,
    github: String,
    hex: String,
}

impl Repo {
    fn new(config: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let origin = series_repo(tmp.path(), "package_tags = [\"exact\", \"major\"]");
        let github = mock_github(tmp.path());
        let repo = Self {
            tmp,
            _origin: origin,
            evidence: tempfile::tempdir().unwrap(),
            github,
            hex: mock_hex(),
        };
        repo.configure(config);
        repo
    }

    fn root(&self) -> &Path {
        self.tmp.path()
    }

    fn configure(&self, config: &str) {
        let path = self.root().join("gleam.toml");
        let text = fs::read_to_string(&path).unwrap();
        write(&path, &format!("{text}{config}"));
        git(self.root(), &["add", "."]);
        git(
            self.root(),
            &["commit", "-q", "--allow-empty", "-m", "configure"],
        );
    }

    fn release(&self, package: &str, version: &str) {
        set_version(self.root(), package, version);
        write(
            &self
                .root()
                .join(format!(".changes/{package}/v{version}.md")),
            &format!("## v{version}\n"),
        );
        git(self.root(), &["add", "."]);
        git(self.root(), &["commit", "-q", "-m", "release"]);
    }

    fn trellis(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        trellis_github(self.root(), &self.github)
            .env("TRELLIS_HEX_API_URL", &self.hex)
            .args(args)
            .assert()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.trellis(args).success().get_output().stdout.clone();
        serde_json::from_slice(&output).unwrap()
    }

    fn status(&self) -> Value {
        self.json(&["release", "status", "--github-release", "--json"])
    }

    fn packages(&self) -> Value {
        self.json(&["release", "handoff"])["packages"].clone()
    }

    fn sign(&self, package: &str, contents: &str) {
        write(
            &self.evidence.path().join(package).join("package.sig"),
            contents,
        );
    }

    fn finalize(&self, packages: &Value) -> assert_cmd::assert::Assert {
        self.trellis(&[
            "release",
            "finalize",
            "--packages",
            &packages.to_string(),
            "--evidence",
            self.evidence.path().to_str().unwrap(),
        ])
    }

    fn refuses(&self, packages: &Value, message: &str) {
        self.finalize(packages)
            .code(3)
            .stderr(predicate::str::contains(message));
        let tags = git_stdout(self._origin.path(), &["tag", "--list"]);
        assert_eq!(tags, "", "a refusal must come before the first tag");
    }
}

#[test]
fn evidence_completes_a_release_and_stays_on_it() {
    let repo = Repo::new(FINALIZE);
    repo.release("lat_core", "1.3.0");
    repo.release("lat_mid", "0.5.0");
    // The wire format a finalize workflow receives.
    assert_eq!(
        repo.json(&["release", "handoff"]),
        json!({
            "schema": "trellis.release_handoff/1",
            "packages": [
                {"name": "lat_core", "version": "1.3.0", "tag": "lat_core-v1.3.0", "sha256": SHA},
                {"name": "lat_mid", "version": "0.5.0", "tag": "lat_mid-v0.5.0", "sha256": SHA},
            ],
        })
    );
    let packages = repo.packages();
    repo.sign("lat_core", "core signature");
    repo.sign("lat_mid", "mid signature");
    repo.finalize(&packages).success();
    assert_eq!(repo.status()["complete"], true, "{}", repo.status());
    assert_eq!(repo.packages(), json!([]));

    let release = fs::read_to_string(repo.root().join(".fake/release-lat_core-v1.3.0")).unwrap();
    let release: Value = serde_json::from_str(&release).unwrap();
    assert_eq!(release["draft"], false);
    let names: Vec<&str> = release["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|asset| asset["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["package.sig", "trellis-finalization.json"]);

    // Rerunning the job is harmless; different evidence is not accepted.
    repo.finalize(&packages).success();
    repo.sign("lat_core", "another signature");
    repo.finalize(&packages)
        .code(3)
        .stderr(predicate::str::contains("conflicts"));
}

#[test]
fn tags_and_releases_do_not_stand_in_for_evidence() {
    let repo = Repo::new(FINALIZE);
    repo.release("lat_core", "1.3.0");
    write(&repo.root().join(".fake/latest-policy"), "");
    repo.trellis(&["tag", "create", "--push", "--github-release"])
        .success();
    let status = repo.status();
    assert_eq!(status["outstanding"][0]["missing"], "finalization");
    assert_eq!(status["outstanding"].as_array().unwrap().len(), 1);

    let packages = repo.packages();
    repo.sign("lat_core", "signature");
    // `tag create` also tagged the packages that trellis never released.
    repo.finalize(&packages).success();
    assert_eq!(repo.status()["complete"], true);
}

#[test]
fn releases_from_before_finalization_was_adopted_stay_complete() {
    let repo = Repo::new("");
    repo.release("lat_core", "1.3.0");
    write(&repo.root().join(".fake/latest-policy"), "");
    repo.trellis(&["tag", "create", "--push", "--github-release"])
        .success();
    repo.configure(FINALIZE);
    assert_eq!(repo.status()["complete"], true, "{}", repo.status());
    repo.release("lat_core", "1.4.0");
    assert_eq!(repo.packages()[0]["version"], "1.4.0");
}

#[test]
fn incomplete_or_stale_handoffs_are_refused_before_tagging() {
    let repo = Repo::new(FINALIZE);
    repo.release("lat_core", "1.3.0");
    repo.release("lat_mid", "0.5.0");
    let packages = repo.packages();
    repo.sign("lat_core", "signature");
    repo.refuses(&packages, "no evidence for `lat_mid`");
    repo.refuses(&json!([packages[0]]), "`lat_mid` was released");
    repo.refuses(&json!([]), "empty");

    repo.sign("lat_mid", "signature");
    let mut stale = packages.clone();
    stale[0]["sha256"] = json!("b".repeat(64));
    repo.refuses(&stale, "`lat_core` changed after the handoff");
    repo.refuses(&json!([packages[0], packages[1], packages[0]]), "twice");

    let extra = repo
        .evidence
        .path()
        .join("lat_core/trellis-finalization.json");
    write(&extra, "{}");
    repo.refuses(&packages, "reserved name");
    fs::remove_file(extra).unwrap();
    repo.sign("unknown", "signature");
    repo.refuses(&packages, "does not name a package");
}
