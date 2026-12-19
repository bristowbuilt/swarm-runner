//! `<hub_home>/hub.lock`: at most one `EngineManager` per Hub home. The engine holds an OS
//! exclusive advisory lock on the file (released by the kernel when the process dies, so a
//! stale lock never blocks, even when its PID was recycled after a reboot) and writes its PID
//! into it for humans. Dropping the lock removes the file.

use std::fs::{File, OpenOptions};
use std::io::{Seek as _, Write as _};
use std::path::{Path, PathBuf};

use fs4::fs_std::FileExt as _;

use crate::error::EngineError;

#[derive(Debug)]
pub(crate) struct HubLock {
    path: PathBuf,
    /// Holds the OS lock for as long as it is open.
    file: Option<File>,
}

impl HubLock {
    /// Takes `<home>/hub.lock`, or fails with `Conflict` while another live engine holds it.
    pub(crate) fn acquire(home: &Path) -> Result<Self, EngineError> {
        let path = home.join("hub.lock");
        // A retry follows a holder that unlinked the file between our open and our lock.
        for _ in 0..3 {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            if !file.try_lock_exclusive()? {
                return Err(busy(home));
            }
            if !same_file(&file, &path) {
                continue;
            }
            file.set_len(0)?;
            file.rewind()?;
            write!(file, "{}", std::process::id())?;
            return Ok(Self {
                path,
                file: Some(file),
            });
        }
        Err(busy(home))
    }
}

impl Drop for HubLock {
    /// Unlinks the file while still holding the lock on Unix (on Windows an open handle cannot be
    /// unlinked, so close it first).
    fn drop(&mut self) {
        #[cfg(windows)]
        let _ = self.file.take();
        if let Err(err) = std::fs::remove_file(&self.path) {
            tracing::debug!(%err, "hub lock already gone");
        }
        #[cfg(not(windows))]
        let _ = self.file.take();
    }
}

/// Whether `path` still names the file we locked (not a newer one created after an unlink).
#[cfg(unix)]
fn same_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(held), Ok(named)) => held.dev() == named.dev() && held.ino() == named.ino(),
        _ => false,
    }
}

/// Windows cannot unlink a file another process holds open, so the path is always ours.
#[cfg(not(unix))]
fn same_file(_file: &File, path: &Path) -> bool {
    path.exists()
}

fn busy(home: &Path) -> EngineError {
    EngineError::Conflict(format!(
        "another swarm-runner engine is using {}",
        home.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::HubLock;

    #[test]
    fn second_lock_is_refused_and_stale_pid_files_are_taken_over()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let first = HubLock::acquire(tmp.path())?;
        assert!(HubLock::acquire(tmp.path()).is_err());
        drop(first);
        assert!(!tmp.path().join("hub.lock").exists());
        // A leftover file without an OS lock (a crashed engine, a recycled PID) is stale.
        std::fs::write(tmp.path().join("hub.lock"), "1")?;
        let mut taken = HubLock::acquire(tmp.path())?;
        let file = taken.file.as_mut().ok_or("lock file missing")?;
        std::io::Seek::rewind(file)?;
        let mut pid = String::new();
        std::io::Read::read_to_string(file, &mut pid)?;
        assert_eq!(pid, std::process::id().to_string());
        drop(taken);
        Ok(())
    }

    #[test]
    fn dropped_lock_can_be_reacquired() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        for _ in 0..3 {
            let lock = HubLock::acquire(tmp.path())?;
            assert!(HubLock::acquire(tmp.path()).is_err());
            drop(lock);
        }
        Ok(())
    }
}
