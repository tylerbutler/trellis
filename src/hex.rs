//! Read-only Hex checks. Gleam owns all package and documentation uploads.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

const MAX_TARBALL: u64 = 16 * 1024 * 1024;
const HEX_API: &str = "https://hex.pm/api";

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageKind {
    Release,
    Docs,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    Staged,
    Approved,
    Rejected,
    Expired,
}

#[derive(Deserialize)]
pub struct Stage {
    name: String,
    version: String,
    kind: StageKind,
    pub status: StageStatus,
    pub checksum: String,
}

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
            base: std::env::var("TRELLIS_HEX_API_URL").unwrap_or_else(|_| HEX_API.to_string()),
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

    pub fn stage(&self, name: &str, version: &str, kind: StageKind) -> Result<Option<Stage>> {
        let key = std::env::var("HEXPM_API_KEY").unwrap_or_default();
        let key = key.trim();
        ensure!(
            !key.is_empty(),
            "publish --report needs HEXPM_API_KEY to check staged uploads"
        );
        // Do not send Gleam's publishing key to a redirected or arbitrary API.
        let local = self
            .base
            .strip_prefix("http://127.0.0.1:")
            .and_then(|s| s.strip_suffix("/api"))
            .is_some_and(|port| port.parse::<u16>().is_ok());
        ensure!(
            self.base == HEX_API || local,
            "cannot authenticate staged reads at this Hex API URL"
        );
        let suffix = match kind {
            StageKind::Release => "staged",
            StageKind::Docs => "docs/staged",
        };
        let url = format!("{}/packages/{name}/releases/{version}/{suffix}", self.base);
        let Some(stage) = get_json::<Stage>(&url, Some(key))? else {
            return Ok(None);
        };
        ensure!(
            stage.name == name
                && stage.version == version
                && stage.kind == kind
                && valid_checksum(&stage.checksum),
            "invalid Hex staged upload for {name} {version}"
        );
        Ok(Some(stage))
    }

    pub fn find_release(&self, name: &str, version: &str) -> Result<Option<Release>> {
        let url = format!("{}/packages/{name}/releases/{version}", self.base);
        let Some(release) = get_json::<Release>(&url, None)? else {
            return Ok(None);
        };
        ensure!(
            release.version == version
                && release.package_url.rsplit('/').next() == Some(name)
                && valid_checksum(&release.checksum),
            "Hex returned a different release for {name} {version}"
        );
        Ok(Some(release))
    }

    pub fn release(&self, name: &str, version: &str) -> Result<Release> {
        self.find_release(name, version)?
            .ok_or_else(|| ureq::Error::StatusCode(404).into())
    }

    pub fn verify_release(&self, name: &str, version: &str, inner: &str) -> Result<Release> {
        let release = self.release(name, version)?;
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

fn get_json<T: serde::de::DeserializeOwned>(url: &str, key: Option<&str>) -> Result<Option<T>> {
    let mut request = ureq::get(url)
        .header("accept", "application/json")
        .header("user-agent", concat!("trellis/", env!("CARGO_PKG_VERSION")));
    if let Some(key) = key {
        let mut value = ureq::http::HeaderValue::from_str(key).context("invalid HEXPM_API_KEY")?;
        value.set_sensitive(true);
        request = request.header("authorization", value);
    }
    let response = request
        .config()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .call();
    let mut response = match response {
        Err(ureq::Error::StatusCode(404)) => return Ok(None),
        other => other.with_context(|| format!("cannot check {url}"))?,
    };
    ensure!(
        response.status() == 200,
        "unexpected response checking {url}"
    );
    response
        .body_mut()
        .read_json()
        .map(Some)
        .with_context(|| format!("invalid JSON from {url}"))
}

fn valid_checksum(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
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
