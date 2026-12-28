mod common;

use common::*;
use predicates::prelude::*;
use std::fs;

struct Fixture {
    root: tempfile::TempDir,
    origin: tempfile::TempDir,
    api: String,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        copy_fixture_to(root.path());
        write(&root.path().join(".gitignore"), ".fake/\nbuild/\n");
        init_repo(root.path());
        let api = mock_github(root.path());
        write(&root.path().join(".fake/pr-branch"), "release/lockfiles");
        write(
            &root.path().join(".fake/gleam"),
            "#!/bin/sh\nset -eu\n\
             case \"$LOCKFILE_TEST_MODE\" in\n\
               refresh) echo 'simulated download failure' >&2; exit 1 ;;\n\
               unrelated) printf 'unexpected\\n' > unexpected.txt ;;\n\
               unchanged) exit 0 ;;\n\
               race) git --git-dir \"$LOCKFILE_TEST_ORIGIN\" update-ref refs/heads/release/lockfiles \"$LOCKFILE_TEST_BASE\" ;;\n\
             esac\n\
             printf '\\n# refreshed\\n' >> manifest.toml\n",
        );
        make_executable(&root.path().join(".fake/gleam"));
        let origin = bare_origin(root.path());
        git(root.path(), &["push", "-q", "origin", "main"]);
        Self { root, origin, api }
    }

    fn command(&self, mode: &str) -> assert_cmd::Command {
        let mut command = trellis_github(self.root.path(), &self.api);
        command
            .env("TRELLIS_GLEAM_BIN", self.root.path().join(".fake/gleam"))
            .env("LOCKFILE_TEST_MODE", mode)
            .env("LOCKFILE_TEST_ORIGIN", self.origin.path())
            .env("LOCKFILE_TEST_BASE", commit_of(self.root.path(), "HEAD"))
            .args(["lockfile", "pr"]);
        command
    }

    fn heads(&self) -> String {
        git_stdout(self.origin.path(), &["for-each-ref", "refs/heads/"])
    }

    fn requests(&self) -> String {
        fs::read_to_string(self.root.path().join(".fake/github-log")).unwrap_or_default()
    }
}

#[test]
fn lockfile_pr_records_hook_outputs_and_repeats_without_writes() {
    let f = Fixture::new();
    let original = commit_of(f.root.path(), "HEAD");
    let arguments = ["--prepare-command", "printf 'ready\\n' > prepared.txt"];
    f.command("").args(arguments).assert().success();
    let candidate = commit_of(f.root.path(), "origin/release/lockfiles");
    let changed = git_stdout(
        f.root.path(),
        &["diff", "--name-only", &original, &candidate],
    );
    assert!(changed.lines().any(|path| path.ends_with("/manifest.toml")));
    assert!(
        changed
            .lines()
            .all(|path| path.ends_with("/manifest.toml") || path == "prepared.txt"),
        "{changed}"
    );
    assert_eq!(
        git_stdout(
            f.root.path(),
            &["show", &format!("{candidate}:prepared.txt")]
        ),
        "ready"
    );
    assert_eq!(commit_of(f.root.path(), "HEAD"), original);
    assert_eq!(git_stdout(f.root.path(), &["status", "--porcelain"]), "");
    write(&f.root.path().join(".fake/pr-list"), "[{\"number\":7}]");
    write(&f.root.path().join(".fake/github-log"), "");
    let heads = f.heads();
    f.command("").args(arguments).assert().success();
    assert_eq!(f.heads(), heads);
    assert!(!f.requests().contains("POST "));
    assert!(!f.requests().contains("PATCH "));
}

#[test]
fn failed_lockfile_refresh_or_hook_never_pushes() {
    for (mode, command, diagnostic) in [
        ("refresh", "true", "simulated download failure"),
        ("unrelated", "true", "outside native lockfiles"),
        ("", "echo 'metadata failed' >&2; exit 23", "metadata failed"),
    ] {
        let f = Fixture::new();
        let heads = f.heads();
        let original = commit_of(f.root.path(), "HEAD");
        f.command(mode)
            .args(["--prepare-command", command])
            .assert()
            .failure()
            .stderr(predicate::str::contains(diagnostic));
        assert_eq!(f.heads(), heads);
        assert!(!f.requests().contains("POST "));
        assert!(!f.requests().contains("PATCH "));
        assert_eq!(commit_of(f.root.path(), "HEAD"), original);
        assert_eq!(git_stdout(f.root.path(), &["status", "--porcelain"]), "");
    }
}

