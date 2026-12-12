use std::path::{Path, PathBuf};
use std::process::Command;

use chrono::Utc;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::check_jobs::{CheckJobClaim, CheckJobError, CheckJobGuard};
use crate::adapters::git;
use crate::adapters::jigs::{
    CheckStatus, CheckSuiteReport, OwnershipFence, run_check_suite_with_fence_and_mode,
};
use crate::core::check_mode::CheckMode;
use crate::core::checks::normalize_rel_path;
use crate::core::completion::{ProofDetail, ProofKind, ProofRecord};
use crate::core::error::CoreError;
use crate::core::pdd::PddSpec;
use crate::core::policy::{authorize_add_owned_paths, validate_owned_paths};
use crate::core::types::{MemberName, RoleId};

impl From<CheckJobError> for BrokerError {
    fn from(err: CheckJobError) -> Self {
        match err {
            CheckJobError::InvalidConfig(msg) => Self::Core(CoreError::InvalidConfig(msg)),
            CheckJobError::Other(msg) => Self::CheckJob(msg),
        }
    }
}

pub(crate) struct CheckPlan {
    pub(crate) effective_member: MemberName,
    target_dir: PathBuf,
    owned_paths: Vec<String>,
    stored_base_sha: Option<String>,
    eff_base: Option<String>,
    specs: Vec<PddSpec>,
    commit: Option<String>,
    cache_key: Option<String>,
    pub(crate) join_key: Option<String>,
    head: Option<String>,
    credited: CheckMode,
    on_repo_root: bool,
    run_jigs: bool,
    mode: CheckMode,
    force: bool,
}

impl SwarmBroker {
    /// Lets a live member change more files: adds `paths` to its `owned_paths` and posts one
    /// line saying so, in one transaction. Adding only: narrowing or removing a fence would leave
    /// earlier check passes standing for files the member no longer owns. The fence reads the
    /// stored paths on every `run_check`, so the change applies at once, even mid-turn.
    pub fn add_owned_paths(
        &self,
        actor: &MemberName,
        target_name: &str,
        paths: Vec<String>,
    ) -> Result<Vec<String>, BrokerError> {
        let name = MemberName::parse_any(target_name)?;
        validate_owned_paths(&paths)?;
        let (post, owned) = {
            let guard = self.lock_store()?;
            guard.atomically(|store| {
                let mut target = store
                    .get_member(&name)?
                    .ok_or_else(|| CoreError::MemberNotFound { name: name.clone() })?;
                authorize_add_owned_paths(actor, &target)?;
                if target.owned_paths.is_empty() {
                    return Err(BrokerError::from(CoreError::InvalidConfig(format!(
                        "@{name} has no owned_paths, so it may already change any file"
                    ))));
                }
                let mut added = Vec::new();
                for path in paths {
                    // Compared and stored as the fence reads them, so `./a` is not a second `a`.
                    let path = normalize_rel_path(&path);
                    let owned = &mut target.owned_paths;
                    if !owned.iter().any(|p| normalize_rel_path(p) == path) {
                        owned.push(path.clone());
                        added.push(path);
                    }
                }
                if added.is_empty() {
                    return Ok((None, target.owned_paths));
                }
                store.update_member(&target)?;
                let line = format!("@{name} may now also change: {}", added.join(", "));
                let channel = target.channels.first().map(|c| c.as_str().to_owned());
                let post = Self::append_post_locked(store, actor, channel.as_deref(), &line)?;
                Ok((Some(post), target.owned_paths))
            })?
        };
        if let Some(post) = &post {
            self.announce_post(post);
        }
        Ok(owned)
    }

    pub fn run_checks(
        &self,
        actor: &MemberName,
        base_sha: Option<&str>,
        run_jigs: bool,
        target_member: Option<&MemberName>,
    ) -> Result<CheckSuiteReport, BrokerError> {
        self.run_checks_with_mode(actor, base_sha, run_jigs, target_member, CheckMode::Full)
    }

    pub fn run_checks_with_mode(
        &self,
        actor: &MemberName,
        base_sha: Option<&str>,
        run_jigs: bool,
        target_member: Option<&MemberName>,
        mode: CheckMode,
    ) -> Result<CheckSuiteReport, BrokerError> {
        self.run_checks_with_options(actor, base_sha, run_jigs, target_member, mode, false)
    }

