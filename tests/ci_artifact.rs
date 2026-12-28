//! `trellis ci pack` and `trellis ci unpack`: files built by the qualify
//! workflow reach the publish job only for the commit they were built from.

mod common;

use common::*;
use predicates::prelude::*;
use std::fs;
use std::path::Path;

const LIBRARY: &str = "packages/lat_core/priv/x86_64/lib.so";
const SBOM: &str = "packages/lat_core/priv/sbom.json";

/// A checkout at the release commit, and an artifact packed from it.
struct Handoff {
    tmp: tempfile::TempDir,
    artifact: tempfile::TempDir,
}

impl Handoff {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        copy_fixture_to(root);
        write(
            &root.join("gleam.toml"),
            "[tools.trellis]\nmembers = [\"packages/*\"]\n\n[tools.trellis.ci]\n\
             workflows = [\"publish\"]\n\n[tools.trellis.ci.qualify]\n\
             workflow = \"./.github/workflows/ci.yml\"\n\
             artifact_paths = [\"packages/lat_core/priv/*/lib.so\", \
             \"packages/lat_core/priv/sbom.json\"]\n",
        );
        write(&root.join(".gitignore"), "priv/\n");
        init_repo(root);
        write(&root.join(LIBRARY), "native code");
        make_executable(&root.join(LIBRARY));
        write(&root.join(SBOM), "{}");
        let artifact = tempfile::tempdir().unwrap();
        Self { tmp, artifact }
    }

    fn packed() -> Self {
        let handoff = Self::new();
        handoff.run("pack").success();
        fs::remove_dir_all(handoff.root().join("packages/lat_core/priv")).unwrap();
        handoff
    }

    fn root(&self) -> &Path {
        self.tmp.path()
    }

    fn run(&self, command: &str) -> assert_cmd::assert::Assert {
        trellis(self.root())
            .args(["ci", command])
            .arg(self.artifact.path())
            .assert()
    }

    fn refuses(&self, command: &str, message: &str) {
        self.run(command)
            .code(3)
            .stderr(predicate::str::contains(message));
    }

    fn refuses_unpack(&self, message: &str) {
        self.refuses("unpack", message);
        assert!(
            !self.root().join(SBOM).exists(),
            "nothing may be written before every check passes"
        );
    }
}

#[test]
fn qualified_files_reach_the_release_checkout_unchanged() {
    let handoff = Handoff::packed();
    // Uploading an artifact drops the mode; the inventory restores it.
    let stored = handoff.artifact.path().join("files").join(LIBRARY);
    let mut mode = fs::metadata(&stored).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o644);
    fs::set_permissions(&stored, mode).unwrap();

    handoff.run("unpack").success();
    let library = handoff.root().join(LIBRARY);
    assert_eq!(fs::read_to_string(&library).unwrap(), "native code");
    let mode = fs::metadata(&library).unwrap().permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o755
    );
    assert_eq!(fs::read_to_string(handoff.root().join(SBOM)).unwrap(), "{}");
    handoff.refuses("unpack", "already exists");
}

#[test]
fn an_artifact_from_another_commit_is_refused() {
    let handoff = Handoff::packed();
    git(
        handoff.root(),
        &["commit", "-q", "--allow-empty", "-m", "later"],
    );
    handoff.refuses_unpack("was built from");
}

#[test]
fn the_artifact_must_match_its_inventory() {
    let handoff = Handoff::packed();
    let files = handoff.artifact.path().join("files");
    write(&files.join(LIBRARY), "other code");
    handoff.refuses_unpack("does not match its recorded SHA-256");
    fs::remove_file(files.join(LIBRARY)).unwrap();
    handoff.refuses_unpack("not in both");
    write(&files.join(LIBRARY), "native code");
    write(&files.join("packages/lat_core/priv/extra/lib.so"), "extra");
    handoff.refuses_unpack("not in both");
}

#[test]
fn an_inventory_cannot_name_files_the_configuration_does_not_allow() {
    let handoff = Handoff::packed();
    let inventory = handoff.artifact.path().join("trellis-artifact.json");
    let text = fs::read_to_string(&inventory).unwrap();
    for path in ["packages/lat_core/src/evil.gleam", "gleam.toml"] {
        write(&inventory, &text.replace(SBOM, path));
        let files = handoff.artifact.path().join("files");
        write(&files.join(path), "{}");
        let _ = fs::remove_file(files.join(SBOM));
        handoff.refuses_unpack("not allowed by `ci.qualify.artifact_paths`");
        fs::remove_file(files.join(path)).unwrap();
    }
}

#[test]
fn a_symbolic_link_cannot_redirect_the_files() {
    let handoff = Handoff::packed();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(
        elsewhere.path(),
        handoff.root().join("packages/lat_core/priv"),
    )
    .unwrap();
    handoff.refuses("unpack", "symbolic link");
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

#[test]
fn packing_requires_every_path_and_a_clean_commit() {
    let handoff = Handoff::new();
    let root = handoff.root();
    fs::remove_file(root.join(LIBRARY)).unwrap();
    handoff.refuses("pack", "no file matches `packages/lat_core/priv/*/lib.so`");
    write(&root.join(LIBRARY), "native code");

    let manifest = root.join("packages/lat_core/gleam.toml");
    let original = fs::read_to_string(&manifest).unwrap();
    write(&manifest, &format!("{original}\n# changed\n"));
    handoff.refuses("pack", "tracked files differ from HEAD");
    write(&manifest, &original);

    git(root, &["add", "-f", SBOM]);
    git(root, &["commit", "-q", "-m", "track it"]);
    handoff.refuses("pack", "is tracked");
}