#[test]
fn lockfile_pr_recovers_a_pushed_branch_without_replacing_its_commit() {
    let f = Fixture::new();
    write(&f.root.path().join(".fake/fail-pr-create"), "");
    f.command("")
        .assert()
        .failure()
        .stderr(predicate::str::contains("pushed"));
    let heads = f.heads();
    fs::remove_file(f.root.path().join(".fake/fail-pr-create")).unwrap();
    f.command("").assert().success();
    assert_eq!(f.heads(), heads);
    assert!(f.requests().contains("POST "));
    assert_eq!(git_stdout(f.root.path(), &["status", "--porcelain"]), "");
}

#[test]
fn lockfile_pr_preserves_an_unowned_or_edited_destination() {
    for edited in [None, Some(false), Some(true)] {
        let f = Fixture::new();
        if let Some(amended) = edited {
            f.command("").assert().success();
            git(
                f.root.path(),
                &["checkout", "--detach", "origin/release/lockfiles"],
            );
            write(&f.root.path().join("manual.txt"), "reviewed edit\n");
            git(f.root.path(), &["add", "manual.txt"]);
            if amended {
                git(f.root.path(), &["commit", "--amend", "--no-edit"]);
            } else {
                git(f.root.path(), &["commit", "-qm", "manual edit"]);
            }
            git(
                f.root.path(),
                &[
                    "push",
                    "--force-with-lease",
                    "-q",
                    "origin",
                    "HEAD:refs/heads/release/lockfiles",
                ],
            );
            git(f.root.path(), &["checkout", "main"]);
            write(&f.root.path().join(".fake/pr-list"), "[{\"number\":7}]");
        } else {
            git(
                f.root.path(),
                &["push", "-q", "origin", "main:refs/heads/release/lockfiles"],
            );
        }
        write(&f.root.path().join(".fake/github-log"), "");
        let heads = f.heads();
        f.command("")
            .assert()
            .failure()
            .stderr(predicate::str::contains("not a trellis lockfile"));
        assert_eq!(f.heads(), heads);
        assert!(!f.requests().contains("POST "));
        assert!(!f.requests().contains("PATCH "));
    }
}

#[test]
fn unchanged_lockfiles_do_not_run_the_hook_or_open_a_pr() {
    let f = Fixture::new();
    let heads = f.heads();
    f.command("unchanged")
        .args(["--prepare-command", "echo 'must not run' >&2; exit 23"])
        .assert()
        .success();
    assert_eq!(f.heads(), heads);
    assert!(!f.requests().contains("POST "));
    assert!(!f.requests().contains("PATCH "));
}

#[test]
fn lockfile_pr_preserves_a_destination_changed_during_refresh() {
    let f = Fixture::new();
    let original = commit_of(f.root.path(), "HEAD");
    f.command("race")
        .assert()
        .failure()
        .stderr(predicate::str::contains("lockfile branch changed"));
    assert_eq!(
        commit_of(f.origin.path(), "refs/heads/release/lockfiles"),
        original
    );
    assert!(!f.requests().contains("POST "));
    assert!(!f.requests().contains("PATCH "));
}

#[test]
fn lockfile_pr_accepts_a_temporary_directory_alias() {
    let f = Fixture::new();
    let temporary = tempfile::tempdir().unwrap();
    let alias = f.root.path().join(".fake/temporary");
    std::os::unix::fs::symlink(temporary.path(), &alias).unwrap();
    f.command("").env("TMPDIR", &alias).assert().success();
    assert_eq!(git_stdout(f.root.path(), &["status", "--porcelain"]), "");
}