    /// Runs static checks + jigs in `fast` or `full` mode.
    ///
    /// When `mode == CheckMode::Full` and `force == false`, a clean git worktree whose current
    /// `HEAD` commit already passed `full` checks in this run (with identical `run_jigs`, base SHA,
    /// owned paths, and locked PDD specs) returns the cached passing report immediately instead of
    /// re-running the entire test suite redundantly.
    ///
    /// Clean-commit (`!force`) checks also coordinate through [`Self::check_jobs`] so synchronous
    /// callers (such as `record_signoff` -> `check_builder_commit`) join an in-flight MCP
    /// `run_check` on the same commit and vice versa.
    pub fn run_checks_with_options(
        &self,
        actor: &MemberName,
        base_sha: Option<&str>,
        run_jigs: bool,
        target_member: Option<&MemberName>,
        mode: CheckMode,
        force: bool,
    ) -> Result<CheckSuiteReport, BrokerError> {
        let plan =
            self.prepare_check_plan(actor, base_sha, run_jigs, target_member, mode, force)?;

        if let Some(cached) = self.try_cached_full_pass(actor, &plan) {
            return Ok(cached);
        }

        let Some(join_key) = plan.join_key.as_deref() else {
            return self.execute_check_plan_inner(actor, &plan, None);
        };

        match self
            .check_jobs()
            .join_or_start(actor, plan.effective_member.clone(), Some(join_key))
            .map_err(BrokerError::LockPoisoned)?
        {
            CheckJobClaim::Joined { waiter, .. } => {
                waiter.wait_blocking().map_err(BrokerError::from)
            }
            CheckJobClaim::Started { guard, .. } => {
                self.execute_check_plan_with_guard(actor, &plan, guard)
            }
        }
    }

    /// Validates caller permissions, resolves the check target and clean-commit metadata once,
    /// and computes the canonical deduplication `join_key` (or `None` when `force` or dirty tree).
    pub(crate) fn prepare_check_plan(
        &self,
        actor: &MemberName,
        base_sha: Option<&str>,
        run_jigs: bool,
        target_member: Option<&MemberName>,
        mode: CheckMode,
        force: bool,
    ) -> Result<CheckPlan, BrokerError> {
        self.resolve_check_plan(actor, base_sha, run_jigs, target_member, mode, force)
    }

    /// Returns a cached clean-commit full-check pass for `plan` when eligible (`mode == Full`,
    /// `!force`), recording proof attribution for `actor`.
    pub(crate) fn try_cached_full_pass(
        &self,
        actor: &MemberName,
        plan: &CheckPlan,
    ) -> Option<CheckSuiteReport> {
        if !plan.mode.is_full() || plan.force {
            return None;
        }
        let cached = plan
            .cache_key
            .as_deref()
            .and_then(|k| self.cached_full_pass(k))?;
        self.record_cached_check_outcome_if_changed(
            actor,
            true,
            plan.head.as_deref(),
            plan.credited,
            true,
            plan.on_repo_root,
        );
        Some(cached)
    }

    /// Executes a previously prepared [`CheckPlan`] under an owned [`CheckJobGuard`], re-checking
    /// the clean-commit SQLite cache after claiming `Started`, crediting both `actor` and any
    /// joined callers via [`Self::record_joined_check_outcome`], and finalizing `guard`.
    pub(crate) fn execute_check_plan_with_guard(
        &self,
        actor: &MemberName,
        plan: &CheckPlan,
        guard: CheckJobGuard,
    ) -> Result<CheckSuiteReport, BrokerError> {
        self.execute_check_plan_inner(actor, plan, Some(guard))
    }

