//! End-to-end tests for `trellis graph`.

mod common;

use common::{fixture, trellis};
use predicates::prelude::*;

// ---- graph -----------------------------------------------------------

#[test]
fn homepage_graph_matches_its_linked_fixture() {
    let page = include_str!("../website/src/pages/index.astro");
    assert!(page.contains("https://github.com/tylerbutler/trellis/tree/main/tests/fixtures/basic"));
    let (_, output) = page.split_once("<pre class=\"term-out\"><code>").unwrap();
    let (output, _) = output.split_once("</code></pre>").unwrap();
    let displayed: String = output
        .split('<')
        .map(|part| part.split_once('>').map_or(part, |(_, text)| text))
        .collect();
    let actual = trellis(&fixture("basic"))
        .args(["--color", "never", "graph"])
        .output()
        .unwrap();
    assert!(actual.status.success());
    assert_eq!(displayed + "\n", String::from_utf8(actual.stdout).unwrap());
}

#[test]
fn graph_mermaid_shows_edges() {
    trellis(&fixture("basic"))
        .args(["graph", "--format", "mermaid"])
        .assert()
        .success()
        .stdout(predicate::str::contains("lat_mid --> lat_core"))
        .stdout(predicate::str::contains("lat_cli --> lat_mid"));
}

#[test]
fn graph_json_lists_nodes_and_edges() {
    let output = trellis(&fixture("basic"))
        .args(["graph", "--format", "json"])
        .output()
        .unwrap();
    let graph: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(graph["nodes"].as_array().unwrap().len(), 4);
    // lat_mid->lat_core, lat_cli->lat_mid, lat_cli->lat_core (dev),
    // package_a->lat_cli
    assert_eq!(graph["edges"].as_array().unwrap().len(), 4);
}

#[test]
fn graph_follows_the_underscore_dev_dependencies_table() {
    // `gleam new` writes `[dev_dependencies]`; lat_cli's dev-only edge to
    // lat_core must survive the respelling.
    let tmp = tempfile::tempdir().unwrap();
    common::copy_fixture_to(tmp.path());
    let manifest = tmp.path().join("packages/lat_cli/gleam.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    common::write(
        &manifest,
        &text.replace("[dev-dependencies]", "[dev_dependencies]"),
    );
    let output = trellis(tmp.path())
        .args(["graph", "--format", "json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let graph: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(graph["edges"].as_array().unwrap().len(), 4);
}