#[test]
fn lockfile_pr_updates_its_own_pr_from_a_new_base() {
    let f = Fixture::new();
    f.command("").assert().success();
    write(&f.root.path().join(".fake/pr-list"), "[{\"number\":7}]");
    write(&f.root.path().join("reviewed.txt"), "reviewed change\n");
    git(f.root.path(), &["add", "reviewed.txt"]);
    git(f.root.path(), &["commit", "-qm", "reviewed source"]);
    git(f.root.path(), &["push", "-q", "origin", "main"]);
    let base = commit_of(f.root.path(), "HEAD");
    write(&f.root.path().join(".fake/github-log"), "");
    f.command("").assert().success();
    assert_eq!(commit_of(f.root.path(), "origin/release/lockfiles^"), base);
    assert!(f.requests().contains("PATCH "));
    assert_eq!(commit_of(f.root.path(), "HEAD"), base);
}

#[test]
fn lockfile_pr_reports_a_push_when_pr_revalidation_fails_afterward() {
    let f = Fixture::new();
    f.command("").assert().success();
    let previous = commit_of(f.root.path(), "origin/release/lockfiles");
    write(&f.root.path().join(".fake/pr-list"), "[{\"number\":7}]");
    let open = serde_json::json!({
        "number": 7,
        "state": "open",
        "html_url": "https://github.com/example/repo/pull/7",
        "head": {
            "ref": "release/lockfiles", "sha": previous,
            "repo": {"full_name": "example/repo"}
        },
        "base": {"ref": "main", "repo": {"full_name": "example/repo"}}
    });
    let mut closed = open.clone();
    closed["state"] = "closed".into();
    write(
        &f.root.path().join(".fake/pr-detail-sequence"),
        &serde_json::json!([open, open, closed]).to_string(),
    );
    write(&f.root.path().join("reviewed.txt"), "reviewed change\n");
    git(f.root.path(), &["add", "reviewed.txt"]);
    git(f.root.path(), &["commit", "-qm", "reviewed source"]);
    git(f.root.path(), &["push", "-q", "origin", "main"]);
    f.command("")
        .assert()
        .failure()
        .stderr(predicate::str::contains("pushed").and(predicate::str::contains("closed")));
    assert_ne!(
        commit_of(f.root.path(), "origin/release/lockfiles"),
        previous
    );
    assert_eq!(git_stdout(f.root.path(), &["status", "--porcelain"]), "");
}

#[test]
fn lockfile_pr_rebuilds_a_retained_candidate_after_merge_and_revert() {
    let f = Fixture::new();
    f.command("").assert().success();
    let previous = commit_of(f.root.path(), "origin/release/lockfiles");
    git(
        f.root.path(),
        &[
            "merge",
            "--no-ff",
            "origin/release/lockfiles",
            "-m",
            "merge lockfiles",
        ],
    );
    git(f.root.path(), &["revert", "-m", "1", "--no-edit", "HEAD"]);
    git(f.root.path(), &["push", "-q", "origin", "main"]);
    let base = commit_of(f.root.path(), "HEAD");
    f.command("").assert().success();
    let candidate = commit_of(f.root.path(), "origin/release/lockfiles");
    assert_ne!(candidate, previous);
    assert_eq!(commit_of(f.root.path(), &format!("{candidate}^")), base);
    assert_eq!(
        git_stdout(
            f.root.path(),
            &["rev-parse", &format!("{candidate}^{{tree}}")]
        ),
        git_stdout(
            f.root.path(),
            &["rev-parse", &format!("{previous}^{{tree}}")]
        ),
    );
}

#[test]
fn lockfile_pr_rejects_candidate_changes_from_a_commit_hook_before_push() {
    let f = Fixture::new();
    let hooks = f.root.path().join(".fake/hooks");
    write(
        &hooks.join("pre-commit"),
        "#!/bin/sh\nprintf 'hook change\\n' > hook.txt\ngit add hook.txt\n",
    );
    make_executable(&hooks.join("pre-commit"));
    git(
        f.root.path(),
        &["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    let heads = f.heads();
    f.command("")
        .assert()
        .failure()
        .stderr(predicate::str::contains("commit hooks"));
    assert_eq!(f.heads(), heads);
    assert!(!f.requests().contains("POST "));
    assert!(!f.requests().contains("PATCH "));
    assert_eq!(git_stdout(f.root.path(), &["status", "--porcelain"]), "");
}