    fn complete_from_cached_full_pass(
        &self,
        actor: &MemberName,
        plan: &CheckPlan,
        guard: &mut Option<CheckJobGuard>,
    ) -> Option<CheckSuiteReport> {
        if guard.is_none() || !plan.mode.is_full() || plan.force {
            return None;
        }
        let cached = plan
            .cache_key
            .as_deref()
            .and_then(|k| self.cached_full_pass(k))?;
        let joined_actors = guard
            .as_mut()
            .map(CheckJobGuard::finish_in_flight)
            .unwrap_or_default();
        self.record_cached_check_outcome_if_changed(
            actor,
            true,
            plan.head.as_deref(),
            plan.credited,
            true,
            plan.on_repo_root,
        );
        for joined in &joined_actors {
            self.record_joined_check_outcome(
                joined,
                true,
                plan.head.as_deref(),
                plan.credited,
                true,
                plan.on_repo_root,
            );
        }
        if let Some(g) = guard.take() {
            g.complete(Ok(cached.clone()));
        }
        Some(cached)
    }

    fn execute_check_plan_inner(
        &self,
        actor: &MemberName,
        plan: &CheckPlan,
        mut guard: Option<CheckJobGuard>,
    ) -> Result<CheckSuiteReport, BrokerError> {
        // After claiming `Started`, re-check the clean-commit SQLite cache to avoid a TOCTOU
        // redundant run if another check populated the cache just before `join_or_start`.
        if let Some(cached) = self.complete_from_cached_full_pass(actor, plan, &mut guard) {
            return Ok(cached);
        }

        let report = run_check_suite_with_fence_and_mode(
            &plan.target_dir,
            self.project_config(),
            self.packs(),
            plan.eff_base.as_deref(),
            &plan.specs,
            plan.run_jigs,
            OwnershipFence {
                owned_paths: &plan.owned_paths,
                base_sha: plan.stored_base_sha.as_deref(),
            },
            plan.mode,
        );
        let head_after = self.check_head(&plan.target_dir);
        if head_after != plan.head {
            // HEAD moved under the check, so the result is of neither commit: record nothing,
            // and say so, or the caller would wait on a pass that never counts.
            let short = |sha: &Option<String>| {
                let sha = sha.as_deref().unwrap_or("?");
                sha.get(..8).unwrap_or(sha).to_owned()
            };
            let msg = format!(
                "the commit in {} changed from {} to {} while the check ran, so its result was not recorded; run the check again once nothing is committing there",
                plan.target_dir.display(),
                short(&plan.head),
                short(&head_after)
            );
            if let Some(g) = guard {
                g.complete(Err(CheckJobError::InvalidConfig(msg.clone())));
            }
            return Err(CoreError::InvalidConfig(msg).into());
        }
        let passed = report.status == CheckStatus::Pass;
        let still_clean =
            plan.commit.is_some() && self.clean_commit(&plan.target_dir) == plan.commit;
        // Persist the clean-commit SQLite cache BEFORE clearing `in_flight` so any caller
        // arriving right after `finish_in_flight()` immediately observes the cached pass
        // instead of claiming `Started` on a cache miss and spawning a duplicate build.
        if passed
            && plan.mode.is_full()
            && still_clean
            && let Some(key) = &plan.cache_key
            && let Ok(encoded) = serde_json::to_string(&report)
            && let Ok(store_guard) = self.lock_store()
        {
            let _ = store_guard.set_meta(key, &encoded);
        }
        let joined_actors = guard
            .as_mut()
            .map(CheckJobGuard::finish_in_flight)
            .unwrap_or_default();
        self.record_check_outcome(
            actor,
            passed,
            plan.head.as_deref(),
            plan.credited,
            still_clean,
            plan.on_repo_root,
        );
        for joined in &joined_actors {
            self.record_joined_check_outcome(
                joined,
                passed,
                plan.head.as_deref(),
                plan.credited,
                still_clean,
                plan.on_repo_root,
            );
        }
        if let Some(g) = guard {
            g.complete(Ok(report.clone()));
        }
        Ok(report)
    }

    /// Verifies that `actor` is allowed to inspect or wait on a check job targeting
    /// `effective_member`.
    pub(crate) fn authorize_check_member(
        &self,
        actor: &MemberName,
        effective_member: &MemberName,
    ) -> Result<(), BrokerError> {
        self.refuse_scout(
            actor,
            "run_check",
            "a scout is read-only and cannot run or record checks; report what you found with write_notes",
        )?;
        let guard = self.lock_store()?;
        authorize_cross_member_check(&guard, actor, effective_member)
    }

