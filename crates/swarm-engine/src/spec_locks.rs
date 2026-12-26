//! What each locked spec file must be at a commit: its lock, or a change the owner approved
//! that git still proves.

use std::collections::BTreeMap;
use std::path::Path;

use swarm_core::ids::CommitSha;
use swarm_core::scheduler::RunSnapshot;
use swarm_core::spec::{SpecException, SpecRecord, SpecState, expected_locks};
use swarm_git::tree::{compute_code_tree_oid, hash_spec_files};

use crate::error::EngineError;
use crate::merge::locked_spec_paths;

/// A locked spec with the state every one of its files must have (`None`: absent).
pub(crate) struct SpecLock {
    pub spec: SpecRecord,
    expected: BTreeMap<String, Option<String>>,
}

impl SpecLock {
    fn violations(&self, hashes: &BTreeMap<String, String>) -> Vec<String> {
        self.spec
            .verify_expected_hashes(&self.expected, hashes)
            .err()
            .unwrap_or_default()
    }

    /// The spec with its approved file states in place of the originals, for running its
    /// tests: `None` when the owner approved removing every file.
    pub(crate) fn into_approved(self) -> Option<SpecRecord> {
        let mut spec = self.spec;
        let approved = self.expected.into_iter();
        let hashes: BTreeMap<String, String> = approved
            .filter_map(|(path, oid)| Some((path, oid?)))
            .collect();
        if hashes == spec.locked_hashes {
            return Some(spec);
        }
        spec.test_paths.retain(|path| hashes.contains_key(path));
        spec.locked_hashes = hashes;
        // An exception pins a file state. It grants no authority to weaken
        // the independent suite's observed test-count requirement.
        (!spec.test_paths.is_empty()).then_some(spec)
    }
}

/// Every locked spec of the run as `head` must satisfy it.
pub(crate) async fn spec_locks(repo: &Path, snap: &RunSnapshot, head: &CommitSha) -> Vec<SpecLock> {
    let mut proven = Vec::new();
    for exception in &snap.spec_exceptions {
        match is_proven(repo, exception, head).await {
            Ok(true) => proven.push(exception.clone()),
            Ok(false) => {
                tracing::warn!(card = %exception.card_id, path = %exception.path, "locked-test approval does not match git; ignored");
            }
            Err(err) => {
                tracing::warn!(%err, card = %exception.card_id, path = %exception.path, "cannot verify locked-test approval; ignored");
            }
        }
    }
    snap.specs
        .iter()
        .filter(|s| s.state == SpecState::Locked)
        .map(|spec| SpecLock {
            expected: expected_locks(spec, &snap.run_id, &snap.decisions, &proven),
            spec: spec.clone(),
        })
        .collect()
}

/// The approved commit is part of `head`'s history, has the approved code tree, and holds the
/// file exactly as approved.
async fn is_proven(
    repo: &Path,
    exception: &SpecException,
    head: &CommitSha,
) -> Result<bool, EngineError> {
    let approved_at = &exception.head_sha;
    if !crate::gitx::is_ancestor(repo, approved_at, head).await?
        || compute_code_tree_oid(repo, approved_at.as_str()).await? != exception.code_tree_oid
    {
        return Ok(false);
    }
    let paths = [exception.path.clone()];
    let hashes = hash_spec_files(repo, approved_at.as_str(), &paths).await?;
    let blob = hashes
        .get(&exception.path)
        .map(|oid| oid.as_str().to_owned());
    Ok(blob == exception.approved_oid)
}

/// Blob of each locked spec file present at `head`.
pub(crate) async fn locked_hashes_at(
    repo: &Path,
    snap: &RunSnapshot,
    head: &CommitSha,
) -> Result<BTreeMap<String, String>, EngineError> {
    Ok(
        hash_spec_files(repo, head.as_str(), &locked_spec_paths(snap))
            .await?
            .into_iter()
            .map(|(path, oid)| (path, String::from(oid)))
            .collect(),
    )
}

