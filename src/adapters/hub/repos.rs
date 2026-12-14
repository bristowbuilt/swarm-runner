use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use uuid::Uuid;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::platform::{
    background_std_command, win_compat::strip_verbatim_disk_prefix, write_file_atomic,
};
use crate::adapters::project_init::{ProjectInitError, init_greenfield_project};
use crate::core::advisor::{
    DEFAULT_ADVISOR_MEMORY, DEFAULT_USER_MEMORY, MAX_ADVISOR_MEMORY_LINES, MAX_USER_MEMORY_LINES,
    derive_repo_id, validate_memory_update,
};

use super::SwarmHub;
use super::store::{AdvisorStore, merge_discovered_disk_runs};
use super::types::{
    DiffFileStat, HubError, HubEvent, RegisteredRepo, RepoDiffSnapshot, RepoListEntry,
    RepoSnapshot, lock_hub,
};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    pub fn register_repo(&self, path: &Path) -> Result<RegisteredRepo, HubError> {
        self.register_repo_with_name(path, None)
    }

    pub(crate) fn register_repo_with_name(
        &self,
        path: &Path,
        name_override: Option<&str>,
    ) -> Result<RegisteredRepo, HubError> {
        if !path.is_dir() {
            return Err(HubError::InvalidPath(format!(
                "'{}' is not an existing directory",
                path.display()
            )));
        }
        let canonical = crate::adapters::platform::canonicalize(path)?;
        let path_str = canonical.to_string_lossy().into_owned();
        let id = derive_repo_id(&path_str);
        let name = name_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || {
                    canonical
                        .file_name()
                        .map_or_else(|| id.clone(), |n| n.to_string_lossy().into_owned())
                },
                ToOwned::to_owned,
            );

        // Initialize `.swarm/advisor.md` and `.swarm/advisor.db` on registration.
        let swarm_dir = canonical.join(".swarm");
        fs::create_dir_all(&swarm_dir)?;
        let advisor_md = swarm_dir.join("advisor.md");
        if !advisor_md.is_file() {
            fs::write(&advisor_md, DEFAULT_ADVISOR_MEMORY)?;
        }
        let _ = AdvisorStore::open(&canonical)?;

        let entry = {
            let mut guard = lock_hub(&self.repos)?;
            if let Some(existing) = guard.iter().find(|r| r.id == id || r.path == path_str) {
                return Ok(existing.clone());
            }
            let entry = RegisteredRepo {
                id: id.clone(),
                name,
                path: path_str,
                added_at_utc: Utc::now().to_rfc3339(),
            };
            guard.push(entry.clone());
            save_repos_file(&self.hub_home.join("repos.json"), &guard)?;
            entry
        };
        if let Ok(mut tokens) = self.advisor_tokens.lock() {
            tokens
                .entry(id)
                .or_insert_with(|| Uuid::new_v4().to_string());
        }
        self.emit(HubEvent::ReposUpdated);
        Ok(entry)
    }

    /// Initializes a brand-new greenfield git project at `target_dir` and registers it in the Hub.
    pub fn create_and_register_project(
        &self,
        target_dir: &Path,
        name: Option<&str>,
    ) -> Result<RegisteredRepo, HubError> {
        let initialized = init_greenfield_project(target_dir, name).map_err(|err| match err {
            ProjectInitError::InvalidName(_)
            | ProjectInitError::DirectoryNotEmpty(_)
            | ProjectInitError::AlreadyGitRepo(_)
            | ProjectInitError::NotADirectory(_) => HubError::InvalidPath(err.to_string()),
            ProjectInitError::Io(io_err) => HubError::Io(io_err),
            ProjectInitError::GitFailed(msg) => HubError::Io(std::io::Error::other(msg)),
        })?;
        self.register_repo_with_name(&initialized.path, Some(&initialized.name))
    }

    pub fn remove_repo(&self, repo_id: &str) -> Result<(), HubError> {
        if self.has_active_swarm(repo_id) {
            return Err(HubError::SwarmAlreadyActive(repo_id.to_owned()));
        }
        let mut guard = lock_hub(&self.repos)?;
        let before = guard.len();
        guard.retain(|r| r.id != repo_id);
        if guard.len() == before {
            return Err(HubError::RepoNotFound(repo_id.to_owned()));
        }
        save_repos_file(&self.hub_home.join("repos.json"), &guard)?;
        drop(guard);
        if let Ok(mut tokens) = self.advisor_tokens.lock() {
            tokens.remove(repo_id);
        }
        self.emit(HubEvent::ReposUpdated);
        Ok(())
    }

    pub fn get_repo(&self, repo_id: &str) -> Result<RegisteredRepo, HubError> {
        let guard = lock_hub(&self.repos)?;
        guard
            .iter()
            .find(|r| r.id == repo_id)
            .cloned()
            .ok_or_else(|| HubError::RepoNotFound(repo_id.to_owned()))
    }

    pub fn find_repo_by_name_or_id(&self, query: &str) -> Result<RegisteredRepo, HubError> {
        let needle = query.trim().to_ascii_lowercase();
        let guard = lock_hub(&self.repos)?;
        guard
            .iter()
            .find(|r| r.id.eq_ignore_ascii_case(&needle) || r.name.eq_ignore_ascii_case(&needle))
            .cloned()
            .ok_or_else(|| HubError::RepoNotFound(query.to_owned()))
    }

    pub fn list_repos(&self) -> Result<Vec<RepoListEntry>, HubError> {
        let repos = lock_hub(&self.repos)?.clone();
        Ok(repos
            .into_iter()
            .map(|repo| {
                let attention = self.repo_attention(&repo.id);
                RepoListEntry { repo, attention }
            })
            .collect())
    }

    /// Computes a bounded read-only git diff snapshot for the repository's Diff tab.
    pub fn repo_diff_snapshot(&self, repo_id: &str) -> Result<RepoDiffSnapshot, HubError> {
        const MAX_DIFF_CHARS: usize = 60_000;
        let repo = self.get_repo(repo_id)?;
        let root = Path::new(&repo.path);
        let branch = run_git_capture(root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|| "HEAD".to_owned());
        let head_short =
            run_git_capture(root, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();

        let working_diff = run_git_capture(root, &["diff", "HEAD"]).unwrap_or_default();
        let (source, numstat_raw, raw_diff) = if working_diff.trim().is_empty() {
            let stat = run_git_capture(root, &["show", "--numstat", "--format=", "HEAD"])
                .unwrap_or_default();
            let show = run_git_capture(root, &["show", "--format=", "HEAD"]).unwrap_or_default();
            ("latest_commit".to_owned(), stat, show)
        } else {
            let stat = run_git_capture(root, &["diff", "--numstat", "HEAD"]).unwrap_or_default();
            ("working_tree".to_owned(), stat, working_diff)
        };

        let mut files = Vec::new();
        let mut total_added = 0usize;
        let mut total_removed = 0usize;
        for line in numstat_raw.lines() {
            let mut parts = line.split('\t');
            let (Some(a), Some(r), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let added = a.parse::<usize>().unwrap_or(0);
            let removed = r.parse::<usize>().unwrap_or(0);
            total_added += added;
            total_removed += removed;
            files.push(DiffFileStat {
                path: path.to_owned(),
                added,
                removed,
            });
        }

        let truncated = raw_diff.len() > MAX_DIFF_CHARS;
        let diff = if truncated {
            let cut = raw_diff
                .char_indices()
                .take_while(|(idx, _)| *idx < MAX_DIFF_CHARS)
                .last()
                .map_or(0, |(idx, ch)| idx + ch.len_utf8());
            format!("{}\n\n… diff truncated at 60 KB …", &raw_diff[..cut])
        } else {
            raw_diff
        };

        Ok(RepoDiffSnapshot {
            branch,
            head_short,
            source,
            total_added,
            total_removed,
            files,
            diff,
            truncated,
        })
    }

    pub fn read_user_memory(&self) -> Result<String, HubError> {
        let path = self.hub_home.join("user.md");
        if !path.is_file() {
            fs::write(&path, DEFAULT_USER_MEMORY)?;
        }
        Ok(fs::read_to_string(path)?)
    }

    pub fn write_user_memory(&self, content: &str) -> Result<String, HubError> {
        let cleaned = validate_memory_update(content, MAX_USER_MEMORY_LINES)?;
        fs::write(self.hub_home.join("user.md"), &cleaned)?;
        self.emit(HubEvent::MemoryUpdated {
            repo_id: None,
            scope: "user".to_owned(),
        });
        Ok(cleaned)
    }

    pub fn read_repo_memory(&self, repo_id: &str) -> Result<String, HubError> {
        let repo = self.get_repo(repo_id)?;
        let path = PathBuf::from(&repo.path).join(".swarm/advisor.md");
        if !path.is_file() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, DEFAULT_ADVISOR_MEMORY)?;
        }
        Ok(fs::read_to_string(path)?)
    }

    pub fn write_repo_memory(&self, repo_id: &str, content: &str) -> Result<String, HubError> {
        let repo = self.get_repo(repo_id)?;
        let cleaned = validate_memory_update(content, MAX_ADVISOR_MEMORY_LINES)?;
        let path = PathBuf::from(&repo.path).join(".swarm/advisor.md");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, &cleaned)?;
        self.emit(HubEvent::MemoryUpdated {
            repo_id: Some(repo_id.to_owned()),
            scope: "repo".to_owned(),
        });
        Ok(cleaned)
    }

    pub fn open_store(&self, repo_id: &str) -> Result<(RegisteredRepo, AdvisorStore), HubError> {
        let repo = self.get_repo(repo_id)?;
        let store = AdvisorStore::open(Path::new(&repo.path))?;
        Ok((repo, store))
    }

    pub fn repo_snapshot(&self, repo_id: &str) -> Result<RepoSnapshot, HubError> {
        let (repo, store) = self.open_store(repo_id)?;
        let messages = store.list_messages(200)?;
        let interviews = store.list_interview_cards()?;
        let briefs = store.list_brief_proposals()?;
        let blueprints = store.list_blueprints()?;
        let blueprint_links = store.list_blueprint_brief_links(None)?;
        let escalations = store.list_escalations()?;
        let mut runs = store.list_run_records()?;
        merge_discovered_disk_runs(Path::new(&repo.path), &mut runs);
        let mechanic_runs = store.list_mechanic_runs(25).unwrap_or_default();
        let repo_memory = self.read_repo_memory(repo_id)?;
        let user_memory = self.read_user_memory()?;
        let attention = self.repo_attention(repo_id);
        let canonical_repo = crate::adapters::platform::canonicalize(Path::new(&repo.path))
            .unwrap_or_else(|_| PathBuf::from(&repo.path));
        let is_greenfield_empty = super::advisor::detect_is_greenfield_empty(&canonical_repo);
        Ok(RepoSnapshot {
            repo,
            attention,
            messages,
            interviews,
            briefs,
            blueprints,
            blueprint_links,
            escalations,
            runs,
            mechanic_runs,
            repo_memory,
            user_memory,
            is_greenfield_empty,
        })
    }
}

