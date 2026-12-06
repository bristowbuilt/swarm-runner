//! Per-member notes files under `<run_dir>/notes/<member>.md`. Files carry the detail; the board
//! only carries a one-line pointer to them.

use std::path::PathBuf;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::core::error::CoreError;
use crate::core::types::MemberName;

/// Largest notes file a member may write.
pub const MAX_NOTES_BYTES: usize = 64 * 1024;

impl SwarmBroker {
    fn notes_dir(&self) -> Result<PathBuf, BrokerError> {
        Ok(std::path::absolute(self.run_dir().join("notes"))?)
    }

    /// Writes (replacing) `member`'s notes file and posts one line saying where it is. The path
    /// comes only from the member's name, never from the caller.
    pub fn write_notes(&self, member: &MemberName, text: &str) -> Result<PathBuf, BrokerError> {
        if text.len() > MAX_NOTES_BYTES {
            return Err(CoreError::PermissionDenied {
                actor: member.to_string(),
                action: "write_notes",
                reason: format!(
                    "notes are {} bytes; the limit is {MAX_NOTES_BYTES} bytes. Shorten them",
                    text.len()
                ),
            }
            .into());
        }
        let dir = self.notes_dir()?;
        std::fs::create_dir_all(&dir)?;
        if std::fs::symlink_metadata(&dir)?.file_type().is_symlink() {
            return Err(CoreError::PermissionDenied {
                actor: member.to_string(),
                action: "write_notes",
                reason: format!(
                    "{} is a symlink; refusing to write through it",
                    dir.display()
                ),
            }
            .into());
        }
        let path = dir.join(format!("{}.md", member.as_str()));
        // Write a fresh temp file and rename it over the target: readers never see half a file,
        // and a symlink at the target is replaced rather than followed.
        let tmp = dir.join(format!(".{}.{}.tmp", member.as_str(), uuid::Uuid::new_v4()));
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes()))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(err) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.into());
        }
        self.post_message(
            member,
            None,
            &format!("[fyi] notes written: {}", path.display()),
        )?;
        Ok(path)
    }

    /// Notes files that exist now, sorted, as absolute paths.
    pub fn list_notes(&self) -> Vec<PathBuf> {
        let Ok(dir) = self.notes_dir() else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "md"))
            .collect();
        paths.sort();
        paths
    }
}