    /// Records `FullCheck` proof attribution for a caller that joined an in-flight check job,
    /// reusing the job's already-verified cleanliness and repository-root flags.
    fn record_joined_check_outcome(
        &self,
        actor: &MemberName,
        passed: bool,
        head: Option<&str>,
        credited: CheckMode,
        still_clean: bool,
        on_repo_root: bool,
    ) {
        self.record_cached_check_outcome_if_changed(
            actor,
            passed,
            head,
            credited,
            still_clean,
            on_repo_root,
        );
    }

    fn resolve_check_plan(
        &self,
        actor: &MemberName,
        base_sha: Option<&str>,
        run_jigs: bool,
        target_member: Option<&MemberName>,
        mode: CheckMode,
        force: bool,
    ) -> Result<CheckPlan, BrokerError> {
        // A passing check counts toward the completion gate; a scout is not an independent checker.
        self.refuse_scout(
            actor,
            "run_check",
            "a scout is read-only and cannot run or record checks; report what you found with write_notes",
        )?;
        let effective_member = target_member.unwrap_or(actor).clone();
        let specs = specs_for_member(self.list_pdd_specs()?, &effective_member);
        let (target_dir, owned_paths, stored_base_sha) =
            self.resolve_check_target(actor, &effective_member)?;
        // A builder that rebased onto the root (as the merge queue asks after a conflict) carries
        // other tickets' merged commits. Its own work starts where its branch leaves the root's
        // history, not where it was first forked.
        // ponytail: this fence is early feedback and can be fooled by a crafted history; the
        // merge queue checks what a merge would really change before it merges.
        let stored_base_sha = self
            .fork_point(&target_dir, stored_base_sha.as_deref())
            .or(stored_base_sha);
        let fallback_base = (!owned_paths.is_empty())
            .then_some(stored_base_sha.as_deref())
            .flatten();
        let eff_base = base_sha.or(fallback_base).map(ToOwned::to_owned);

        // A result is credited to a commit (cached, and counted by the gate whatever workspace
        // ran it) only when the tree was exactly that commit from the check's start to its end.
        let commit = self.clean_commit(&target_dir);
        let cache_key = commit.as_deref().map(|commit| {
            full_check_cache_key(
                commit,
                run_jigs,
                eff_base.as_deref(),
                fallback_base,
                &owned_paths,
                &specs,
            )
        });
        let join_key = if force {
            None
        } else if let (Some(_), Some(key)) = (&commit, &cache_key) {
            Some(serde_json::to_string(&(&target_dir, mode.as_str(), key))?)
        } else {
            None
        };
        let head = commit.clone().or_else(|| self.check_head(&target_dir));
        // A check that skipped the project's own checks is not a full check for the gate,
        // whatever mode it was asked for.
        let credited = if run_jigs { mode } else { CheckMode::Fast };
        let on_repo_root = target_dir == self.repo_root();

        Ok(CheckPlan {
            effective_member,
            target_dir,
            owned_paths,
            stored_base_sha,
            eff_base,
            specs,
            commit,
            cache_key,
            join_key,
            head,
            credited,
            on_repo_root,
            run_jigs,
            mode,
            force,
        })
    }

    /// Appends a `FullCheck` proof record unless the latest `FullCheck` record for `head` in the
    /// ledger already matches `(actor, head, passed, mode, clean_commit, on_repo_root)`.
    ///
    /// Checking the *latest* record preserves latest-wins gate semantics so an intervening failure
    /// or a change in `clean_commit` / `on_repo_root` is never hidden behind an earlier pass.
    fn record_cached_check_outcome_if_changed(
        &self,
        actor: &MemberName,
        passed: bool,
        head: Option<&str>,
        mode: CheckMode,
        clean_commit: bool,
        on_repo_root: bool,
    ) {
        let runner_role = self.member_role(actor).unwrap_or(RoleId::Coordinator);
        let desired_detail = ProofDetail::FullCheck {
            mode,
            clean_commit,
            on_repo_root,
        };
        let _ = self.update_verification_ledger(|ledger| {
            let latest_for_commit = ledger
                .proofs
                .iter()
                .rev()
                .find(|r| r.kind == ProofKind::FullCheck && r.commit_sha.as_deref() == head);
            if latest_for_commit.is_some_and(|r| {
                r.runner == *actor && r.passed == passed && r.detail == desired_detail
            }) {
                return;
            }
            let summary = match (mode, passed) {
                (CheckMode::Full, true) => "Full check passed",
                (CheckMode::Full, false) => "Full check failed",
                (CheckMode::Fast, true) => "Fast check passed",
                (CheckMode::Fast, false) => "Fast check failed",
            }
            .to_owned();
            ledger.record(ProofRecord {
                kind: ProofKind::FullCheck,
                commit_sha: head.map(ToOwned::to_owned),
                runner: actor.clone(),
                runner_role,
                passed,
                summary,
                recorded_at_utc: Utc::now().to_rfc3339(),
                detail: desired_detail,
            });
        });
    }