pub(super) fn load_repos_file(path: &Path) -> Result<Vec<RegisteredRepo>, HubError> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)?;
    let parsed: Vec<RegisteredRepo> = serde_json::from_str(&raw)?;
    let mut migrated = false;
    let mut seen_paths = std::collections::HashSet::new();
    let mut normalized_repos = Vec::with_capacity(parsed.len());

    for mut repo in parsed {
        let normalized = strip_verbatim_disk_prefix(PathBuf::from(&repo.path))
            .to_string_lossy()
            .into_owned();
        if normalized != repo.path {
            repo.path = normalized;
            migrated = true;
        }
        let dedup_key = if cfg!(windows) {
            repo.path.to_ascii_lowercase()
        } else {
            repo.path.clone()
        };
        if seen_paths.insert(dedup_key) {
            normalized_repos.push(repo);
        } else {
            migrated = true;
        }
    }

    if migrated && let Err(err) = save_repos_file(path, &normalized_repos) {
        tracing::warn!(
            path = %path.display(),
            error = %err,
            "failed to persist migrated repos.json; continuing with normalized entries"
        );
    }
    Ok(normalized_repos)
}

fn save_repos_file(path: &Path, repos: &[RegisteredRepo]) -> Result<(), HubError> {
    let encoded = serde_json::to_string_pretty(repos)?;
    write_file_atomic(path, encoded.as_bytes())?;
    Ok(())
}

