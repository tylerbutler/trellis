//! Read-only Hex checks. Gleam owns all package and documentation uploads.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

const MAX_TARBALL: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
pub struct Release {
    version: String,
    package_url: String,
    pub checksum: String,
    pub has_docs: bool,
}

pub struct HexClient {
    base: String,
}

impl HexClient {
    /// Base URL from TRELLIS_HEX_API_URL (tests point this at a local mock),
    /// defaulting to the real Hex API.
    pub fn from_env() -> Self {
        Self {
            base: std::env::var("TRELLIS_HEX_API_URL")
                .unwrap_or_else(|_| "https://hex.pm/api".to_string()),
        }
    }

    /// All published versions of a package; empty when the package has never
    /// been published (a 404 from Hex).
    pub fn published_versions(&self, name: &str) -> Result<Vec<String>> {
        let url = format!("{}/packages/{name}", self.base);
        let response = ureq::get(&url)
            .header("accept", "application/json")
            .header("user-agent", concat!("trellis/", env!("CARGO_PKG_VERSION")))
            .call();
        match response {
            Ok(mut response) => {
                let body: serde_json::Value = response
                    .body_mut()
                    .read_json()
                    .with_context(|| format!("invalid JSON from {url}"))?;
                Ok(body["releases"]
                    .as_array()
                    .map(|releases| {
                        releases
                            .iter()
                            .filter_map(|release| release["version"].as_str())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default())
            }
            Err(ureq::Error::StatusCode(404)) => Ok(Vec::new()),
            Err(err) => Err(err).with_context(|| format!("Hex API request failed: GET {url}")),
        }
    }

    pub fn verify_release(&self, name: &str, version: &str, inner: &str) -> Result<Release> {
        let url = format!("{}/packages/{name}/releases/{version}", self.base);
        let release: Release = ureq::get(&url)
            .config()
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .call()?
            .body_mut()
            .read_json()?;
        ensure!(
            release.version == version && release.package_url.rsplit('/').next() == Some(name),
            "Hex returned a different release for {name} {version}"
        );
        let repo = std::env::var("TRELLIS_HEX_REPO_URL")
            .unwrap_or_else(|_| "https://repo.hex.pm".to_string());
        let bytes = ureq::get(format!("{repo}/tarballs/{name}-{version}.tar"))
            .config()
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .call()?
            .body_mut()
            .with_config()
            .limit(MAX_TARBALL)
            .read_to_vec()?;
        ensure!(
            hex_digest(Sha256::new_with_prefix(&bytes)) == release.checksum,
            "Hex tarball SHA-256 mismatch"
        );
        verify_inner(&bytes, inner)?;
        Ok(release)
    }
}

fn hex_digest(hash: Sha256) -> String {
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// Hex's inner digest covers the raw members in this order, not their tar
// headers. Never unpack the nested archive or write untrusted paths to disk.
fn verify_inner(bytes: &[u8], expected: &str) -> Result<()> {
    let mut parts = BTreeMap::new();
    for entry in tar::Archive::new(bytes).entries()?.raw(true) {
        let mut entry = entry?;
        let name = entry.path_bytes().into_owned();
        ensure!(
            entry.header().entry_type().is_file()
                && matches!(
                    name.as_slice(),
                    b"VERSION" | b"metadata.config" | b"contents.tar.gz" | b"CHECKSUM"
                ),
            "unexpected Hex tarball entry"
        );
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        ensure!(
            parts.insert(name, data).is_none(),
            "duplicate Hex tarball entry"
        );
    }
    let part = |name: &str| {
        parts
            .get(name.as_bytes())
            .with_context(|| format!("missing Hex tarball entry {name}"))
    };
    ensure!(part("VERSION")? == b"3", "unsupported Hex tarball version");
    let mut hash = Sha256::new();
    for name in ["VERSION", "metadata.config", "contents.tar.gz"] {
        hash.update(part(name)?);
    }
    let actual = hex_digest(hash);
    ensure!(
        actual.eq_ignore_ascii_case(expected)
            && actual.as_bytes().eq_ignore_ascii_case(part("CHECKSUM")?),
        "Hex tarball does not match Gleam's inner checksum"
    );
    Ok(())
}