    /// Where a worker's own worktree leaves the root's history: the newest commit both hold.
    /// Never earlier than `stored`, so a root that sits on an older branch for a moment does not
    /// put commits from before the run into the worker's diff.
    fn fork_point(&self, dir: &Path, stored: Option<&str>) -> Option<String> {
        if dir == self.repo_root() {
            return None;
        }
        let root_head = git::head_sha(self.repo_root()).ok()?;
        let fork = git::merge_base(dir, "HEAD", &root_head)?;
        stored
            .is_none_or(|s| git::is_ancestor(dir, s, &fork))
            .then_some(fork)
    }

    /// HEAD of the checked directory, else of the repo root (a directory that is not a worktree).
    fn check_head(&self, dir: &Path) -> Option<String> {
        git::head_sha(dir)
            .or_else(|_| git::head_sha(self.repo_root()))
            .ok()
    }

    /// The commit `dir` is at when its tree is exactly that commit: nothing uncommitted outside
    /// `.swarm`, and, in a worker's own worktree, no check override under `.swarm/jigs` that is
    /// not committed (`git status` hides those when `.swarm` is ignored). Overrides in the repo
    /// root are the owner's own and are trusted.
    /// ponytail: this catches work left uncommitted by mistake, not a worker hiding files on
    /// purpose (a symlinked `.swarm`, `git update-index --assume-unchanged`, a shim in an ignored
    /// `node_modules/.bin`). A worker has a shell, so its own worktree cannot be made to vouch
    /// for it; the independent reviewer reading the diff is that defence. Check a clean export
    /// of the commit in a directory the worker cannot write if that ever has to hold.
    fn clean_commit(&self, dir: &Path) -> Option<String> {
        let clean = git::is_git_repo(dir)
            && is_clean_ignoring_swarm(dir)
            && (dir == self.repo_root() || !git::has_uncommitted_under(dir, JIG_OVERRIDES));
        clean.then(|| git::head_sha(dir).ok()).flatten()
    }

    fn cached_full_pass(&self, cache_key: &str) -> Option<CheckSuiteReport> {
        let raw = self.lock_store().ok()?.get_meta(cache_key).ok()??;
        let report: CheckSuiteReport = serde_json::from_str(&raw).ok()?;
        (report.status == CheckStatus::Pass).then_some(report)
    }

    fn resolve_check_target(
        &self,
        actor: &MemberName,
        effective_member: &MemberName,
    ) -> Result<(PathBuf, Vec<String>, Option<String>), BrokerError> {
        let guard = self.lock_store()?;
        authorize_cross_member_check(&guard, actor, effective_member)?;
        let member_rec =
            guard
                .get_member(effective_member)?
                .ok_or_else(|| CoreError::MemberNotFound {
                    name: effective_member.clone(),
                })?;
        let worker_base = guard.get_meta(&format!("base_sha:{}", effective_member.as_str()))?;
        let run_base = guard.get_meta("base_sha")?;
        let target = PathBuf::from(&member_rec.workspace_path);
        let target = if target.is_dir() {
            target
        } else {
            self.repo_root().to_path_buf()
        };
        Ok((target, member_rec.owned_paths, worker_base.or(run_base)))
    }
}

