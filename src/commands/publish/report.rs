//! Correlate one native publish with the public Hex artifact. Neither a
//! successful exit nor a version appearing on Hex identifies the uploaded bytes.

use crate::config::RetryConfig;
use crate::hex::{HexClient, Release, StageKind, StageStatus};
use crate::json::{PublishOutcome, PublishPackage};
use crate::tools;
use anyhow::{Context, Result, bail, ensure};
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

const CHECKSUM: &str = "INFO Generated Hex package inner checksum checksum=";
const PACKAGE_UPLOAD: &str = "INFO Publishing package, replace: false";
const DOCS_UPLOAD: &str = "INFO publishing_documentation";
const RATE_LIMIT: &str = "The rate limit for the Hex API has been exceeded";

fn retry_read(err: &anyhow::Error) -> bool {
    match err.downcast_ref::<ureq::Error>() {
        // Verification can precede propagation of an accepted upload.
        Some(ureq::Error::StatusCode(code)) => matches!(code, 404 | 408 | 429 | 500..=599),
        Some(_) => true,
        None => matches!(err.downcast_ref::<Retry>(), Some(Retry::PendingDocs)),
    }
}

pub(super) fn pending_dependency(
    hex: &HexClient,
    member: &crate::workspace::Member,
    retry: &RetryConfig,
) -> Result<bool> {
    let name = &member.name;
    let version = member.version();
    let stage = tools::with_retry_if(
        retry,
        &format!("check staged dependency {name} {version}"),
        retry_read,
        || hex.stage(name, version, StageKind::Release),
    )?;
    match stage.map(|stage| stage.status) {
        Some(StageStatus::Staged) => Ok(true),
        Some(StageStatus::Rejected | StageStatus::Expired) => {
            bail!("Hex stage for dependency {name} {version} was rejected or expired")
        }
        _ => Ok(false),
    }
}

enum Staging {
    Clear,
    Pending(StageKind),
    Approved(Release),
}

// Hex attaches docs to a staged release. A separate docs stage belongs to
// an already public release and does not prevent dependents from using it.
fn staging(
    hex: &HexClient,
    package: &mut PublishPackage<'_>,
    retry: &RetryConfig,
) -> Result<Staging> {
    let name = package.package;
    let version = package.version;
    let mut state = Staging::Clear;
    for kind in [StageKind::Release, StageKind::Docs] {
        let Some(stage) = tools::with_retry_if(
            retry,
            &format!("check staged uploads for {name} {version}"),
            retry_read,
            || hex.stage(name, version, kind),
        )?
        else {
            continue;
        };
        match stage.status {
            StageStatus::Staged => {
                if kind == StageKind::Docs {
                    tools::with_retry_if(
                        retry,
                        "check public release for staged docs",
                        retry_read,
                        || hex.release(name, version),
                    )?;
                }
                return Ok(Staging::Pending(kind));
            }
            StageStatus::Approved => {
                let public =
                    tools::with_retry_if(retry, "check approved Hex upload", retry_read, || {
                        hex.release(name, version)
                    })?;
                match kind {
                    StageKind::Release => ensure!(
                        stage.checksum == public.checksum,
                        "approved and public Hex checksums differ"
                    ),
                    StageKind::Docs => {
                        ensure!(public.has_docs, "approved docs are not public on Hex")
                    }
                }
                state = Staging::Approved(public);
            }
            StageStatus::Rejected | StageStatus::Expired => {
                package.outcome = PublishOutcome::Failed;
                let reason = if matches!(stage.status, StageStatus::Expired) {
                    "expired"
                } else {
                    "rejected"
                };
                bail!("Hex stage for {name} {version} was {reason}; review it before resubmitting");
            }
        }
    }
    Ok(state)
}

pub(super) fn preflight(
    hex: &HexClient,
    package: &mut PublishPackage<'_>,
    retry: &RetryConfig,
) -> Result<bool> {
    let name = package.package;
    let version = package.version;
    package.outcome = PublishOutcome::Unknown;
    let public = match staging(hex, package, retry)? {
        Staging::Pending(kind) => {
            package.outcome = PublishOutcome::Staged { kind };
            return Ok(false);
        }
        Staging::Approved(public) => Some(public),
        Staging::Clear => tools::with_retry_if(
            retry,
            &format!("check {name} {version}"),
            retry_read,
            || hex.find_release(name, version),
        )?,
    };
    if let Some(public) = public {
        ensure!(
            public.has_docs,
            "{name} {version} is public without docs; check Hex before resuming"
        );
        package.outcome = PublishOutcome::Skipped;
        return Ok(false);
    }
    // Until the native upload starts, preparation errors are definite failures.
    package.outcome = PublishOutcome::Failed;
    Ok(true)
}

