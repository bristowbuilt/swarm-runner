use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::check_jobs::{CheckJobClaim, CheckJobError, CheckJobGuard};
use crate::adapters::config::{ProjectConfig, load_or_detect_project_config};
use crate::adapters::git;
use crate::adapters::jigs::{
    CHECK_TIMED_OUT_EXIT, CheckStatus, CheckSuiteReport, JigExecutionPlan, JigStepReport,
    OwnershipFence, StaticCheckPhase, check_timeout, finalize_check_suite_report,
    prepare_jig_execution_plan, run_planned_jigs, run_shell_within_limit, run_static_check_phase,
};
use crate::core::check_cache::{
    cached_jig_base_compatible, can_read_jig_cache, can_write_jig_cache, jig_cache_key,
    should_short_circuit_jigs, spec_test_command_signature,
};
use crate::core::check_mode::{CheckMode, is_docs_only_diff, is_host_cache_permission_error};
use crate::core::checks::{BlastRadiusFootprint, normalize_rel_path};
use crate::core::completion::{
    ProofDetail, ProofKind, ProofRecord, SpecCommandOutcome, classify_command_outcome,
};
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

/// Cached passing jig steps for one `(tree_sha, mode, selected_jigs_sig)` entry, tagged with the
/// effective `--base <sha>` it was produced against so diff-scoped jigs (`openapi`,
/// `sql-migrations`, etc.) never falsely reuse a baseless or mismatched-base pass.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedJigEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    produced_base: Option<String>,
    jig_steps: Vec<JigStepReport>,
}

/// Cap distinct `produced_base` records stored per `(tree_sha, mode, selected_jigs_sig)` cache key.
const MAX_CACHED_BASES_PER_TREE: usize = 8;

enum JigPhasePlan {
    SkipNoJigs,
    ShortCircuited,
    Execute(JigExecutionPlan),
}

type PlannedJigTuple = (
    JigPhasePlan,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

#[derive(Clone, Copy)]
struct JigPlanInput<'a> {
    target_dir: &'a Path,
    project_config: &'a ProjectConfig,
    mode: CheckMode,
    force: bool,
    static_phase: &'a StaticCheckPhase,
    stored_base_sha: Option<&'a str>,
    eff_base: Option<&'a str>,
    fallback_base: Option<&'a str>,
    commit: Option<&'a str>,
    owned_paths: &'a [String],
    specs: &'a [PddSpec],
}

pub(crate) struct CheckPlan {
    pub(crate) effective_member: MemberName,
    target_dir: PathBuf,
    project_config: ProjectConfig,
    eff_base: Option<String>,
    effective_jig_base: Option<String>,
    commit: Option<String>,
    tree_sha: Option<String>,
    jig_cache_key: Option<String>,
    pub(crate) join_key: Option<String>,
    head: Option<String>,
    credited: CheckMode,
    on_repo_root: bool,
    mode: CheckMode,
    force: bool,
    static_phase: StaticCheckPhase,
    jig_phase: JigPhasePlan,
}

/// Prepared targeted locked-spec check plan for bounded-wait builder iteration via
/// [`CheckJobRegistry`](crate::adapters::check_jobs::CheckJobRegistry).
pub(crate) struct SpecCheckPlan {
    pub(crate) effective_member: MemberName,
    target_dir: PathBuf,
    spec: PddSpec,
    pub(crate) join_key: Option<String>,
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

    /// Runs live native static checks, ownership fences, and locked-spec verification (<50ms),
    /// short-circuiting slow jigs whenever static or locked-spec checks fail.
    ///
    /// When `plan.credited.is_full()` (`mode == Full && run_jigs == true`), the git tree is clean,
    /// and `force == false`, passing jig executions are cached strictly on
    /// `(tree_sha, mode, selected_jigs_sig)` with `--base` compatibility, so identical trees
    /// across `swarm.own` and fast-forward merges reuse verified jig passes while static/fence/spec
    /// gates always run live.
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

