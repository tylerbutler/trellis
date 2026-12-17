//! Publishing is serial. The interrupt thread and the normal exit path must
//! not restore a checkout while trellis or its Gleam child can still write it.

use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use shared_child::SharedChild;
use std::fs;
use std::io::{self, ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::{Arc, Mutex};

static ACTIVE: Mutex<Option<Checkout>> = Mutex::new(None);

struct Checkout {
    path: PathBuf,
    manifest: Option<String>,
    lockfile: Option<Vec<u8>>,
    child: Option<Arc<SharedChild>>,
}

pub(super) fn install_interrupt_handler() -> Result<()> {
    // ctrlc runs this on a dedicated thread, not in a raw signal handler.
    ctrlc::set_handler(|| {
        let mut active = ACTIVE.lock().unwrap();
        if let Some(checkout) = active.take() {
            if let Some(child) = &checkout.child
                && let Err(err) = stop(child)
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
    #[cfg(unix)]
    if active.is_some() {
        command.process_group(0);
    }
    let child = Arc::new(SharedChild::spawn(command)?);
    if let Some(checkout) = active.as_mut() {
        checkout.child = Some(Arc::clone(&child));
    }
    Ok(child)
}

pub(super) fn capture_stderr(command: &mut Command) -> io::Result<Output> {
    let child = spawn(command)?;
    let mut stderr = Vec::new();
    let read = child
        .take_stderr()
        .expect("piped stderr")
        .read_to_end(&mut stderr);
    let status = wait(child)?;
    read?;
    Ok(Output {
        status,
        stdout: Vec::new(),
        stderr,
    })
}

#[cfg(unix)]
fn pid(child: &SharedChild) -> Pid {
    Pid::from_raw(child.id() as i32).expect("positive child PID")
}

fn stop(child: &SharedChild) -> io::Result<()> {
    #[cfg(unix)]
    match kill_process_group(pid(child), Signal::KILL) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {}
        Err(err) => return Err(err.into()),
    }
    #[cfg(not(unix))]
    child.kill()?;
    child.wait()?;
    Ok(())
}

pub(super) fn wait(child: Arc<SharedChild>) -> io::Result<ExitStatus> {
    #[cfg(unix)]
    {
        // Keep the group leader's PID reserved until the interrupt handler can
        // no longer signal it, even if the launcher exits during cancellation.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        rustix::io::retry_on_intr(|| waitid(WaitId::Pid(pid(&child)), options))?;
        if let Some(checkout) = ACTIVE.lock().unwrap().as_mut() {
            checkout.child = None;
        }
    }
    child.wait()
}

pub(super) struct RestoreGuard;

impl RestoreGuard {
    pub(super) fn save(path: &Path) -> Result<Self> {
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
            manifest: None,
            lockfile,
            child: None,
        });
        Ok(Self)
    }

    pub(super) fn rewrite(&self, original: String, rewritten: &str) -> Result<()> {
        let mut active = ACTIVE.lock().unwrap();
        let checkout = active.as_mut().unwrap();
        let path = checkout.path.join("gleam.toml");
        let current =
            fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
        ensure!(
            current == original.as_bytes(),
            "{} changed during validation; refusing to overwrite it",
            path.display()
        );
        if original == rewritten {
            return Ok(());
        }
        checkout.manifest = Some(original);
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
        let manifest = self
            .manifest
            .as_ref()
            .map(|text| ("gleam.toml", Some(text.as_bytes())));
        let lockfile = ("manifest.toml", self.lockfile.as_deref());
        for (name, original) in manifest.into_iter().chain([lockfile]) {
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
