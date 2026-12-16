//! `<hub_home>/hub.lock`: at most one `EngineManager` per Hub home. The file holds the owner's
//! PID; a lock whose process is gone is stale and taken over. Dropping the lock removes it.

use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::error::EngineError;

/// How long an unparsable lock (its owner still writing the PID) counts as held.
const UNREADABLE_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) struct HubLock {
    path: PathBuf,
}

impl HubLock {
    /// Takes `<home>/hub.lock`, or fails with `Conflict` while another live engine holds it.
    pub(crate) fn acquire(home: &Path) -> Result<Self, EngineError> {
        let path = home.join("hub.lock");
        // Two tries: the second follows the removal of a stale lock.
        for _ in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    let lock = Self { path };
                    write!(file, "{}", std::process::id())?;
                    return Ok(lock);
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    if held(&path)? {
                        return Err(busy(home));
                    }
                    match std::fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(err) if err.kind() == ErrorKind::NotFound => {}
                        Err(err) => return Err(err.into()),
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(busy(home))
    }
}

impl Drop for HubLock {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.path) {
            tracing::debug!(%err, "hub lock already gone");
        }
    }
}

fn busy(home: &Path) -> EngineError {
    EngineError::Conflict(format!(
        "another swarm-runner engine is using {}",
        home.display()
    ))
}

/// Whether the lock at `path` belongs to a live engine.
fn held(path: &Path) -> Result<bool, EngineError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    if let Ok(pid) = text.trim().parse::<u32>() {
        return Ok(pid == std::process::id() || pid_alive(pid));
    }
    let age = std::fs::metadata(path)?
        .modified()?
        .elapsed()
        .unwrap_or_default();
    Ok(age < UNREADABLE_GRACE)
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    Command::new("tasklist")
        .args(["/FI", &filter, "/NH", "/FO", "CSV"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
}

#[cfg(test)]
mod tests {
    use super::HubLock;

    #[test]
    fn second_lock_is_refused_and_stale_locks_are_taken_over()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let first = HubLock::acquire(tmp.path())?;
        assert!(HubLock::acquire(tmp.path()).is_err());
        drop(first);
        assert!(!tmp.path().join("hub.lock").exists());
        // A PID that cannot be running (beyond every OS's PID range) is stale.
        std::fs::write(tmp.path().join("hub.lock"), "4294967294")?;
        let taken = HubLock::acquire(tmp.path())?;
        let pid = std::fs::read_to_string(tmp.path().join("hub.lock"))?;
        assert_eq!(pid, std::process::id().to_string());
        drop(taken);
        Ok(())
    }
}