        if let Some(resolved) = self.try_cached_full_pass(actor, &plan)? {
            return Ok(resolved);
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

    /// Validates caller permissions, runs live static/fence/locked-spec checks (<50ms), prepares
    /// the resolved jig plan + script-content signature, and computes cache and dedup keys.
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

    /// Fast-resolves a prepared [`CheckPlan`] without spawning jigs when:
    /// 1. Live static or locked-spec checks already failed (fail-fast short-circuit),
    /// 2. `run_jigs == false` (no jigs requested), or
    /// 3. A compatible passing jig execution is cached for `(tree_sha, mode, selected_jigs_sig)`.
    ///
    /// Live static/fence/locked-spec results from `plan.static_phase` are always preserved, and
    /// proof attribution is recorded for `actor`.
    pub(crate) fn try_cached_full_pass(
        &self,
        actor: &MemberName,
        plan: &CheckPlan,
    ) -> Result<Option<CheckSuiteReport>, BrokerError> {
        if !matches!(plan.jig_phase, JigPhasePlan::Execute(_)) {
            self.ensure_head_unchanged(plan)?;
            let report =
                finalize_check_suite_report(plan.static_phase.clone(), plan.mode, Vec::new());
            let passed = report.status == CheckStatus::Pass;
            let still_clean =
                plan.commit.is_some() && self.clean_commit(&plan.target_dir) == plan.commit;
            self.record_check_outcome(
                actor,
                passed,
                plan.head.as_deref(),
                plan.credited,
                still_clean,
                plan.on_repo_root,
            );
            return Ok(Some(report));
        }

        if !can_read_jig_cache(plan.credited, plan.tree_sha.is_some(), plan.force) {
            return Ok(None);
        }
        let Some(cached_jigs) = plan
            .jig_cache_key
            .as_deref()
            .and_then(|key| self.cached_jig_steps(key, plan.effective_jig_base.as_deref()))
        else {
            return Ok(None);
        };
        self.ensure_head_unchanged(plan)?;
        let report = finalize_check_suite_report(plan.static_phase.clone(), plan.mode, cached_jigs);
        let passed = report.status == CheckStatus::Pass;
        self.record_cached_check_outcome_if_changed(
            actor,
            passed,
            plan.head.as_deref(),
            plan.credited,
            true,
            plan.on_repo_root,
        );
        Ok(Some(report))
    }

    /// Executes a previously prepared [`CheckPlan`] under an owned [`CheckJobGuard`], re-checking
    /// the clean-tree jig cache after claiming `Started`, crediting both `actor` and any joined
    /// callers via [`Self::record_joined_check_outcome`], and finalizing `guard`.
    pub(crate) fn execute_check_plan_with_guard(
        &self,
        actor: &MemberName,
        plan: &CheckPlan,
        guard: CheckJobGuard,
    ) -> Result<CheckSuiteReport, BrokerError> {
        self.execute_check_plan_inner(actor, plan, Some(guard))
    }

    /// Validates caller permissions and target locked PDD spec, resolves the target member's
    /// workspace (working on both dirty and clean worktrees), and computes a spec-scoped
    /// dedup `join_key` on clean commits strictly isolated from full/fast check join keys.
    pub(crate) fn prepare_spec_check_plan(
        &self,
        actor: &MemberName,
        spec_id: &str,
        target_member: Option<&MemberName>,
        force: bool,
    ) -> Result<SpecCheckPlan, BrokerError> {
        self.refuse_scout(
            actor,
            "run_check",
            "a scout is read-only and cannot run or record checks; report what you found with write_notes",
        )?;
        let effective_member = target_member.unwrap_or(actor).clone();
        let (target_dir, spec) = {
            let guard = self.lock_store()?;
            authorize_cross_member_check(&guard, actor, &effective_member)?;
            let member_rec =
                guard
                    .get_member(&effective_member)?
                    .ok_or_else(|| CoreError::MemberNotFound {
                        name: effective_member.clone(),
                    })?;
            let spec = guard
                .get_pdd_spec(spec_id)?
                .ok_or_else(|| CoreError::PddSpecNotFound {
                    spec_id: spec_id.to_owned(),
                })?;
            if !spec.is_locked() {
                return Err(BrokerError::Core(CoreError::InvalidConfig(format!(
                    "PDD spec '{}' must be locked before running targeted spec checks",
                    spec.spec_id
                ))));
            }
            let target = PathBuf::from(&member_rec.workspace_path);
            let target_dir = if target.is_dir() {
                target
            } else {
                self.repo_root().to_path_buf()
            };
            (target_dir, spec)
        };

        let commit = self.clean_commit(&target_dir);
        let join_key = if force {
            None
        } else if let Some(commit_sha) = commit.as_deref() {
            let cmd_sig = spec_test_command_signature(
                spec.build_command.as_deref(),
                spec.test_command.as_deref(),
            );
            Some(serde_json::to_string(&(
                "spec_check",
                &target_dir,
                commit_sha,
                &spec.spec_id,
                cmd_sig,
            ))?)
        } else {
            None
        };

        Ok(SpecCheckPlan {
            effective_member,
            target_dir,
            spec,
            join_key,
        })
    }

    /// Executes a locked PDD spec's `build_command` and `test_command` in `plan.target_dir`
    /// under `guard`, returning a structured [`CheckSuiteReport`].
    ///
    /// Security invariant: targeted `run_check{spec_id}` NEVER records any proof in
    /// `VerificationLedger` (`SpecTests`, `ReviewSignOff`, or `FullCheck`) and NEVER reads or
    /// writes the full-check jig cache or the independent verifier `spec_tests` cache.
    pub(crate) fn execute_spec_check_plan_with_guard(
        &self,
        plan: &SpecCheckPlan,
        guard: CheckJobGuard,
    ) {
        let report = run_targeted_spec_commands(
            &plan.spec,
            &plan.target_dir,
            &self.project_config().cache,
            check_timeout(),
        );
        guard.complete(Ok(report));
    }

    fn complete_from_cached_jig_pass(
        &self,
        actor: &MemberName,
        plan: &CheckPlan,
        guard: &mut Option<CheckJobGuard>,
    ) -> Option<CheckSuiteReport> {
        if guard.is_none()
            || !matches!(plan.jig_phase, JigPhasePlan::Execute(_))
            || !can_read_jig_cache(plan.credited, plan.tree_sha.is_some(), plan.force)
        {
            return None;
        }
        let cached_jigs = plan
            .jig_cache_key
            .as_deref()
            .and_then(|key| self.cached_jig_steps(key, plan.effective_jig_base.as_deref()))?;
        let report = finalize_check_suite_report(plan.static_phase.clone(), plan.mode, cached_jigs);
        let passed = report.status == CheckStatus::Pass;
        let joined_actors = guard
            .as_mut()
            .map(CheckJobGuard::finish_in_flight)
            .unwrap_or_default();
        self.record_cached_check_outcome_if_changed(
            actor,
            passed,
            plan.head.as_deref(),
            plan.credited,
            true,
            plan.on_repo_root,
        );
        for joined in &joined_actors {
            self.record_joined_check_outcome(
                joined,
                passed,
                plan.head.as_deref(),
                plan.credited,
                true,
                plan.on_repo_root,
            );
        }
        if let Some(g) = guard.take() {
            g.complete(Ok(report.clone()));
        }
        Some(report)
    }

    fn ensure_head_unchanged(&self, plan: &CheckPlan) -> Result<(), BrokerError> {
        let head_after = self.check_head(&plan.target_dir);
        if head_after != plan.head {
            return Err(
                CoreError::InvalidConfig(head_moved_message(plan, head_after.as_deref())).into(),
            );
        }
        Ok(())
    }

    fn execute_check_plan_inner(
        &self,
        actor: &MemberName,
        plan: &CheckPlan,
        mut guard: Option<CheckJobGuard>,
    ) -> Result<CheckSuiteReport, BrokerError> {
        // After claiming `Started`, re-check the clean-tree jig cache to avoid a TOCTOU redundant
        // run if another check populated the cache just before `join_or_start`.
        if let Some(cached) = self.complete_from_cached_jig_pass(actor, plan, &mut guard) {
            return Ok(cached);
        }

        let executed_jigs = match &plan.jig_phase {
            JigPhasePlan::Execute(jp) => run_planned_jigs(
                &plan.project_config,
                self.packs(),
                plan.eff_base.as_deref(),
                plan.mode,
                jp,
            ),
            JigPhasePlan::SkipNoJigs | JigPhasePlan::ShortCircuited => Vec::new(),
        };

        let head_after = self.check_head(&plan.target_dir);
        if head_after != plan.head {
            // HEAD moved under the check, so the result is of neither commit: record nothing,
            // and say so, or the caller would wait on a pass that never counts.
            let msg = head_moved_message(plan, head_after.as_deref());
            if let Some(g) = guard {
                g.complete(Err(CheckJobError::InvalidConfig(msg.clone())));
            }
            return Err(CoreError::InvalidConfig(msg).into());
        }

        let jigs_passed = executed_jigs.iter().all(|s| s.status == CheckStatus::Pass);
        let report = finalize_check_suite_report(
            plan.static_phase.clone(),
            plan.mode,
            executed_jigs.clone(),
        );
        let passed = report.status == CheckStatus::Pass;
        let still_clean =
            plan.commit.is_some() && self.clean_commit(&plan.target_dir) == plan.commit;

        // Persist the clean-tree jig cache BEFORE clearing `in_flight` so any caller arriving
        // right after `finish_in_flight()` immediately observes the cached jig pass instead of
        // claiming `Started` on a cache miss and spawning a duplicate build.
        if can_write_jig_cache(plan.credited, still_clean, jigs_passed && passed)
            && let Some(key) = &plan.jig_cache_key
        {
            self.store_cached_jig_steps(key, plan.effective_jig_base.as_deref(), &executed_jigs);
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

    fn load_fresh_project_config(&self, target_dir: &Path) -> ProjectConfig {
        let base = self.project_config();
        let has_config_file = |dir: &Path| {
            dir.join(".swarm.toml").is_file() || dir.join(".swarm/project.toml").is_file()
        };
        let config_dir = if has_config_file(target_dir) {
            target_dir
        } else if target_dir != self.repo_root() && has_config_file(self.repo_root()) {
            self.repo_root()
        } else {
            target_dir
        };
        match load_or_detect_project_config(config_dir) {
            Ok(mut fresh) => {
                fresh.cache = base.cache.clone();
                fresh
            }
            Err(err) => {
                tracing::warn!(
                    target_dir = %config_dir.display(),
                    error = %err,
                    "failed to reload .swarm.toml fresh; falling back to broker startup config"
                );
                base.clone()
            }
        }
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
        let (target_dir, effective_role, owned_paths, stored_base_sha) =
            self.resolve_check_target(actor, &effective_member)?;
        let specs = specs_for_member(self.list_pdd_specs()?, &effective_member, effective_role);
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
        let (commit, probed_head, known_wt_files) = self.probe_clean_commit_and_wt(&target_dir);
        let head = commit
            .clone()
            .or(probed_head)
            .or_else(|| self.check_head(&target_dir));
        // A check that skipped the project's own checks is not a full check for the gate,
        // whatever mode it was asked for.
        let credited = if run_jigs { mode } else { CheckMode::Fast };
        let on_repo_root = target_dir == self.repo_root();
        let project_config = self.load_fresh_project_config(&target_dir);

        // Native static checks, ownership fences, and locked-spec verification ALWAYS run live.
        let static_phase = run_static_check_phase(
            &target_dir,
            &project_config,
            eff_base.as_deref(),
            &specs,
            OwnershipFence {
                owned_paths: &owned_paths,
                base_sha: stored_base_sha.as_deref(),
            },
            known_wt_files.as_deref(),
        );
        let short_circuited = should_short_circuit_jigs(
            static_phase.static_findings.len(),
            static_phase.locked_spec_violations.len(),
            false,
        );

        let (jig_phase, tree_sha, effective_jig_base, jig_cache_key, join_key) = if !run_jigs {
            (JigPhasePlan::SkipNoJigs, None, None, None, None)
        } else if short_circuited {
            (JigPhasePlan::ShortCircuited, None, None, None, None)
        } else {
            self.plan_execute_jigs(JigPlanInput {
                target_dir: &target_dir,
                project_config: &project_config,
                mode,
                force,
                static_phase: &static_phase,
                stored_base_sha: stored_base_sha.as_deref(),
                eff_base: eff_base.as_deref(),
                fallback_base,
                commit: commit.as_deref(),
                owned_paths: &owned_paths,
                specs: &specs,
            })?
        };

        Ok(CheckPlan {
            effective_member,
            target_dir,
            project_config,
            eff_base,
            effective_jig_base,
            commit,
            tree_sha,
            jig_cache_key,
            join_key,
            head,
            credited,
            on_repo_root,
            mode,
            force,
            static_phase,
            jig_phase,
        })
    }

    fn plan_execute_jigs(&self, input: JigPlanInput<'_>) -> Result<PlannedJigTuple, BrokerError> {
        let tree = input
            .commit
            .and_then(|c| git::tree_sha(input.target_dir, c).ok());
        // When `--base <sha>` points at the exact same tree as HEAD (e.g., an empty commit
        // atop a fast-forwarded branch), `git diff <base> HEAD` is empty, so its effective
        // diff base is `None` (no diff against base).
        let eff_jig_base = match (input.eff_base, tree.as_deref()) {
            (Some(base), Some(head_tree))
                if git::tree_sha(input.target_dir, base).ok().as_deref() == Some(head_tree) =>
            {
                None
            }
            (Some(base), _) => Some(base.to_owned()),
            (None, _) => None,
        };

        let static_diff: Option<Vec<String>> =
            input.static_phase.diff_changed.as_ref().map(|files| {
                files
                    .iter()
                    .filter(|p| !is_swarm_runtime_artifact(p))
                    .cloned()
                    .collect()
            });

        let mut jp = prepare_jig_execution_plan(
            input.target_dir,
            input.project_config,
            self.packs(),
            static_diff.as_deref(),
            input.force,
        );
        let mut jkey = tree
            .as_deref()
            .map(|t| jig_cache_key(t, input.mode, &jp.selected_jigs_sig));

        // Lazily check whether an unfenced, unforced check on a cache-missed tree is a pure
        // docs-only diff relative to `stored_base_sha`. Checking only on cache miss avoids
        // spawning extra `git diff` / `git ls-files` subprocesses on hot post-merge cache hits.
        let unscoped_cache_hit = can_read_jig_cache(input.mode, tree.is_some(), input.force)
            && jkey
                .as_deref()
                .and_then(|key| self.cached_jig_steps(key, eff_jig_base.as_deref()))
                .is_some();
        if static_diff.is_none()
            && !input.force
            && !unscoped_cache_hit
            && let Some(base) = input.stored_base_sha
        {
            let diff_files = if let Some(head_sha) = input.commit {
                self.cached_committed_diff_files(base, head_sha).ok()
            } else {
                git::changed_files_since(input.target_dir, base).ok()
            };
            let docs_diff = diff_files
                .map(|files| {
                    files
                        .into_iter()
                        .filter(|p| !is_swarm_runtime_artifact(p))
                        .collect::<Vec<_>>()
                })
                .filter(|files| is_docs_only_diff(Some(files.as_slice())));
            if let Some(docs_files) = docs_diff {
                jp = prepare_jig_execution_plan(
                    input.target_dir,
                    input.project_config,
                    self.packs(),
                    Some(docs_files.as_slice()),
                    false,
                );
                jkey = tree
                    .as_deref()
                    .map(|t| jig_cache_key(t, input.mode, &jp.selected_jigs_sig));
            }
        }

        let join = if input.force {
            None
        } else if let (Some(commit_sha), Some(key)) = (input.commit, &jkey) {
            Some(serde_json::to_string(&(
                input.target_dir,
                commit_sha,
                input.mode.as_str(),
                true,
                key,
                input.eff_base,
                input.fallback_base,
                input.owned_paths,
                specs_signature(input.specs),
            ))?)
        } else {
            None
        };
        Ok((JigPhasePlan::Execute(jp), tree, eff_jig_base, jkey, join))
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
    pub(super) fn clean_commit(&self, dir: &Path) -> Option<String> {
        self.probe_clean_commit_and_wt(dir).0
    }

    fn probe_clean_commit_and_wt(
        &self,
        dir: &Path,
    ) -> (Option<String>, Option<String>, Option<Vec<String>>) {
        let Ok(probe) = git::probe_repo_status(dir) else {
            return (None, None, None);
        };
        let clean_outside_swarm = probe
            .working_tree_files
            .iter()
            .all(|path| path == ".swarm" || path.starts_with(".swarm/"));
        let clean = clean_outside_swarm
            && (dir == self.repo_root() || !git::has_uncommitted_under(dir, JIG_OVERRIDES));
        let clean_head = if clean { probe.head_sha.clone() } else { None };
        (clean_head, probe.head_sha, Some(probe.working_tree_files))
    }

    fn cached_jig_steps(
        &self,
        cache_key: &str,
        requested_base: Option<&str>,
    ) -> Option<Vec<JigStepReport>> {
        let raw = self.lock_store().ok()?.get_meta(cache_key).ok()??;
        let entries: Vec<CachedJigEntry> = serde_json::from_str(&raw).ok()?;
        entries
            .into_iter()
            .find(|entry| {
                cached_jig_base_compatible(entry.produced_base.as_deref(), requested_base)
                    && entry
                        .jig_steps
                        .iter()
                        .all(|s| s.status == CheckStatus::Pass)
            })
            .map(|entry| entry.jig_steps)
    }

    fn store_cached_jig_steps(
        &self,
        cache_key: &str,
        produced_base: Option<&str>,
        jig_steps: &[JigStepReport],
    ) {
        let Ok(store_guard) = self.lock_store() else {
            return;
        };
        let mut entries: Vec<CachedJigEntry> = store_guard
            .get_meta(cache_key)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        entries.retain(|e| e.produced_base.as_deref() != produced_base);
        entries.push(CachedJigEntry {
            produced_base: produced_base.map(ToOwned::to_owned),
            jig_steps: jig_steps.to_vec(),
        });
        if entries.len() > MAX_CACHED_BASES_PER_TREE {
            let excess = entries.len() - MAX_CACHED_BASES_PER_TREE;
            entries.drain(..excess);
        }
        if let Ok(encoded) = serde_json::to_string(&entries) {
            let _ = store_guard.set_meta(cache_key, &encoded);
        }
    }

    fn resolve_check_target(
        &self,
        actor: &MemberName,
        effective_member: &MemberName,
    ) -> Result<(PathBuf, RoleId, Vec<String>, Option<String>), BrokerError> {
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
        Ok((
            target,
            member_rec.role,
            member_rec.owned_paths,
            worker_base.or(run_base),
        ))
    }
}

/// Maximum bytes of combined stdout/stderr retained per targeted spec command step.
const SPEC_CHECK_OUTPUT_TAIL_BYTES: usize = 8192;

fn tail_spec_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(stdout).into_owned();
    let err = String::from_utf8_lossy(stderr);
    if !text.is_empty() && !text.ends_with('\n') && !err.is_empty() {
        text.push('\n');
    }
    text.push_str(&err);
    let mut start = text.len().saturating_sub(SPEC_CHECK_OUTPUT_TAIL_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].trim().to_owned()
}

fn run_one_spec_step(
    step_name: String,
    command: &str,
    workspace: &Path,
    cache: &crate::adapters::config::CacheConfig,
    limit: Option<std::time::Duration>,
) -> JigStepReport {
    let start = std::time::Instant::now();
    let duration_ms = || u64::try_from(start.elapsed().as_millis()).ok();
    match run_shell_within_limit(command, workspace, cache, limit) {
        Err(err) => JigStepReport::from_jig_launch_error(
            step_name,
            workspace,
            err.kind(),
            &format!("command could not run (`{command}`): {err}"),
        ),
        Ok(None) => JigStepReport {
            name: step_name,
            status: CheckStatus::CodeFailure,
            exit_code: CHECK_TIMED_OUT_EXIT,
            output: format!(
                "check timed out after {}s and was killed (SWARM_CHECK_TIMEOUT_SECS)",
                limit.unwrap_or_default().as_secs()
            ),
            duration_ms: duration_ms(),
        },
        Ok(Some(out)) => {
            let full_out = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let tail = tail_spec_output(&out.stdout, &out.stderr);
            let exit_code = out.status.code().unwrap_or(1);
            let status = if exit_code != 0 && is_host_cache_permission_error(&full_out) {
                CheckStatus::EnvironmentFailure
            } else {
                match classify_command_outcome(out.status.code(), &tail) {
                    SpecCommandOutcome::Passed => CheckStatus::Pass,
                    SpecCommandOutcome::CommandNotRunnable { .. } => CheckStatus::MissingTool,
                    SpecCommandOutcome::TestFailed => CheckStatus::CodeFailure,
                }
            };
            JigStepReport {
                name: step_name,
                status,
                exit_code,
                output: tail,
                duration_ms: duration_ms(),
            }
        }
    }
}

fn run_targeted_spec_commands(
    spec: &PddSpec,
    workspace: &Path,
    cache: &crate::adapters::config::CacheConfig,
    limit: Option<std::time::Duration>,
) -> CheckSuiteReport {
    let mut steps = Vec::new();

    if let Some(build_cmd) = spec.build_command.as_deref() {
        let step = run_one_spec_step(
            format!("spec:{}:build", spec.spec_id),
            build_cmd,
            workspace,
            cache,
            limit,
        );
        let passed = step.status == CheckStatus::Pass;
        let failed_status = step.status;
        steps.push(step);
        if !passed {
            return CheckSuiteReport {
                status: failed_status,
                mode: CheckMode::Fast,
                static_findings: Vec::new(),
                locked_spec_violations: Vec::new(),
                jig_steps: steps,
                blast_radius: BlastRadiusFootprint::default(),
            };
        }
    }

    if let Some(test_cmd) = spec.test_command.as_deref() {
        let step = run_one_spec_step(
            format!("spec:{}:test", spec.spec_id),
            test_cmd,
            workspace,
            cache,
            limit,
        );
        steps.push(step);
    }

    let status = if steps
        .iter()
        .any(|s| s.status == CheckStatus::EnvironmentFailure)
    {
        CheckStatus::EnvironmentFailure
    } else if steps.iter().any(|s| s.status == CheckStatus::MissingTool) {
        CheckStatus::MissingTool
    } else if steps.iter().any(|s| s.status == CheckStatus::CodeFailure) {
        CheckStatus::CodeFailure
    } else {
        CheckStatus::Pass
    };

    CheckSuiteReport {
        status,
        mode: CheckMode::Fast,
        static_findings: Vec::new(),
        locked_spec_violations: Vec::new(),
        jig_steps: steps,
        blast_radius: BlastRadiusFootprint::default(),
    }
}

fn is_swarm_runtime_artifact(path: &str) -> bool {
    let replaced = path.replace('\\', "/");
    let mut trimmed = replaced.as_str();
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest;
    }
    trimmed == ".swarm/runs"
        || trimmed.starts_with(".swarm/runs/")
        || trimmed == ".swarm/advisor.db"
        || trimmed.starts_with(".swarm/advisor.db-")
}

fn head_moved_message(plan: &CheckPlan, head_after: Option<&str>) -> String {
    let short = |sha: Option<&str>| {
        let sha = sha.unwrap_or("?");
        sha.get(..8).unwrap_or(sha).to_owned()
    };
    format!(
        "the commit in {} changed from {} to {} while the check ran, so its result was not recorded; run the check again once nothing is committing there",
        plan.target_dir.display(),
        short(plan.head.as_deref()),
        short(head_after)
    )
}

fn specs_signature(specs: &[PddSpec]) -> String {
    specs
        .iter()
        .map(|s| {
            let locked = s.locked_commit.as_deref().unwrap_or("");
            format!("{}:{locked}:{}", s.spec_id, s.locked_paths.join(","))
        })
        .collect::<Vec<_>>()
        .join("|")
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

/// A builder's check holds only the specs assigned to it (or to nobody): another ticket's locked
/// spec is not on that builder's branch, so checking it there always reports it changed. Even a
/// builder with 0 assigned specs must never inherit specs assigned to other builders.
/// Non-builder members (such as the coordinator or a verifier at the repo root) keep every spec.
pub(super) fn specs_for_member(
    specs: Vec<PddSpec>,
    member: &MemberName,
    role: RoleId,
) -> Vec<PddSpec> {
    if role != RoleId::Builder && !specs.iter().any(|s| s.assigned_builders.contains(member)) {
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
    use super::specs_for_member;
    use crate::core::pdd::PddSpec;
    use crate::core::types::{MemberName, ProofTier, RoleId};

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
            ids(specs_for_member(
                specs(),
                &who("builder-t1"),
                RoleId::Builder
            )),
            ["t1", "shared"]
        );
        assert_eq!(
            ids(specs_for_member(
                specs(),
                &who("builder-t2"),
                RoleId::Builder
            )),
            ["t2", "shared"]
        );
        assert_eq!(
            ids(specs_for_member(
                specs(),
                &who("builder-t3"),
                RoleId::Builder
            )),
            ["shared"]
        );
        assert_eq!(
            ids(specs_for_member(
                specs(),
                &MemberName::coordinator(),
                RoleId::Coordinator
            )),
            ["t1", "t2", "shared"]
        );
    }
}