fn run_git_capture(repo_root: &Path, args: &[&str]) -> Option<String> {
    let out = background_std_command("git")
        .args(args)
        .current_dir(repo_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim_end().to_owned())
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "unit test assertions fail loudly")]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn load_repos_file_deduplicates_normalized_paths_preserving_first_id() {
        let tmp = TempDir::new().expect("tempdir");
        let repos_path = tmp.path().join("repos.json");
        let seeded = vec![
            RegisteredRepo {
                id: "first-legacy-id".to_owned(),
                name: "app".to_owned(),
                path: r"\\?\C:\Users\me\repo".to_owned(),
                added_at_utc: "2026-12-01T00:00:00Z".to_owned(),
            },
            RegisteredRepo {
                id: "second-dup-id".to_owned(),
                name: "app".to_owned(),
                path: r"C:\Users\me\repo".to_owned(),
                added_at_utc: "2026-12-02T00:00:00Z".to_owned(),
            },
        ];
        fs::write(
            &repos_path,
            serde_json::to_string_pretty(&seeded).expect("json"),
        )
        .expect("write");

        let loaded = load_repos_file(&repos_path).expect("load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "first-legacy-id");
        assert_eq!(loaded[0].path, r"C:\Users\me\repo");

        let persisted: Vec<RegisteredRepo> =
            serde_json::from_str(&fs::read_to_string(&repos_path).expect("read")).expect("parse");
        assert_eq!(persisted, loaded);
    }

    #[test]
    fn repo_snapshot_reports_is_greenfield_empty_only_without_source_files() {
        use crate::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
        use std::sync::Arc;

        #[derive(Debug, Default)]
        struct NoopExec;
        impl TurnExecutor for NoopExec {
            fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
                Box::pin(async {
                    Ok(TurnOutcome {
                        session_id: None,
                        final_text: String::new(),
                        quota_exhausted: false,
                    })
                })
            }
        }

        let tmp = TempDir::new().expect("tempdir");
        let repo_dir = tmp.path().join("greenfield-repo");
        fs::create_dir_all(&repo_dir).expect("mkdir");
        fs::write(repo_dir.join("README.md"), "# demo\n").expect("readme");
        fs::write(repo_dir.join(".gitignore"), "target/\n").expect("gitignore");

        let hub = SwarmHub::open(tmp.path().join("hub"), Arc::new(NoopExec)).expect("open hub");
        let reg = hub.register_repo(&repo_dir).expect("register");

        let empty_snap = hub.repo_snapshot(&reg.id).expect("snapshot empty");
        assert!(empty_snap.is_greenfield_empty);

        fs::create_dir_all(repo_dir.join("src")).expect("mkdir src");
        fs::write(repo_dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");

        let non_empty_snap = hub.repo_snapshot(&reg.id).expect("snapshot non-empty");
        assert!(!non_empty_snap.is_greenfield_empty);
    }
}