// The checksum trace and upload milestones are not a versioned Gleam API.
fn check_version(gleam: &str, path: &Path) -> Result<()> {
    let output = Command::new(gleam)
        .arg("--version")
        .current_dir(path)
        .output()
        .context("cannot check Gleam version for --report")?;
    let version = std::str::from_utf8(&output.stdout)?.trim();
    ensure!(
        output.status.success()
            && matches!(
                version,
                "gleam 1.16.0"
                    | "gleam 1.17.0"
                    | "gleam 1.18.0"
                    | "gleam 1.18.1"
                    | "gleam 1.19.0"
                    | "gleam 1.19.1"
                    | "gleam 1.19.2"
            ),
        "unsupported Gleam version for publish --report: {version:?}"
    );
    Ok(())
}

pub(super) fn publish(
    path: &Path,
    package: &mut PublishPackage<'_>,
    hex: &HexClient,
    retry: &RetryConfig,
) -> Result<()> {
    let gleam = tools::gleam_bin();
    check_version(&gleam, path)?;

    let name = package.package;
    let version = package.version;
    let verify = |inner: &str, require_docs: bool| {
        tools::with_retry_if(
            retry,
            &format!("verify {name} {version} on Hex"),
            retry_read,
            || {
                let release = hex.verify_release(name, version, inner)?;
                ensure!(!require_docs || release.has_docs, Retry::PendingDocs);
                Ok(release)
            },
        )
    };
    let mut docs_only: Option<(String, String)> = None;
    let mut first = true;
    let result = tools::with_retry_if(
        retry,
        &format!("publish {name} {version}"),
        |err| matches!(err.downcast_ref::<Retry>(), Some(Retry::Rejected)),
        || {
            let args = if let Some((inner, outer)) = &docs_only {
                if let Staging::Pending(kind) = staging(hex, package, retry)? {
                    package.outcome = PublishOutcome::Staged { kind };
                    return Ok(None);
                }
                let current = verify(inner, false)?;
                ensure!(
                    !current.has_docs && &current.checksum == outer,
                    "Hex package or docs changed before recovery"
                );
                ["docs", "publish"]
            } else {
                if !preflight(hex, package, retry)? {
                    if !first && matches!(package.outcome, PublishOutcome::Skipped) {
                        package.outcome = PublishOutcome::Unknown;
                        bail!("{name} {version} appeared on Hex before retry");
                    }
                    return Ok(None);
                }
                ["publish", "--yes"]
            };
            first = false;
            let (status, evidence) = invoke(&gleam, path, args, package)?;
            if let Staging::Pending(kind) = staging(hex, package, retry)? {
                if kind == StageKind::Docs {
                    let inner = docs_only
                        .as_ref()
                        .map(|(inner, _)| inner)
                        .or(evidence.inner.as_ref())
                        .context("missing package checksum for staged docs")?;
                    verify(inner, false)?;
                }
                package.outcome = PublishOutcome::Staged { kind };
                return Ok(None);
            }
            let target = format!("Publishing {name} v{version}");
            let events: Vec<_> = evidence.events.iter().map(String::as_str).collect();
            let rejected = status.code() == Some(1) && evidence.rejected;
            let success = status.success() && !evidence.rejected;
            if let Some((inner, _)) = &docs_only {
                ensure!(
                    evidence.inner.is_none(),
                    "unexpected package checksum during docs recovery"
                );
                if success
                    && events
                        == [
                            "Publishing documentation",
                            DOCS_UPLOAD,
                            "Published documentation",
                        ]
                {
                    return Ok(Some(inner.clone()));
                }
                if rejected && events == ["Publishing documentation", DOCS_UPLOAD] {
                    return Err(Retry::Rejected.into());
                }
                verify(inner, false)?;
                bail!("cannot confirm docs recovery for {name} {version}");
            }
            let inner = evidence
                .inner
                .context("Gleam did not report the package checksum")?;
            if success
                && events
                    == [
                        target.as_str(),
                        PACKAGE_UPLOAD,
                        "Publishing documentation",
                        DOCS_UPLOAD,
                        "Published package and documentation",
                    ]
            {
                return Ok(Some(inner));
            }
            if rejected {
                if events == [target.as_str(), PACKAGE_UPLOAD] {
                    return Err(Retry::Rejected.into());
                }
                if events
                    == [
                        target.as_str(),
                        PACKAGE_UPLOAD,
                        "Publishing documentation",
                        DOCS_UPLOAD,
                    ]
                {
                    let release = verify(&inner, false)?;
                    ensure!(
                        !release.has_docs,
                        "refusing to overwrite existing documentation"
                    );
                    docs_only = Some((inner, release.checksum));
                    return Err(Retry::Rejected.into());
                }
            }
            // Reconcile a lost response with reads only. A public match cannot
            // substitute for missing native acceptance or docs evidence.
            verify(&inner, false)?;
            bail!(
                "Hex content matches but `gleam publish --yes` did not confirm both uploads ({status})"
            );
        },
    );
    if let Err(err) = &result
        && matches!(err.downcast_ref::<Retry>(), Some(Retry::Rejected))
    {
        package.outcome = PublishOutcome::Failed;
    }
    let Some(inner) = result? else {
        return Ok(());
    };
    let release = verify(&inner, true)?;
    if let Some((_, outer)) = docs_only {
        ensure!(
            release.checksum == outer,
            "Hex package changed during docs recovery"
        );
    }
    package.outcome = PublishOutcome::Matched {
        sha256: release.checksum,
    };
    Ok(())
}