fn authorize_cross_member_check(
    store: &crate::adapters::store::BoardStore,
    actor: &MemberName,
    effective_member: &MemberName,
) -> Result<(), BrokerError> {
    if effective_member == actor {
        return Ok(());
    }
    let actor_rec = store
        .get_member(actor)?
        .ok_or_else(|| CoreError::MemberNotFound {
            name: actor.clone(),
        })?;
    if !matches!(
        actor_rec.role,
        RoleId::Coordinator
            | RoleId::Reviewer
            | RoleId::FormalVerifier
            | RoleId::Qa
            | RoleId::VisualCritic
    ) {
        return Err(BrokerError::Core(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action: "run_check",
            reason: format!(
                "role '{}' cannot run checks targeting another member '@{}'",
                actor_rec.role.as_str(),
                effective_member
            ),
        }));
    }
    Ok(())
}

/// Where a workspace may override a jig's check script.
pub(super) const JIG_OVERRIDES: &str = ".swarm/jigs";

/// `fence_base` is the base the `owned_paths` fence diffs against, when there is a fence.
fn full_check_cache_key(
    commit: &str,
    run_jigs: bool,
    base_sha: Option<&str>,
    fence_base: Option<&str>,
    owned_paths: &[String],
    specs: &[PddSpec],
) -> String {
    let specs_sig: String = specs
        .iter()
        .map(|s| {
            let locked = s.locked_commit.as_deref().unwrap_or("");
            format!("{}:{locked}:{}", s.spec_id, s.locked_paths.join(","))
        })
        .collect::<Vec<_>>()
        .join("|");
    format!(
        "full_check_cache:{commit}:{run_jigs}:{}:{}:{}:{specs_sig}",
        base_sha.unwrap_or(""),
        fence_base.unwrap_or(""),
        owned_paths.join(","),
    )
}

fn is_clean_ignoring_swarm(target_dir: &Path) -> bool {
    let Ok(out) = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .current_dir(target_dir)
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    String::from_utf8_lossy(&out.stdout).lines().all(|line| {
        let path = line.get(3..).unwrap_or("").trim();
        path.is_empty() || path == ".swarm" || path.starts_with(".swarm/")
    })
}

/// A builder's check holds only the specs assigned to it (or to nobody): another ticket's locked
/// spec is not on that builder's branch, so checking it there always reports it changed.
/// A member no spec is assigned to (the coordinator at the root) keeps every spec.
fn specs_for_member(specs: Vec<PddSpec>, member: &MemberName) -> Vec<PddSpec> {
    if !specs.iter().any(|s| s.assigned_builders.contains(member)) {
        return specs;
    }
    specs
        .into_iter()
        .filter(|s| s.assigned_builders.is_empty() || s.assigned_builders.contains(member))
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::{full_check_cache_key, specs_for_member};
    use crate::core::pdd::PddSpec;
    use crate::core::types::{MemberName, ProofTier};

    #[test]
    fn a_builder_is_checked_only_against_its_own_and_unassigned_specs() {
        let who = |n: &str| MemberName::parse_worker(n).unwrap();
        let spec = |id: &str, builders: &[&str]| {
            let mut s = PddSpec::new(
                id.into(),
                ProofTier::Standard,
                who("spec-a"),
                vec![],
                vec![format!("tests/{id}.rs")],
            );
            s.assigned_builders = builders.iter().map(|b| who(b)).collect();
            s
        };
        let specs = || {
            vec![
                spec("t1", &["builder-t1"]),
                spec("t2", &["builder-t2"]),
                spec("shared", &[]),
            ]
        };
        let ids = |v: Vec<PddSpec>| v.into_iter().map(|s| s.spec_id).collect::<Vec<_>>();

        assert_eq!(
            ids(specs_for_member(specs(), &who("builder-t1"))),
            ["t1", "shared"]
        );
        assert_eq!(
            ids(specs_for_member(specs(), &who("builder-t2"))),
            ["t2", "shared"]
        );
        assert_eq!(
            ids(specs_for_member(specs(), &MemberName::coordinator())),
            ["t1", "t2", "shared"]
        );
    }

    #[test]
    fn a_saved_pass_is_not_shared_across_fences_with_different_bases() {
        let owned = vec!["a.txt".to_owned()];
        let key =
            |fence_base| full_check_cache_key("c1", true, Some("c0"), fence_base, &owned, &[]);
        assert_ne!(key(Some("c0")), key(Some("c1")));
        assert_eq!(key(Some("c0")), key(Some("c0")));
    }
}
