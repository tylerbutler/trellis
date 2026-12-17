//! Publishing is serial. The interrupt thread and the normal exit path must
//! not restore a checkout while trellis or its Gleam child can still write it.

use anyhow::{Context, Result, bail};
use shared_child::SharedChild;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

static ACTIVE: Mutex<Option<Checkout>> = Mutex::new(None);

struct Checkout {
    path: PathBuf,
    manifest: String,
    lockfile: Option<Vec<u8>>,
    child: Option<Arc<SharedChild>>,
}

pub(super) fn install_interrupt_handler() -> Result<()> {
    // ctrlc runs this on a dedicated thread, not in a raw signal handler.
    ctrlc::set_handler(|| {
        let mut active = ACTIVE.lock().unwrap();
        if let Some(checkout) = active.take() {
            if let Some(child) = &checkout.child
                && let Err(err) = child.kill().and_then(|()| child.wait())
            {
                eprintln!("error: could not stop Gleam: {err}");
            }
            if let Err(err) = checkout.restore() {
                eprintln!("error: {err:#}");
            }
        }
        eprintln!("error: publish interrupted; check Hex before retrying");
        std::process::exit(crate::EXIT_INTERNAL_ERROR.into());
    })
    .context("cannot install publish interrupt handler")
}

pub(super) fn spawn(command: &mut Command) -> io::Result<Arc<SharedChild>> {
    let mut active = ACTIVE.lock().unwrap();
    let child = Arc::new(SharedChild::spawn(command)?);
    if let Some(checkout) = active.as_mut() {
        checkout.child = Some(Arc::clone(&child));
    }
    Ok(child)
}

pub(super) struct RestoreGuard;

impl RestoreGuard {
    pub(super) fn save(path: &Path, manifest: String) -> Result<Self> {
        let lock = path.join("manifest.toml");
        let lockfile = match fs::read(&lock) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == ErrorKind::NotFound && !lock.is_symlink() => None,
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", lock.display()));
            }
        };
        *ACTIVE.lock().unwrap() = Some(Checkout {
            path: path.to_owned(),
            manifest,
            lockfile,
            child: None,
        });
        Ok(Self)
    }

    pub(super) fn rewrite(&self, rewritten: &str) -> Result<()> {
        let active = ACTIVE.lock().unwrap();
        let path = active.as_ref().unwrap().path.join("gleam.toml");
        fs::write(&path, rewritten).with_context(|| format!("failed to write {}", path.display()))
    }

    pub(super) fn restore(&self) -> Result<()> {
        let mut active = ACTIVE.lock().unwrap();
        if let Some(checkout) = active.take() {
            checkout.restore()?;
        }
        Ok(())
    }
}

impl Drop for RestoreGuard {
    fn drop(&mut self) {
        if let Err(err) = self.restore() {
            eprintln!("error: {err:#}");
        }
    }
}

impl Checkout {
    fn restore(self) -> Result<()> {
        let mut errors = Vec::new();
        for (name, original) in [
            ("gleam.toml", Some(self.manifest.as_bytes())),
            ("manifest.toml", self.lockfile.as_deref()),
        ] {
            let path = self.path.join(name);
            let result = match original {
                Some(bytes) if fs::read(&path).is_ok_and(|current| current == bytes) => continue,
                Some(bytes) => fs::write(&path, bytes),
                None => match fs::remove_file(&path) {
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    result => result,
                },
            };
            if let Err(err) = result {
                errors.push(format!("{}: {err}", path.display()));
            }
        }
        if !errors.is_empty() {
            bail!("failed to restore {}", errors.join("; "));
        }
        Ok(())
    }
}
