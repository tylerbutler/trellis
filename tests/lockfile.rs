//! End-to-end tests for `trellis lockfile`.

mod common;

use common::{copy_fixture_to, install_fake_gleam, trellis_with_local_http as trellis};
use predicates::prelude::*;
use std::fs;

// ---- lockfile refresh ------------------------------------------------------

#[test]
fn lockfile_refresh_scopes_to_one_package() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    copy_fixture_to(root);
    let gleam = install_fake_gleam(root);

    trellis(root)
        .env("TRELLIS_GLEAM_BIN", &gleam)
        .args(["lockfile", "refresh", "--package", "lat_mid"])
        .assert()
        .success();
    let log = fs::read_to_string(root.join(".fake/gleam-log")).unwrap();
    assert_eq!(log, "lat_mid gleam deps download\n");
}

#[test]
fn lockfile_refresh_retries_only_transient_download_failures() {
    for (diagnostic, attempts) in [
        (
            "error: Dependency resolution failed\nNo matching versions",
            1,
        ),
        ("error: Hex API failure\nInvalid credentials", 1),
        (
            "error: Dependency resolution failed\nRead \"missing/connection timed out.pem\" failed: Other(\"No such file or directory (os error 2)\")",
            1,
        ),
        ("error: HTTP error\nConnection timed out", 2),
        (
            "fatal: unable to access 'https://example.org/': Operation timed out after 5000 milliseconds",
            2,
        ),
        (
            "fatal: unable to access 'https://example.org/repo.git/': The requested URL returned error: 403",
            1,
        ),
        (
            "fatal: unable to access 'https://example.org/repo.git/': The requested URL returned error: 429",
            2,
        ),
        (
            "fatal: unable to access 'https://example.org/repo.git/': The requested URL returned error: 503",
            2,
        ),
        (
            "An unexpected response was sent by Hex: 403 Forbidden: 429 Too Many Requests",
            1,
        ),
        (
            "An unexpected response was sent by Hex: 503 Service Unavailable",
            2,
        ),
        (
            "error: HTTP error\nerror sending request for url (https://repo.hex.pm/packages/foo)",
            2,
        ),
        (
            "The rate limit for the Hex API has been\nexceeded for this IP",
            2,
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        copy_fixture_to(root);
        let gleam = root.join("fake-gleam.sh");
        common::write(
            &gleam,
            "#!/bin/sh\necho \"$*\" >> attempts\necho \"$DIAGNOSTIC\" >&2\nexit 1\n",
        );
        common::make_executable(&gleam);
        trellis(root)
            .env("TRELLIS_GLEAM_BIN", &gleam)
            .env("DIAGNOSTIC", diagnostic)
            .args(["lockfile", "refresh", "--package", "lat_mid"])
            .assert()
            .code(3)
            .stderr(predicate::str::contains(diagnostic).count(attempts));
        assert_eq!(
            fs::read_to_string(root.join("packages/lat_mid/attempts")).unwrap(),
            "deps download\n".repeat(attempts)
        );
    }
}