fn invoke(
    gleam: &str,
    path: &Path,
    args: [&str; 2],
    package: &mut PublishPackage<'_>,
) -> Result<(ExitStatus, Evidence)> {
    crate::status!("[{}] $ gleam {}", package.package, args.join(" "));
    let mut command = Command::new(gleam);
    command
        .current_dir(path)
        .args(args)
        .env_remove("FORCE_COLOR")
        .env("GLEAM_LOG_NOCOLOUR", "1")
        .env("GLEAM_LOG", "gleam_cli::publish=info,gleam_core::hex=info")
        .stderr(Stdio::piped());
    let child = super::restore::spawn(&mut command).map_err(|err| match err.kind() {
        ErrorKind::WouldBlock | ErrorKind::Interrupted => {
            anyhow::Error::new(Retry::Rejected).context(err)
        }
        _ => err.into(),
    })?;
    package.outcome = PublishOutcome::Unknown;
    let evidence = Evidence::read(BufReader::new(child.take_stderr().expect("piped stderr")));
    Ok((super::restore::wait(child)?, evidence?))
}

// Only a failed spawn or an explicit Hex rate-limit rejection permits replay.
// A timeout, a missing log line or a 404 cannot rule out a staged release.
#[derive(Debug)]
enum Retry {
    Rejected,
    PendingDocs,
}

impl std::fmt::Display for Retry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Rejected => "upload could not start or Hex rejected it due to rate limiting",
            Self::PendingDocs => "Hex does not report public documentation yet",
        })
    }
}

impl std::error::Error for Retry {}

#[derive(Default)]
struct Evidence {
    inner: Option<String>,
    events: Vec<String>,
    rejected: bool,
}

impl Evidence {
    fn read(stderr: impl BufRead) -> Result<Self> {
        let mut evidence = Self::default();
        let mut diagnostic = Vec::new();
        let mut invalid_checksum = false;
        for line in stderr.lines() {
            let line = line?;
            let text = line.trim();
            if !text.starts_with("INFO ") {
                eprintln!("{line}");
            }
            if text.is_empty() {
                continue;
            }
            if text.starts_with("error:") || !diagnostic.is_empty() {
                diagnostic.push(text.to_owned());
                continue;
            }
            if let Some(hash) = text.strip_prefix(CHECKSUM) {
                // Drain stderr even on bad evidence so Gleam can finish normally.
                invalid_checksum |= evidence.inner.is_some()
                    || !evidence.events.is_empty()
                    || hash.len() != 64
                    || !hash.bytes().all(|b| b.is_ascii_hexdigit());
                evidence.inner = Some(hash.to_owned());
            } else if text.starts_with("Publishing ")
                || text.starts_with("Published ")
                || text.starts_with("INFO Publishing package")
                || text == DOCS_UPLOAD
            {
                evidence.events.push(text.to_owned());
            }
        }
        ensure!(!invalid_checksum, "ambiguous Gleam package checksum");
        // Unexpected-response errors can quote arbitrary server text. Require
        // the entire Gleam diagnostic, not just a rate-limit substring.
        evidence.rejected = matches!(diagnostic.as_slice(), [title, intro, detail, reason]
            if title == "error: Hex API failure"
                && intro == "There was a problem when using the Hex API."
                && detail == "This was error from the Hex client library:"
                && matches!(reason.strip_prefix(RATE_LIMIT), Some("" | " for this IP")));
        if !evidence.rejected {
            evidence.events.extend(diagnostic);
        }
        Ok(evidence)
    }
}
