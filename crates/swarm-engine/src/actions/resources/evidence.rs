use super::{EngineError, held};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, process::Command};
use swarm_core::ids::{CommitSha, RepoId};
use swarm_store::HubRepoEntry;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    producer: RepoId,
    sha: CommitSha,
    version: String,
    // Repository-relative paths and their immutable Git blob hashes.
    fixtures: BTreeMap<String, String>,
    contract: String,
    pin: String,
}

fn git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, EngineError> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(held("missing prerequisite"));
    }
    Ok(out.stdout)
}

fn blob(repo: &Path, sha: &CommitSha, file: &str) -> Result<Vec<u8>, EngineError> {
    let path = repo.join(file).canonicalize()?;
    if !path.starts_with(repo.canonicalize()?) {
        return Err(held("invalid evidence path"));
    }
    let data = git(repo, &["cat-file", "blob", &format!("{sha}:{file}")])?;
    if data != std::fs::read(path)? {
        return Err(held("modified prerequisite"));
    }
    Ok(data)
}

impl Proof {
    pub(super) fn verify(
        &self,
        repos: &[HubRepoEntry],
        consumer: &Path,
        base: &CommitSha,
    ) -> Result<(), EngineError> {
        let producer = repos
            .iter()
            .find(|r| r.id == self.producer)
            .ok_or_else(|| held("producer"))?;
        let root = Path::new(&producer.path);
        let branch = format!("refs/heads/{}^{{commit}}", producer.default_base_branch);
        let head = git(root, &["rev-parse", "--verify", &branch])?;
        if String::from_utf8_lossy(&head).trim() != self.sha.as_str()
            || self.version.trim().is_empty()
            || blob(root, &self.sha, &self.contract)?
                .as_slice()
                .trim_ascii()
                != self.version.as_bytes()
            || self.fixtures.is_empty()
        {
            return Err(held("producer revision or contract"));
        }
        for (file, expected) in &self.fixtures {
            blob(root, &self.sha, file)?;
            let hash = git(
                root,
                &["rev-parse", "--verify", &format!("{}:{file}", self.sha)],
            )?;
            if String::from_utf8_lossy(&hash).trim() != expected {
                return Err(held("fixture"));
            }
        }
        let pin: Self = serde_json::from_slice(&blob(consumer, base, &self.pin)?)?;
        if pin != *self {
            return Err(held("consumer pin"));
        }
        Ok(())
    }
}