/// `<spec>: <file> (<what>)` for every file that is not what its lock allows.
pub(crate) fn lock_violations(
    locks: &[SpecLock],
    hashes: &BTreeMap<String, String>,
) -> Vec<String> {
    locks
        .iter()
        .flat_map(|lock| {
            let id = lock.spec.id.clone();
            let broken = lock.violations(hashes).into_iter();
            broken.map(move |file| format!("{id}: {file}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    use serde_json::json;
    use swarm_core::gates::DecisionCard;
    use swarm_core::ids::{CommitSha, RunId};
    use swarm_core::scheduler::RunSnapshot;
    use swarm_core::types::{BudgetConfig, ModelFamily, Rigour};
    use swarm_git::tree::{compute_code_tree_oid, rev_parse};

    use super::{lock_violations, locked_hashes_at, spec_locks};

    type Res<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    type Forge = fn(&mut RunSnapshot, &CommitSha) -> Res;

    fn git(repo: &Path, args: &[&str]) -> Res {
        let id = ["-c", "user.name=T", "-c", "user.email=t@example.com"];
        let out = Command::new("git")
            .args(id)
            .args(args)
            .current_dir(repo)
            .output()?;
        if out.status.success() {
            return Ok(());
        }
        Err(String::from_utf8_lossy(&out.stderr).into())
    }

    /// Commits `files` (`None` deletes one) and returns the commit.
    async fn commit(repo: &Path, files: &[(&str, Option<&str>)]) -> Res<CommitSha> {
        for (path, body) in files {
            match body {
                Some(body) => std::fs::write(repo.join(path), body)?,
                None => std::fs::remove_file(repo.join(path))?,
            }
        }
        git(repo, &["add", "-A"])?;
        git(repo, &["commit", "-qm", "c", "--allow-empty"])?;
        Ok(rev_parse(repo, "HEAD").await?)
    }

    fn blob(repo: &Path, head: &CommitSha, path: &str) -> Res<String> {
        let spec = format!("{head}:{path}");
        let out = Command::new("git")
            .args(["rev-parse", &spec])
            .current_dir(repo)
            .output()?;
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    }

    /// `edited.sh` and `gone.sh` locked at `base`; the owner approved both changes at `drift`.
    async fn approved(repo: &Path, base: &CommitSha, drift: &CommitSha) -> Res<RunSnapshot> {
        let tree = compute_code_tree_oid(repo, drift.as_str()).await?;
        let run = RunId::parse("run")?;
        let mut snap = RunSnapshot::new(
            swarm_core::ids::RepoId::parse("repo")?,
            run,
            Rigour::Formal,
            base.clone(),
            tree.clone(),
            vec![ModelFamily::Claude],
            Vec::new(),
            BudgetConfig::default(),
        )?;
        snap.specs.push(serde_json::from_value(json!({
            "id": "spec-1", "ticket_id": "t1", "version": 1, "author": "spec-t1",
            "commit_sha": base, "test_paths": ["edited.sh", "gone.sh"], "non_goals": [],
            "locked_hashes": {
                "edited.sh": blob(repo, base, "edited.sh")?,
                "gone.sh": blob(repo, base, "gone.sh")?,
            },
            "state": "locked", "red_test": {
                "compiled":true,"total_tests":19,"failed_tests":1,"non_hollow":true,"detail":"red"
            }, "verdict": null,
        }))?);
        let card: DecisionCard = serde_json::from_value(json!({
            "id": "dc-1", "run_id": "run", "kind": "gate_override",
            "gate_id": "locked_spec_tests", "code_tree_oid": tree, "title": "", "body": "",
            "options": [], "status": "approved", "resolution_choice": null,
            "resolution_note": null,
        }))?;
        snap.decisions.push(card);
        let edited = blob(repo, drift, "edited.sh")?;
        for (path, oid) in [("edited.sh", Some(edited)), ("gone.sh", None)] {
            snap.spec_exceptions.push(serde_json::from_value(json!({
                "run_id": "run", "card_id": "dc-1", "spec_id": "spec-1", "path": path,
                "head_sha": drift, "code_tree_oid": tree, "approved_oid": oid,
            }))?);
        }
        snap.decisions[0].body = snap
            .spec_exceptions
            .iter()
            .map(swarm_core::spec::SpecException::approval_line)
            .collect::<Vec<_>>()
            .join("\n");
        Ok(snap)
    }

    async fn broken(repo: &Path, snap: &RunSnapshot, head: &CommitSha) -> Res<Vec<String>> {
        let locks = spec_locks(repo, snap, head).await;
        Ok(lock_violations(
            &locks,
            &locked_hashes_at(repo, snap, head).await?,
        ))
    }

    #[tokio::test]
    async fn only_the_exact_approved_change_passes_and_only_while_git_proves_it() -> Res {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path();
        git(repo, &["init", "-q", "-b", "main"])?;
        git(repo, &["config", "core.autocrlf", "false"])?;
        let start = [("edited.sh", Some("one\n")), ("gone.sh", Some("two\n"))];
        let base = commit(repo, &start).await?;
        let drift = commit(repo, &[("edited.sh", Some("new\n")), ("gone.sh", None)]).await?;
        let snap = approved(repo, &base, &drift).await?;
        let none = Vec::<String>::new();
        assert_eq!(broken(repo, &snap, &drift).await?, none);

        // A repair on top inherits the approved state.
        let repair = commit(repo, &[("src.txt", Some("fix\n"))]).await?;
        assert_eq!(broken(repo, &snap, &repair).await?, none);
        let locks = spec_locks(repo, &snap, &repair).await;
        let run = locks
            .into_iter()
            .next()
            .and_then(super::SpecLock::into_approved);
        let active = run.ok_or("nothing to run")?;
        assert_eq!(active.test_paths, ["edited.sh"]);
        assert_eq!(
            active.red_test.ok_or("missing red evidence")?.total_tests,
            19
        );

        // Any further change does not, not even back to the lock or for a removed file.
        let edits = [
            ("edited.sh", "newer\n"),
            ("edited.sh", "one\n"),
            ("gone.sh", "two\n"),
        ];
        for (path, body) in edits {
            git(repo, &["checkout", "-q", "--detach", repair.as_str()])?;
            let mutated = commit(repo, &[(path, Some(body))]).await?;
            let found = broken(repo, &snap, &mutated).await?;
            assert_eq!(found.len(), 1, "{path} {body:?}: {found:?}");
            assert!(found[0].contains(path), "{found:?}");
        }

        // Unproven approvals leave the original lock in force.
        let forged: [(&str, Forge); 5] = [
            ("another run", |s, _| {
                for e in &mut s.spec_exceptions {
                    e.run_id = RunId::parse("other")?;
                }
                Ok(())
            }),
            ("bytes that commit does not hold", |s, _| {
                for e in &mut s.spec_exceptions {
                    e.approved_oid = Some("e".repeat(40));
                }
                Ok(())
            }),
            ("a commit with another tree", |s, base| {
                for e in &mut s.spec_exceptions {
                    e.head_sha = base.clone();
                }
                Ok(())
            }),
            ("a commit git does not have", |s, _| {
                for e in &mut s.spec_exceptions {
                    e.head_sha = CommitSha::parse(&"f".repeat(40))?;
                }
                Ok(())
            }),
            ("a rejected card", |s, _| {
                s.decisions[0].status = swarm_core::gates::DecisionStatus::Rejected;
                Ok(())
            }),
        ];
        for (why, forge) in forged {
            let mut bad = snap.clone();
            forge(&mut bad, &base)?;
            assert_eq!(broken(repo, &bad, &repair).await?.len(), 2, "{why}");
        }

        // A pin rewritten to match a later change is not what the owner approved.
        git(repo, &["checkout", "-q", "--detach", repair.as_str()])?;
        let mutated = commit(repo, &[("edited.sh", Some("newer\n"))]).await?;
        let mut rewritten = snap.clone();
        rewritten.spec_exceptions[0].approved_oid = Some(blob(repo, &mutated, "edited.sh")?);
        assert_eq!(broken(repo, &rewritten, &mutated).await?.len(), 1);

        // The approval does not follow the bytes to a branch it was not given on.
        git(repo, &["checkout", "-q", "--detach", base.as_str()])?;
        let other = [("edited.sh", Some("new\n")), ("gone.sh", None)];
        let elsewhere = commit(repo, &other).await?;
        git(
            repo,
            &["commit", "-q", "--amend", "--allow-empty", "-m", "other"],
        )?;
        let elsewhere_amended = rev_parse(repo, "HEAD").await?;
        assert_ne!(elsewhere, elsewhere_amended);
        assert_eq!(broken(repo, &snap, &elsewhere_amended).await?.len(), 2);
        Ok(())
    }
}
