use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;

use crate::adapters::broker::{BrokerError, MergeReport, SwarmBroker};
use crate::adapters::config::CacheConfig;
use crate::adapters::git;
use crate::adapters::jigs::{
    CheckStatus, CheckSuiteReport, check_timeout, collect_source_files, run_shell_within_limit,
};
use crate::adapters::store::{BoardStore, ChannelInfo};
use crate::adapters::verify_pack::{
    VerifyPackRunOptions, discover_verification_packs, run_verification_pack,
};
use crate::adapters::worktree_cache;
use crate::core::benchmark::BenchmarkRun;
use crate::core::board::{BoardPost, MemberRecord};
use crate::core::check_cache::{
    can_read_spec_tests_cache, can_write_spec_tests_cache, spec_test_command_signature,
    spec_tests_cache_key,
};
use crate::core::check_mode::CheckMode;
use crate::core::completion::{
    BuilderTip, CompletionGateContext, CompletionGateResult, ProofDetail, ProofKind, ProofRecord,
    QaSignOff, SafetyProof, SpecCommandOutcome, TicketGateStatus, VerificationLedger, VisualWaiver,
    approved_commits, classify_command_exit, classify_command_outcome, evaluate_completion_gate,
    has_passing_step4_proof, has_ui_profile, is_independent_qa_role, is_ui_file,
    validate_safety_proofs, validate_visual_waiver,
};
use crate::core::error::CoreError;
use crate::core::formal::FormalCheckRun;
use crate::core::mentions::parse_post_signals;
use crate::core::pdd::{PddSpec, matches_simple_glob, validate_role_separation};
use crate::core::ticket::{IMPLICIT_TICKET_ID, Ticket, assign_member, may_sign, ticket_of};
use crate::core::types::{MemberName, MemberState, ProofTier, RoleId, Seq, WorkflowMode};
use crate::core::verify_pack::{VerificationPackRun, evaluate_pack_runs};

const LEDGER_META_KEY: &str = "verification_ledger";
const TICKETS_META_KEY: &str = "tickets";
const WORKFLOW_MODE_META_KEY: &str = "workflow_mode";
const BENCHMARK_REQUIRED_META_KEY: &str = "benchmark_required";
const VISUAL_WAIVER_META_KEY: &str = "visual_waiver";
const JEV_LAUNCH_PLAN_META_KEY: &str = "jev_launch_plan";
const JEV_DISABLED_META_KEY: &str = "jev_disabled";
const COUNCIL_OVERRIDE_META_KEY: &str = "council_override";
const COUNCIL_SNAPSHOT_PATH_META_KEY: &str = "council_snapshot_path";
const COUNCIL_DOWNGRADE_REASON_META_KEY: &str = "council_downgrade_reason";
const COUNCIL_SINGLE_FAMILY_ESCALATED_META_KEY: &str = "council_single_family_escalated";
const SPEC_COUNCIL_OVERRIDE_META_KEY: &str = "spec_council_override";
const SPEC_COUNCIL_STATES_META_KEY: &str = "spec_council_states";

/// Legacy `pdd{action:"record_verification"}` shim arguments mapped onto Verification v2 proofs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyPddVerificationArgs {
    pub l1_pass: Option<bool>,
    pub mutation_kill_rate_pct: Option<u8>,
}

struct GateStoreSnapshot {
    workflow_mode: WorkflowMode,
    proof_tier: ProofTier,
    ledger: VerificationLedger,
    specs: Vec<PddSpec>,
    members: Vec<MemberRecord>,
    base_sha: Option<String>,
    tickets: Vec<Ticket>,
    benchmark_required: bool,
    visual_waiver: Option<VisualWaiver>,
    council_state: Option<crate::core::council::CouncilState>,
    jev_launch_plan: Option<crate::core::jev::ResolvedLaunchPlan>,
    council_override: Option<bool>,
}

/// All SQLite + git gate fields needed by `GET /board`, collected with minimal locks and git calls.
pub(crate) struct BoardSnapshotData {
    pub(crate) members: Vec<MemberRecord>,
    pub(crate) channels: Vec<ChannelInfo>,
    pub(crate) posts: Vec<BoardPost>,
    pub(crate) specs: Vec<PddSpec>,
    pub(crate) title: Option<String>,
    pub(crate) workflow_mode: WorkflowMode,
    pub(crate) proof_tier: ProofTier,
    pub(crate) ledger: VerificationLedger,
    pub(crate) head_sha: Option<String>,
    pub(crate) completion_gate: CompletionGateResult,
    pub(crate) council: Option<crate::core::council::CouncilRunSummary>,
    pub(crate) jev: Option<crate::core::jev::JevStatusSummary>,
}

fn remove_council_snapshot_path(raw_path: &str) {
    let path = PathBuf::from(raw_path);
    let expected_root = std::env::temp_dir().join("swarm-runner-council-snapshots");
    let canon_expected =
        crate::adapters::platform::canonicalize(&expected_root).unwrap_or(expected_root);
    let canon_path =
        crate::adapters::platform::canonicalize(&path).unwrap_or_else(|_| path.clone());
    if canon_path.starts_with(&canon_expected) && canon_path != canon_expected {
        let _ = std::fs::remove_dir_all(&path);
    }
}

fn off_async_threads<T>(f: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    if let Ok(handle) = Handle::try_current()
        && handle.runtime_flavor() == RuntimeFlavor::MultiThread
    {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

fn resolve_builder_tip(
    ws: &Path,
    canon_root: &Path,
    root_head: Option<&str>,
    wt_heads: Option<&BTreeMap<PathBuf, Option<String>>>,
) -> Option<String> {
    if !ws.is_dir() {
        return None;
    }
    let canon_ws = crate::adapters::platform::canonicalize(ws).ok();
    if canon_ws.as_deref() == Some(canon_root)
        && let Some(sha) = root_head
    {
        return Some(sha.to_owned());
    }
    if let (Some(map), Some(cws)) = (wt_heads, &canon_ws)
        && let Some(entry) = map.get(cws)
    {
        return entry.clone();
    }
    git::head_sha(ws).ok()
}

/// Reason a non-coordinator worker appears to have ended its turn prematurely before handing off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrematureParkReason {
    /// Worker ran tools/activity during the turn but exited without posting anything on the board
    /// while an actionable mention addressed to it remains unanswered (e.g. parked waiting on a
    /// backgrounded shell command).
    SilentAfterWork,
    /// Worker only posted progress-only `[fyi]` message(s) during the turn with no `[done]` and no
    /// `@mention` handoff to another worker or coordinator.
    ProgressFyiOnly,
}

impl PrematureParkReason {
    pub(crate) const fn continuation_prompt(self) -> &'static str {
        match self {
            Self::SilentAfterWork => {
                "Your previous turn ended without posting on the swarm board while your assignment is still open. Headless swarm workers are parked immediately when a turn ends—backgrounded shell commands will NOT wake you. Check any running command/tests synchronously in this turn, finish your work, and post `@<peer> [done] ...` (or escalate a concrete blocker to `@coordinator`) before ending your turn."
            }
            Self::ProgressFyiOnly => {
                "Your previous turn ended right after a progress-only `[fyi]` post without `[done]` or an `@mention` handoff. Do NOT end your turn on a progress update or while waiting on a backgrounded command—finish running your checks synchronously in this single turn, commit cleanly, and post `@<peer> [done] ...` (or escalate a concrete blocker to `@coordinator`) before ending your turn."
            }
        }
    }
}

impl SwarmBroker {
    pub fn get_proof_tier(&self) -> Result<ProofTier, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.get_proof_tier()?)
    }

    pub fn set_workflow_mode(&self, mode: WorkflowMode) -> Result<(), BrokerError> {
        let guard = self.lock_store()?;
        let encoded = serde_json::to_string(&mode)?;
        guard.set_meta(WORKFLOW_MODE_META_KEY, &encoded)?;
        Ok(())
    }

    pub fn get_workflow_mode(&self) -> Result<WorkflowMode, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(WORKFLOW_MODE_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or(WorkflowMode::Standard)),
            None => Ok(WorkflowMode::Standard),
        }
    }

    pub fn set_benchmark_required(&self, required: bool) -> Result<(), BrokerError> {
        let guard = self.lock_store()?;
        let encoded = serde_json::to_string(&required)?;
        guard.set_meta(BENCHMARK_REQUIRED_META_KEY, &encoded)?;
        Ok(())
    }

    pub fn get_benchmark_required(&self) -> Result<bool, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(BENCHMARK_REQUIRED_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or(false)),
            None => Ok(false),
        }
    }

    /// Records an explicit coordinator-only `@visual-critic` waiver anchored to the current repo
    /// `HEAD` commit SHA and persisted in `run.db`.
    /// Rejects non-coordinator actors (`PermissionDenied`) and empty/whitespace reasons (`InvalidConfig`).
    pub fn record_visual_waiver(
        &self,
        actor: &MemberName,
        reason: &str,
    ) -> Result<VisualWaiver, BrokerError> {
        if !actor.is_coordinator() {
            return Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: actor.as_str().to_owned(),
                action: "record_visual_waiver",
                reason: "only @coordinator may record a @visual-critic waiver".to_owned(),
            }));
        }
        let trimmed = validate_visual_waiver(reason)?;
        let commit_sha = self.current_head_sha();
        let waiver = VisualWaiver {
            reason: trimmed,
            commit_sha,
        };
        let encoded = serde_json::to_string(&waiver)?;
        let guard = self.lock_store()?;
        guard.set_meta(VISUAL_WAIVER_META_KEY, &encoded)?;
        Ok(waiver)
    }

    /// Returns the persisted coordinator `@visual-critic` waiver (reason + anchored `HEAD` SHA),
    /// if any.
    pub fn get_visual_waiver(&self) -> Result<Option<VisualWaiver>, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(VISUAL_WAIVER_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).ok()),
            None => Ok(None),
        }
    }

    pub fn get_verification_ledger(&self) -> Result<VerificationLedger, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(LEDGER_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or_default()),
            None => Ok(VerificationLedger::default()),
        }
    }

    /// Appends a Jev decision receipt to `run.db` (persisted across broker reopen) and refreshes
    /// `plan.json` if it already exists on disk.
    pub fn append_jev_receipt(
        &self,
        receipt: &crate::core::jev::JevDecisionReceipt,
    ) -> Result<(), BrokerError> {
        {
            let guard = self.lock_store()?;
            guard.append_jev_receipt(receipt)?;
        }
        let _ = self.refresh_plan_json_jev_if_present();
        Ok(())
    }

    /// Returns all persisted Jev decision receipts from `run.db` in insertion order.
    pub fn get_jev_receipts(
        &self,
    ) -> Result<Vec<crate::core::jev::JevDecisionReceipt>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.list_jev_receipts()?)
    }

    /// Appends the `t=spec` receipt of spec `spec_id` to `run.db` and records which spec it
    /// classified, so [`Self::jev_spec_receipt`] and [`Self::jev_spec_receipts`] can return it.
    pub fn record_jev_spec_receipt(
        &self,
        spec_id: &str,
        receipt: &crate::core::jev::JevDecisionReceipt,
    ) -> Result<(), BrokerError> {
        {
            let guard = self.lock_store()?;
            guard.append_jev_spec_receipt(&crate::core::jev::JevSpecReceipt {
                spec_id: Some(spec_id.to_owned()),
                receipt: receipt.clone(),
            })?;
        }
        let _ = self.refresh_plan_json_jev_if_present();
        Ok(())
    }

    /// Every `t=spec` receipt in `run.db`, oldest first, each with the spec it classified when
    /// that was recorded.
    pub fn jev_spec_receipts(&self) -> Result<Vec<crate::core::jev::JevSpecReceipt>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.list_jev_spec_receipts()?)
    }

    /// The latest `t=spec` receipt recorded for spec `spec_id`, if any.
    pub fn jev_spec_receipt(
        &self,
        spec_id: &str,
    ) -> Result<Option<crate::core::jev::JevSpecReceipt>, BrokerError> {
        Ok(self
            .jev_spec_receipts()?
            .into_iter()
            .rev()
            .find(|r| r.spec_id.as_deref() == Some(spec_id)))
    }

    /// Persists a council round summary row into `run.db`.
    pub fn record_council_round(
        &self,
        round: &crate::core::council::CouncilRoundRecord,
    ) -> Result<(), BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.record_council_round(round)?)
    }

    /// Persists a council judge/stage submission event into `run.db`.
    pub fn record_council_judge_event(
        &self,
        event: &crate::core::council::CouncilJudgeEvent,
    ) -> Result<(), BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.record_council_judge_event(event)?)
    }

    /// Persists Stage 2 trace-audit triage entries into `run.db`.
    pub fn record_council_triage(
        &self,
        round_id: &str,
        head_sha: &str,
        entries: &[crate::core::council::TriageEntry],
    ) -> Result<(), BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.record_council_triage(round_id, head_sha, entries)?)
    }

    /// Loads the persisted council summary for this run from `run.db`, if any.
    pub fn get_council_summary(
        &self,
    ) -> Result<Option<crate::core::council::CouncilRunSummary>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.load_council_summary()?)
    }

    /// Lists all persisted council judge/stage events for `round_id` from `run.db`.
    pub fn list_council_judge_events(
        &self,
        round_id: &str,
    ) -> Result<Vec<crate::core::council::CouncilJudgeEvent>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.list_council_judge_events(round_id)?)
    }

    /// Lists all persisted council Stage 2 triage entries for `round_id` from `run.db`.
    pub fn list_council_triage(
        &self,
        round_id: &str,
    ) -> Result<Vec<crate::core::council::TriageEntry>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.list_council_triage(round_id)?)
    }

    /// Initializes and persists a live 2-judge blind council on `head_sha` in `run.db`.
    pub fn start_council(
        &self,
        head_sha: String,
        max_fix_rounds: usize,
        expected_judges: Vec<String>,
    ) -> Result<crate::core::council::CouncilState, BrokerError> {
        let state =
            crate::core::council::CouncilState::new(head_sha, max_fix_rounds, expected_judges)?;
        let guard = self.lock_store()?;
        guard.save_council_state(&state)?;
        Ok(state)
    }

    /// Loads the persisted live council state from `run.db`, if a council was started.
    pub fn get_council_state(
        &self,
    ) -> Result<Option<crate::core::council::CouncilState>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(guard.load_council_state()?)
    }

    /// Persists an explicit CLI/run council override (`Some(true)` for `--council`,
    /// `Some(false)` for `--no-council`, `None` to clear).
    pub fn set_council_override(&self, enabled: Option<bool>) -> Result<(), BrokerError> {
        let encoded = serde_json::to_string(&enabled)?;
        let guard = self.lock_store()?;
        guard.set_meta(COUNCIL_OVERRIDE_META_KEY, &encoded)?;
        Ok(())
    }

    /// Loads any persisted explicit CLI/run council override.
    pub fn get_council_override(&self) -> Result<Option<bool>, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(COUNCIL_OVERRIDE_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or(None)),
            None => Ok(None),
        }
    }

    /// Persists an explicit CLI/run override for lightweight parallel `/council` spec review
    /// (`Some(false)` for `--no-spec-council`, `None` to clear).
    pub fn set_spec_council_override(&self, enabled: Option<bool>) -> Result<(), BrokerError> {
        let encoded = serde_json::to_string(&enabled)?;
        let guard = self.lock_store()?;
        guard.set_meta(SPEC_COUNCIL_OVERRIDE_META_KEY, &encoded)?;
        Ok(())
    }

    /// Loads any persisted explicit CLI/run spec-council override from `run.db` `meta`.
    pub fn get_spec_council_override(&self) -> Result<Option<bool>, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(SPEC_COUNCIL_OVERRIDE_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or(None)),
            None => Ok(None),
        }
    }

    /// Resolves whether lightweight parallel `/council` spec review is active for this run.
    pub fn resolve_spec_council_trigger(
        &self,
    ) -> Result<crate::core::council::SpecCouncilTriggerDecision, BrokerError> {
        let proof_tier = self.get_proof_tier()?;
        let workflow_mode = self.get_workflow_mode()?;
        let override_opt = self.get_spec_council_override()?;
        let cli_no_spec_council = override_opt == Some(false);
        let config_spec_council = match override_opt {
            Some(true) => true,
            _ => self.models_config().council.spec_council,
        };
        Ok(crate::core::council::resolve_spec_council_trigger(
            proof_tier,
            workflow_mode,
            cli_no_spec_council,
            config_spec_council,
        ))
    }

    fn load_spec_council_states_locked(
        guard: &BoardStore,
    ) -> Result<BTreeMap<String, crate::core::council::SpecCouncilState>, BrokerError> {
        match guard.get_meta(SPEC_COUNCIL_STATES_META_KEY)? {
            Some(raw) if !raw.trim().is_empty() => Ok(serde_json::from_str(&raw)?),
            _ => Ok(BTreeMap::new()),
        }
    }

    fn save_spec_council_states_locked(
        guard: &BoardStore,
        states: &BTreeMap<String, crate::core::council::SpecCouncilState>,
    ) -> Result<(), BrokerError> {
        let encoded = serde_json::to_string(states)?;
        guard.set_meta(SPEC_COUNCIL_STATES_META_KEY, &encoded)?;
        Ok(())
    }

    fn next_spec_council_delegate_index(&self) -> Result<usize, BrokerError> {
        let guard = self.lock_store()?;
        let members = guard.list_members()?;
        let states = Self::load_spec_council_states_locked(&guard)?;
        let mut max_idx: usize = 0;
        let consider = |name: &str, max_idx: &mut usize| {
            if let Some(rest) = name.strip_prefix("spec-council-")
                && let Ok(n) = rest.parse::<usize>()
                && n > *max_idx
            {
                *max_idx = n;
            }
        };
        for m in &members {
            consider(m.name.as_str(), &mut max_idx);
        }
        for state in states.values() {
            for d in &state.expected_delegates {
                consider(d, &mut max_idx);
            }
        }
        Ok(max_idx.saturating_add(1))
    }

    /// Coordinator-only lightweight parallel `/council` spec-review launcher (`stage: "spec_start"`).
    pub fn launch_spec_council(
        &self,
        actor: &MemberName,
        spec_id: &str,
        commit_override: Option<&str>,
        healthy_providers_override: Option<&[crate::core::providers::ProviderId]>,
    ) -> Result<serde_json::Value, BrokerError> {
        use crate::core::council::{
            SpecCouncilPanelSelection, SpecCouncilTriggerDecision, select_spec_council_delegates,
        };

        if !actor.is_coordinator() {
            return Err(council_denied(
                actor,
                "only @coordinator may start lightweight parallel spec council review".to_owned(),
            ));
        }
        let spec_id = spec_id.trim();
        if spec_id.is_empty() {
            return Err(BrokerError::Core(CoreError::InvalidConfig(
                "spec_id must not be empty for stage='spec_start'".to_owned(),
            )));
        }

        if let SpecCouncilTriggerDecision::Off { reason } = self.resolve_spec_council_trigger()? {
            return Ok(serde_json::json!({
                "status": "off",
                "stage": "spec_start",
                "spec_id": spec_id,
                "reason": reason,
            }));
        }

        {
            let guard = self.lock_store()?;
            if guard.get_pdd_spec(spec_id)?.is_none() {
                return Err(BrokerError::Core(CoreError::PddSpecNotFound {
                    spec_id: spec_id.to_owned(),
                }));
            }
        }

        let commit_ref = commit_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| self.current_head_sha())
            .ok_or_else(|| {
                BrokerError::Core(CoreError::InvalidConfig(
                    "cannot start spec council outside a git repository".to_owned(),
                ))
            })?;
        let commit_sha = git::resolve_commit_sha(self.repo_root(), &commit_ref).map_err(|err| {
            BrokerError::Core(CoreError::InvalidConfig(format!(
                "failed to resolve spec_start commit '{commit_ref}': {err}"
            )))
        })?;

        let healthy_providers = match healthy_providers_override {
            Some(list) => list.to_vec(),
            None => self.refresh_known_healthy_providers(),
        };

        match select_spec_council_delegates(self.models_config(), &healthy_providers) {
            SpecCouncilPanelSelection::SingleFamilySkipped {
                available_families,
                reason,
            } => self.record_single_family_skipped_spec_council(
                spec_id,
                &commit_sha,
                &available_families,
                &reason,
            ),
            SpecCouncilPanelSelection::Ready { delegates } => {
                self.spawn_ready_spec_council(actor, spec_id, &commit_sha, &delegates)
            }
        }
    }

    fn record_single_family_skipped_spec_council(
        &self,
        spec_id: &str,
        commit_sha: &str,
        available_families: &[crate::core::providers::ModelFamily],
        reason: &str,
    ) -> Result<serde_json::Value, BrokerError> {
        let state = crate::core::council::SpecCouncilState::new_single_family_skipped(
            spec_id.to_owned(),
            commit_sha.to_owned(),
            reason.to_owned(),
        );
        let (prior_snapshot, note_post) = {
            let guard = self.lock_store()?;
            let mut states = Self::load_spec_council_states_locked(&guard)?;
            let prior = states
                .insert(spec_id.to_owned(), state)
                .and_then(|old| old.snapshot_path);
            Self::save_spec_council_states_locked(&guard, &states)?;
            let note = format!(
                "[fyi] Lightweight spec council skipped for `{spec_id}` (`single_family_skipped`): {reason}"
            );
            let post = match MemberName::parse_any("spec-council") {
                Ok(sender) => Some(Self::append_post_locked(
                    &guard,
                    &sender,
                    Some("main"),
                    &note,
                )?),
                Err(_) => None,
            };
            (prior, post)
        };
        if let Some(old_snap) = prior_snapshot {
            remove_council_snapshot_path(&old_snap);
        }
        if let Some(post) = note_post {
            self.announce_post(&post);
        }
        Ok(serde_json::json!({
            "status": "single_family_skipped",
            "stage": "spec_start",
            "spec_id": spec_id,
            "commit_sha": commit_sha,
            "available_families": available_families,
            "reason": reason,
        }))
    }

    fn spawn_ready_spec_council(
        &self,
        actor: &MemberName,
        spec_id: &str,
        commit_sha: &str,
        delegates: &[crate::core::council::CouncilJudgeSpec],
    ) -> Result<serde_json::Value, BrokerError> {
        use crate::core::council::SpecCouncilState;
        use crate::core::providers::classify_model_family;

        let run_base = self.base_sha()?.filter(|s| !s.trim().is_empty());
        let diff_base = match run_base {
            Some(base) if base != commit_sha => Some(base),
            _ => git::resolve_commit_sha(self.repo_root(), &format!("{commit_sha}^")).ok(),
        };
        let short = &commit_sha[..commit_sha.len().min(12)];
        let snap_dir = crate::adapters::council::allocate_blind_snapshot_dir(
            self.repo_root(),
            self.run_dir(),
            &format!("spec-{short}"),
        )
        .map_err(|err| BrokerError::Core(CoreError::InvalidConfig(err.to_string())))?;
        let snap = crate::adapters::council::materialize_blind_snapshot_with_base(
            self.repo_root(),
            diff_base.as_deref(),
            commit_sha,
            &snap_dir,
        )
        .map_err(|err| BrokerError::Core(CoreError::InvalidConfig(err.to_string())))?;

        let start_idx = self.next_spec_council_delegate_index()?;
        let expected_delegates: Vec<String> = (0..delegates.len())
            .map(|offset| format!("spec-council-{}", start_idx + offset))
            .collect();
        let mut delegate_families = BTreeMap::new();
        for (delegate_id, spec) in expected_delegates.iter().zip(delegates.iter()) {
            delegate_families.insert(
                delegate_id.clone(),
                classify_model_family(&spec.provider, &spec.model),
            );
        }

        let new_snap_str = snap.root.to_string_lossy().into_owned();
        let state = SpecCouncilState::new_pending(
            spec_id.to_owned(),
            snap.commit_sha.clone(),
            expected_delegates.clone(),
            delegate_families,
            Some(new_snap_str.clone()),
        );
        let prior_snapshot = {
            let guard = self.lock_store()?;
            let mut states = Self::load_spec_council_states_locked(&guard)?;
            let prior = states
                .insert(spec_id.to_owned(), state)
                .and_then(|old| old.snapshot_path);
            Self::save_spec_council_states_locked(&guard, &states)?;
            prior
        };
        if let Some(old_snap) = prior_snapshot
            && old_snap != new_snap_str
        {
            remove_council_snapshot_path(&old_snap);
        }

        let has_diff_artifact = snap.root.join(".council-diff/DIFF.patch").is_file();
        let diff_line = if has_diff_artifact {
            "Inspect `.council-diff/CHANGED_FILES.txt` and `.council-diff/DIFF.patch` first alongside authoritative repo specs."
        } else {
            "Inspect authoritative repo specs and the submitted spec/outline files in your snapshot."
        };

        let mut spawned = Vec::with_capacity(delegates.len());
        for (delegate_id, spec) in expected_delegates.iter().zip(delegates.iter()) {
            let family = classify_model_family(&spec.provider, &spec.model);
            let brief = format!(
                "You are blind spec-council delegate `{delegate_id}` (family `{family:?}`) auditing PDD spec `{spec_id}` at commit `{}`.\n\
                 {diff_line}\n\
                 Your workspace is a read-only `.swarm/`-free snapshot. Complete a 1-turn read-only static audit and submit your `/10` score and at most 3 blocking findings via `council_submit{{stage:\"spec_review\", spec_id:\"{spec_id}\", delegate_id:\"{delegate_id}\", score_out_of_10:<0..10>, findings:[...]}}`.",
                snap.commit_sha
            );
            let added =
                self.add_council_judge_worker(actor, delegate_id, &spec.model, &snap.root, &brief)?;
            spawned.push(serde_json::json!({
                "delegate_id": added.name,
                "model": added.model,
                "provider": spec.provider,
                "family": family,
                "workspace_path": added.workspace_path,
                "brief_seq": added.brief_seq,
            }));
        }

        Ok(serde_json::json!({
            "status": "started",
            "stage": "spec_start",
            "spec_id": spec_id,
            "commit_sha": snap.commit_sha,
            "snapshot_path": snap.root,
            "delegates": spawned,
        }))
    }

    fn resolve_spec_reviewer_handles_locked(
        guard: &BoardStore,
        spec_id: &str,
    ) -> Result<Vec<String>, BrokerError> {
        let spec_ticket = match guard.get_pdd_spec(spec_id)? {
            Some(spec) => guard.get_meta(&format!("ticket:{}", spec.author.as_str()))?,
            None => None,
        };
        let members = guard.list_members()?;
        let live_reviewers: Vec<&MemberRecord> = members
            .iter()
            .filter(|m| {
                m.role == RoleId::Reviewer
                    && m.state != MemberState::Killed
                    && !crate::core::council::is_council_judge_identity(m.name.as_str())
                    && !crate::core::council::is_spec_challenger_name(m.name.as_str())
            })
            .collect();

        if let Some(tid) = spec_ticket.as_deref() {
            let mut matched = Vec::new();
            for rev in &live_reviewers {
                if guard
                    .get_meta(&format!("ticket:{}", rev.name.as_str()))?
                    .as_deref()
                    == Some(tid)
                {
                    matched.push(rev.name.as_str().to_owned());
                }
            }
            if !matched.is_empty() {
                return Ok(matched);
            }
        }

        if live_reviewers.len() == 1 {
            return Ok(vec![live_reviewers[0].name.as_str().to_owned()]);
        }
        if let Some(rev) = live_reviewers
            .iter()
            .find(|m| m.name.as_str() == "reviewer")
        {
            return Ok(vec![rev.name.as_str().to_owned()]);
        }
        Ok(vec!["reviewer".to_owned()])
    }

    /// Validates bearer-token identity and applies a `spec-council-*` delegate review submission
    /// (`stage: "spec_review"`), synthesizing and posting the advisory packet to the ticket's
    /// reviewer(s) (falling back to `@reviewer`) once all expected delegates have submitted.
    pub fn submit_spec_council_review(
        &self,
        actor: &MemberName,
        submission: crate::core::council::SpecReviewSubmission,
    ) -> Result<serde_json::Value, BrokerError> {
        let (
            spec_id,
            delegate_id,
            submitted_count,
            expected_count,
            review_status,
            advisory,
            advisory_post,
        ) = {
            let guard = self.lock_store()?;
            let mut states = Self::load_spec_council_states_locked(&guard)?;
            let state = states.get_mut(submission.spec_id.trim()).ok_or_else(|| {
                BrokerError::Core(CoreError::InvalidConfig(format!(
                    "no active spec-council review for spec_id '{}'",
                    submission.spec_id
                )))
            })?;
            let spec_id = state.spec_id.clone();
            let delegate_id = submission.delegate_id.clone();
            let advisory = state.apply_submission(actor.as_str(), submission)?;
            let submitted_count = state.submissions.len();
            let expected_count = state.expected_delegates.len();
            let review_status = state.status;
            let delegate_families = state.delegate_families.clone();
            Self::save_spec_council_states_locked(&guard, &states)?;

            let advisory_post = if let Some(ref adv) = advisory {
                let reviewer_handles =
                    Self::resolve_spec_reviewer_handles_locked(&guard, &spec_id)?;
                let text = crate::core::council::format_spec_council_advisory_post(
                    adv,
                    &delegate_families,
                    &reviewer_handles,
                );
                match MemberName::parse_any("spec-council") {
                    Ok(sender) => Some(Self::append_post_locked(
                        &guard,
                        &sender,
                        Some("main"),
                        &text,
                    )?),
                    Err(_) => None,
                }
            } else {
                None
            };
            (
                spec_id,
                delegate_id,
                submitted_count,
                expected_count,
                review_status,
                advisory,
                advisory_post,
            )
        };
        self.record_council_member_answered(actor);
        if let Some(post) = advisory_post {
            self.announce_post(&post);
        }
        Ok(serde_json::json!({
            "status": review_status,
            "stage": "spec_review",
            "spec_id": spec_id,
            "delegate_id": delegate_id,
            "submitted_count": submitted_count,
            "expected_count": expected_count,
            "advisory": advisory,
        }))
    }

    /// Loads the persisted [`crate::core::council::SpecCouncilState`] for `spec_id`, if any.
    pub fn get_spec_council_state(
        &self,
        spec_id: &str,
    ) -> Result<Option<crate::core::council::SpecCouncilState>, BrokerError> {
        let guard = self.lock_store()?;
        let mut states = Self::load_spec_council_states_locked(&guard)?;
        Ok(states.remove(spec_id.trim()))
    }

    /// Lists all persisted per-spec lightweight `/council` states in this run.
    pub fn list_spec_council_states(
        &self,
    ) -> Result<Vec<crate::core::council::SpecCouncilState>, BrokerError> {
        let guard = self.lock_store()?;
        let states = Self::load_spec_council_states_locked(&guard)?;
        Ok(states.into_values().collect())
    }

    /// Removes any temporary out-of-repo blind snapshot directories created by spec-council runs.
    pub fn cleanup_spec_council_snapshots(&self) {
        let Ok(states) = self.list_spec_council_states() else {
            return;
        };
        for state in states {
            if let Some(raw_path) = state.snapshot_path {
                remove_council_snapshot_path(&raw_path);
            }
        }
    }

    /// Coordinator-only end-to-end 2-judge blind council launcher:
    /// 1. Selects 2 distinct flagship model families from healthy providers via `select_council_judges`
    ///    (`PreflightError` -> error; `EscalateSingleFamily` -> structured `escalate` offering downgrade).
    /// 2. Resolves the scoring rubric with mandatory Rule 5 via `resolve_council_rubric`.
    /// 3. Materializes a physically `.swarm/`-free blind snapshot of `HEAD` under `run_dir/council/`.
    /// 4. Initializes `CouncilState` in `run.db` and spawns both judges into that blind snapshot.
    pub fn launch_blind_council(
        &self,
        actor: &MemberName,
        healthy_providers_override: Option<&[crate::core::providers::ProviderId]>,
        explicit_override: Option<bool>,
    ) -> Result<serde_json::Value, BrokerError> {
        use crate::core::council::{CouncilPanelSelection, select_council_judges};

        if !actor.is_coordinator() {
            return Err(council_denied(
                actor,
                "only @coordinator may start the 2-judge blind council".to_owned(),
            ));
        }
        let head_sha = self.current_head_sha().ok_or_else(|| {
            BrokerError::Core(CoreError::InvalidConfig(
                "cannot start 2-judge blind council outside a git repository".to_owned(),
            ))
        })?;
        self.check_council_launch_ready()?;
        self.check_council_restart_allowed(&head_sha)?;
        let explicit_request = explicit_override.unwrap_or_else(|| self.is_council_explicit());
        let ticket_reviewer_families = self.collect_ticket_reviewer_families()?;
        let healthy_providers = match healthy_providers_override {
            Some(list) => list.to_vec(),
            None => self.refresh_known_healthy_providers(),
        };

        match select_council_judges(
            self.models_config(),
            &healthy_providers,
            &ticket_reviewer_families,
            explicit_request,
        )? {
            CouncilPanelSelection::PreflightError { message, .. } => {
                Err(BrokerError::Core(CoreError::InvalidConfig(message)))
            }
            CouncilPanelSelection::EscalateSingleFamily {
                single_candidate,
                family,
                reason,
            } => self.escalate_single_family_council(actor, &single_candidate, &family, &reason),
            CouncilPanelSelection::Ready { judges } => {
                self.spawn_ready_blind_council(actor, &head_sha, &judges)
            }
        }
    }

    /// Coordinator-only transition into bounded remediation Fix Round `fix_round + 1` on `HEAD`:
    /// validates the state transition first, refreshes the existing `.swarm/`-free blind snapshot
    /// **in place** (so already-spawned judge actors immediately see the fixed files at their
    /// live `cwd`), saves the updated `CouncilState` ONLY after the refreshed snapshot exists, and
    /// posts targeted `@judge` fix-verify dispatches (propagating all errors without swallowing).
    pub fn start_council_fix_round(
        &self,
        actor: &MemberName,
        new_head_sha: Option<String>,
    ) -> Result<crate::core::council::FixRoundDispatch, BrokerError> {
        if !actor.is_coordinator() {
            return Err(council_denied(
                actor,
                "only @coordinator may start a council remediation fix round".to_owned(),
            ));
        }
        let target_head = new_head_sha
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| self.current_head_sha())
            .ok_or_else(|| {
                BrokerError::Core(CoreError::InvalidConfig(
                    "cannot determine HEAD commit SHA for start_fix_round".to_owned(),
                ))
            })?;

        // 1. Validate transition on a cloned state BEFORE mutating run.db or disk.
        let (mut next_state, recorded_snap) = {
            let guard = self.lock_store()?;
            let state = guard.load_council_state()?.ok_or_else(|| {
                BrokerError::Core(CoreError::InvalidConfig(
                    "no active council evaluation in this run; start council first".to_owned(),
                ))
            })?;
            let snap = guard.get_meta(COUNCIL_SNAPSHOT_PATH_META_KEY)?;
            (state, snap)
        };
        let prev_head = next_state.head_sha.clone();
        let dispatch = next_state.start_fix_round(target_head)?;
        self.check_fix_round_regression_test(&prev_head, &dispatch.head_sha)?;

        // 2. Refresh the existing blind snapshot IN PLACE (fail before persisting state if git/IO fails).
        let snap_dir = self.resolve_active_blind_snapshot_dir(
            recorded_snap.as_deref(),
            &dispatch.target_judges,
            &dispatch.head_sha,
        )?;
        let base_sha = self.base_sha()?.filter(|s| !s.trim().is_empty());
        let check_results = self.council_check_results(&dispatch.head_sha);
        let refreshed = crate::adapters::council::refresh_blind_snapshot_with_artifacts_in_place(
            self.repo_root(),
            base_sha.as_deref(),
            &dispatch.head_sha,
            &snap_dir,
            check_results.as_deref(),
        )
        .map_err(|err| BrokerError::Core(CoreError::InvalidConfig(err.to_string())))?;

        // 3. Persist updated state + snapshot path atomically ONLY after the refreshed snapshot exists on disk.
        {
            let guard = self.lock_store()?;
            guard.atomically(|store| -> Result<(), BrokerError> {
                store.set_meta(
                    COUNCIL_SNAPSHOT_PATH_META_KEY,
                    &refreshed.root.to_string_lossy(),
                )?;
                store.save_council_state(&next_state)?;
                Ok(())
            })?;
        }

        // 4. Notify ONLY the raising judges (propagating any board post error).
        let has_diff_artifact = refreshed.root.join(".council-diff/DIFF.patch").is_file();
        let diff_note = match (has_diff_artifact, base_sha.as_deref()) {
            (true, Some(base)) => format!(
                " (refreshed `.council-diff/CHANGED_FILES.txt` and `.council-diff/DIFF.patch` for `{base}..{}`)",
                dispatch.head_sha
            ),
            _ => String::new(),
        };
        for (judge_id, finding_ids) in &dispatch.target_judges {
            let msg = format!(
                "@{judge_id} Fix Round {} landed at `{}` (your blind snapshot workspace has been refreshed in place{diff_note}) — perform narrow `fix_verify` ONLY for your surviving P0/P1 finding(s): [{}]. Submit via `council_submit{{stage:\"fix_verify\", judge_id:\"{judge_id}\", fix_round:{}, items:[...]}}`.",
                dispatch.fix_round,
                dispatch.head_sha,
                finding_ids.join(", "),
                dispatch.fix_round
            );
            self.post_message(actor, Some("main"), &msg)?;
        }

        Ok(dispatch)
    }

    /// Coordinator-only explicit downgrade from a 2-judge blind council to a single cross-family
    /// reviewer (used after owner confirms `EscalateSingleFamily`). Records the justification in
    /// `run.db`, posts a transparent `[fyi]` audit line on `#main`, and sets `council_override = false`.
    pub fn downgrade_council_to_single_reviewer(
        &self,
        actor: &MemberName,
        reason: &str,
    ) -> Result<serde_json::Value, BrokerError> {
        if !actor.is_coordinator() {
            return Err(council_denied(
                actor,
                "only @coordinator may downgrade the 2-judge council to a single reviewer"
                    .to_owned(),
            ));
        }
        let trimmed = reason.trim();
        if trimmed.chars().count() < crate::core::completion::MIN_GATE_OVERRIDE_LEN {
            return Err(BrokerError::Core(CoreError::InvalidConfig(format!(
                "council downgrade reason must be at least {} characters",
                crate::core::completion::MIN_GATE_OVERRIDE_LEN
            ))));
        }
        {
            let guard = self.lock_store()?;
            guard.atomically(|store| -> Result<(), BrokerError> {
                if let Some(existing) = store.load_council_state()? {
                    let decision = existing.evaluate_gate(true);
                    let outage_on_pending = matches!(
                        decision,
                        crate::core::council::CouncilGateDecision::Pending { .. }
                    ) && store
                        .get_meta(COUNCIL_SINGLE_FAMILY_ESCALATED_META_KEY)?
                        .is_some();
                    if !matches!(
                        decision,
                        crate::core::council::CouncilGateDecision::EscalateToOwner { .. }
                    ) && !outage_on_pending
                    {
                        return Err(council_denied(
                            actor,
                            "cannot downgrade an active council before remediation is exhausted; finish the council or bounded fix rounds first, and only downgrade after `escalate_to_owner` (or a `Pending` council single-family provider outage escalation) with owner approval".to_owned(),
                        ));
                    }
                }
                store.set_meta(COUNCIL_DOWNGRADE_REASON_META_KEY, trimmed)?;
                let encoded = serde_json::to_string(&Some(false))?;
                store.set_meta(COUNCIL_OVERRIDE_META_KEY, &encoded)?;
                store.delete_meta(COUNCIL_SINGLE_FAMILY_ESCALATED_META_KEY)?;
                store.delete_meta("council_state")?;
                store.clear_council_tables()?;
                Ok(())
            })?;
        }
        if let Err(err) = self.retire_council_judges_except(&[]) {
            tracing::warn!(error = %err, "could not retire blind council judges after downgrade");
        }
        self.cleanup_blind_council_snapshot();
        let audit_msg = format!(
            "[fyi] 2-judge blind council explicitly downgraded to single cross-family reviewer: {trimmed}"
        );
        self.post_message(actor, Some("main"), &audit_msg)?;
        Ok(serde_json::json!({
            "status": "downgraded",
            "stage": "downgrade",
            "reason": trimmed,
        }))
    }

    /// Removes the temporary out-of-repo blind snapshot directory created for this run, if any.
    pub fn cleanup_blind_council_snapshot(&self) {
        let recorded = self
            .lock_store()
            .ok()
            .and_then(|g| g.get_meta(COUNCIL_SNAPSHOT_PATH_META_KEY).ok().flatten());
        let Some(raw_path) = recorded else {
            return;
        };
        let path = PathBuf::from(&raw_path);
        let expected_root = std::env::temp_dir().join("swarm-runner-council-snapshots");
        let canon_expected =
            crate::adapters::platform::canonicalize(&expected_root).unwrap_or(expected_root);
        let canon_path =
            crate::adapters::platform::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if canon_path.starts_with(&canon_expected) && canon_path != canon_expected {
            let _ = std::fs::remove_dir_all(&path);
        }
    }

    fn resolve_active_blind_snapshot_dir(
        &self,
        recorded_snap: Option<&str>,
        target_judges: &BTreeMap<String, Vec<String>>,
        head_sha: &str,
    ) -> Result<PathBuf, BrokerError> {
        let canon_repo = crate::adapters::platform::canonicalize(self.repo_root())
            .unwrap_or_else(|_| self.repo_root().to_path_buf());
        let is_outside_repo = |p: &Path| {
            let canon_p =
                crate::adapters::platform::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            !canon_p.starts_with(&canon_repo)
        };
        if let Some(raw) = recorded_snap {
            let p = PathBuf::from(raw);
            if is_outside_repo(&p) {
                return Ok(p);
            }
        }
        for judge_id in target_judges.keys() {
            if let Ok(member_name) = MemberName::parse_any(judge_id)
                && let Ok(ws) = self.member_workspace_path(&member_name)
                && is_outside_repo(&ws)
            {
                return Ok(ws);
            }
        }
        let short = &head_sha[..head_sha.len().min(12)];
        crate::adapters::council::allocate_blind_snapshot_dir(
            self.repo_root(),
            self.run_dir(),
            short,
        )
        .map_err(|err| BrokerError::Core(CoreError::InvalidConfig(err.to_string())))
    }

    fn is_council_explicit(&self) -> bool {
        use crate::core::jev::{DecisionSource, ReviewGateMode};
        if let Ok(Some(ov)) = self.get_council_override() {
            return ov;
        }
        self.get_jev_launch_plan().ok().flatten().is_some_and(|p| {
            p.review_gate_source == DecisionSource::ExplicitOverride
                && p.review_gate == ReviewGateMode::TwoJudgeCouncil
        })
    }

    fn collect_ticket_reviewer_families(
        &self,
    ) -> Result<Vec<crate::core::providers::ModelFamily>, BrokerError> {
        use crate::core::council::is_council_judge_identity;
        use crate::core::providers::classify_model_family;

        let members = self.list_members()?;
        let rev_default = self.models_config().resolve(RoleId::Reviewer);
        let mut families = Vec::new();
        for m in members {
            if m.role != RoleId::Reviewer
                || is_council_judge_identity(m.name.as_str())
                || crate::core::council::is_spec_challenger_name(m.name.as_str())
            {
                continue;
            }
            let provider = self
                .models_config()
                .configured_target_for_member(&rev_default, &m.model)
                .map_or_else(|| rev_default.provider.clone(), |t| t.provider);
            let fam = classify_model_family(&provider, &m.model);
            if !families.contains(&fam) {
                families.push(fam);
            }
        }
        Ok(families)
    }

    fn escalate_single_family_council(
        &self,
        actor: &MemberName,
        single_candidate: &crate::core::council::CouncilJudgeSpec,
        family: &crate::core::providers::ModelFamily,
        reason: &str,
    ) -> Result<serde_json::Value, BrokerError> {
        let details = format!(
            "{reason} Only 1 healthy family ({family:?} via {}/{}) is available. Connect a second distinct provider family, or confirm downgrading this run to a single cross-family reviewer so @coordinator can run `council_submit{{stage:\"downgrade\", reason:\"<owner approval>\"}}`.",
            single_candidate.provider, single_candidate.model
        );
        let esc = self.request_escalation(
            actor,
            crate::core::escalation::EscalationCategory::ExternalActionRequired,
            "2-judge council found only 1 healthy model family; confirm single-reviewer downgrade",
            Some(&details),
            Some("main"),
        )?;
        self.lock_store()?
            .set_meta(COUNCIL_SINGLE_FAMILY_ESCALATED_META_KEY, "true")?;
        Ok(serde_json::json!({
            "status": "escalated",
            "stage": "start",
            "outcome": "escalate_single_family",
            "family": family,
            "single_candidate": single_candidate,
            "reason": reason,
            "escalation_post_seq": esc.post_seq,
        }))
    }

    /// Starts a council attempt on `head_sha`: snapshot, judges, council state. On a restart it
    /// then retires the earlier attempt's judges and removes the earlier snapshot.
    ///
    /// A start that fails part-way changes nothing. When adding a judge fails after others were
    /// added (a store error on the second judge, say), every judge this call added is marked
    /// killed, the new snapshot directory is removed, and the earlier attempt stays exactly as it
    /// was: the same saved `CouncilState`, its judges still live, its snapshot directory and
    /// recorded snapshot path still in place. So the earlier judges are retired, the earlier
    /// snapshot removed and the new state and snapshot path saved only after every new judge
    /// exists.
    fn spawn_ready_blind_council(
        &self,
        actor: &MemberName,
        head_sha: &str,
        judges: &[crate::core::council::CouncilJudgeSpec],
    ) -> Result<serde_json::Value, BrokerError> {
        let rubric = crate::adapters::packs_loader::resolve_council_rubric(
            self.repo_root(),
            self.models_config().council.rubric_path.as_deref(),
        )
        .map_err(|err| BrokerError::Core(CoreError::InvalidConfig(err.to_string())))?;
        let expected_judges = self.next_council_judge_ids(judges.len())?;
        let state = crate::core::council::CouncilState::new(
            head_sha.to_owned(),
            self.models_config().council.max_fix_rounds,
            expected_judges.clone(),
        )?;

        let short = &head_sha[..head_sha.len().min(12)];
        let snap_dir = crate::adapters::council::allocate_blind_snapshot_dir(
            self.repo_root(),
            self.run_dir(),
            short,
        )
        .map_err(|err| BrokerError::Core(CoreError::InvalidConfig(err.to_string())))?;
        let base_sha = self.base_sha()?.filter(|s| !s.trim().is_empty());
        let check_results = self.council_check_results(head_sha);
        let snap = crate::adapters::council::materialize_blind_snapshot_with_artifacts(
            self.repo_root(),
            base_sha.as_deref(),
            head_sha,
            &snap_dir,
            check_results.as_deref(),
        )
        .map_err(|err| BrokerError::Core(CoreError::InvalidConfig(err.to_string())))?;
        let new_snap_str = snap.root.to_string_lossy().into_owned();

        let has_diff_artifact = snap.root.join(".council-diff/DIFF.patch").is_file();
        let diff_range_line = match (has_diff_artifact, base_sha.as_deref()) {
            (true, Some(base)) => format!(
                "Reviewing commit range `{base}..{head_sha}`.\n\
                 Inspect `.council-diff/CHANGED_FILES.txt`, `.council-diff/DIFF_STAT.txt` and `.council-diff/DIFF.patch` to see the exact `base..HEAD` delta; `.council-diff/base/` holds changed files as they were at the base commit, and `.council-diff/CHECK_RESULTS.txt` (when present) the checks recorded on HEAD."
            ),
            _ => format!("Reviewing commit `{head_sha}`."),
        };

        // 1. Add every new judge; undo the ones added if any fails.
        let mut spawned = Vec::with_capacity(judges.len());
        let mut added_names: Vec<String> = Vec::with_capacity(judges.len());
        let rollback = |added: &[String], err: BrokerError| {
            if let Err(kill_err) = self.kill_council_members(added) {
                tracing::warn!(error = %kill_err, "could not retire judges of a failed council start");
            }
            remove_council_snapshot_path(&new_snap_str);
            err
        };
        for (judge_id, spec) in expected_judges.iter().zip(judges) {
            let family = crate::core::providers::classify_model_family(&spec.provider, &spec.model);
            let brief = format!(
                "You are blind council judge `{judge_id}` (family `{family:?}`).\n\
                 {diff_range_line}\n\
                 Your workspace is a read-only `.swarm/`-free snapshot. Perform read-only static inspection ONLY (do not run heavy builds; Hard Gates already ran on HEAD).\n\
                 Audit both the implementation and newly added tests directly against the repository's authoritative specs and contracts — treat implementation and tests as untrusted claims, never as ground truth.\n\
                 Submit your structured Stage 1 evaluation via `council_submit{{stage:\"judge\", judge_id:\"{judge_id}\", ...}}`; every P0/P1 finding needs `trigger_scenario` and `root_cause`.\n\n\
                 {}",
                rubric.content
            );
            let added = self
                .add_council_judge_worker(actor, judge_id, &spec.model, &snap.root, &brief)
                .map_err(|err| rollback(&added_names, err))?;
            added_names.push(added.name.as_str().to_owned());
            spawned.push(serde_json::json!({
                "judge_id": added.name,
                "model": added.model,
                "provider": spec.provider,
                "family": family,
                "workspace_path": added.workspace_path,
                "brief_seq": added.brief_seq,
            }));
        }

        // 2. Every judge exists: atomically clear prior tables and save the new snapshot path + state.
        let prior_snapshot = self
            .commit_launched_council(&new_snap_str, &state)
            .map_err(|err| rollback(&added_names, err))?;

        // 3. Retire the earlier attempt's judges and remove its snapshot.
        if let Err(err) = self.retire_council_judges_except(&expected_judges) {
            tracing::warn!(error = %err, "could not retire the earlier council judges");
        }
        if let Some(old) = prior_snapshot.filter(|old| *old != new_snap_str) {
            remove_council_snapshot_path(&old);
        }

        Ok(serde_json::json!({
            "status": "started",
            "stage": "start",
            "head_sha": head_sha,
            "snapshot_path": snap.root,
            "rubric_source": rubric.source,
            "judges": spawned,
        }))
    }

    fn commit_launched_council(
        &self,
        new_snap_str: &str,
        state: &crate::core::council::CouncilState,
    ) -> Result<Option<String>, BrokerError> {
        let guard = self.lock_store()?;
        guard.atomically(|store| -> Result<Option<String>, BrokerError> {
            let prior = store.get_meta(COUNCIL_SNAPSHOT_PATH_META_KEY)?;
            store.clear_council_tables()?;
            let downgraded = store
                .get_meta(COUNCIL_OVERRIDE_META_KEY)?
                .and_then(|raw| serde_json::from_str::<Option<bool>>(&raw).ok())
                .flatten()
                == Some(false);
            if downgraded {
                store.delete_meta(COUNCIL_OVERRIDE_META_KEY)?;
            }
            store.set_meta(COUNCIL_SNAPSHOT_PATH_META_KEY, new_snap_str)?;
            store.delete_meta(COUNCIL_SINGLE_FAMILY_ESCALATED_META_KEY)?;
            store.save_council_state(state)?;
            Ok(prior)
        })
    }

    /// Validates caller identity/role separation, applies a typed [`crate::core::council::CouncilSubmitPayload`]
    /// to the active council state machine, and persists the updated state atomically in `run.db`.
    pub fn submit_council(
        &self,
        actor: &MemberName,
        payload: crate::core::council::CouncilSubmitPayload,
    ) -> Result<serde_json::Value, BrokerError> {
        let actor_role = self.member_role(actor)?;
        self.check_council_submitter_live(actor)?;
        // Git and member lookups for a trace audit run before the store lock is taken.
        let changed_files = if matches!(
            payload,
            crate::core::council::CouncilSubmitPayload::TraceAudit(_)
        ) {
            self.check_trace_audit_actor(actor)?;
            self.council_changed_files()?
        } else {
            Vec::new()
        };
        let guard = self.lock_store()?;
        let mut state = guard.load_council_state()?.ok_or_else(|| {
            BrokerError::Core(CoreError::InvalidConfig(
                "no active council evaluation in this run; call start_council first".to_owned(),
            ))
        })?;
        let payload_copy = payload.clone();
        let response =
            apply_council_submission(&mut state, actor, actor_role, payload, &changed_files)?;
        let now = chrono::Utc::now().to_rfc3339();
        let round_id = format!("r{}", state.fix_round + 1);
        guard.atomically(|store| -> Result<(), BrokerError> {
            store.save_council_state(&state)?;
            match &payload_copy {
                crate::core::council::CouncilSubmitPayload::Judge(sub) => {
                    store.record_council_judge_event(&crate::core::council::CouncilJudgeEvent {
                        round_id: round_id.clone(),
                        stage: "judge".to_owned(),
                        head_sha: state.head_sha.clone(),
                        judge_id: sub.judge_id.clone(),
                        payload: payload_copy.clone(),
                        recorded_at_utc: now.clone(),
                    })?;
                }
                crate::core::council::CouncilSubmitPayload::TraceAudit(audit) => {
                    store.record_council_triage_in_tx(
                        &round_id,
                        &state.head_sha,
                        &audit.entries,
                    )?;
                }
                crate::core::council::CouncilSubmitPayload::Appeal(appeal) => {
                    store.record_council_judge_event(&crate::core::council::CouncilJudgeEvent {
                        round_id: round_id.clone(),
                        stage: "appeal".to_owned(),
                        head_sha: state.head_sha.clone(),
                        judge_id: appeal.judge_id.clone(),
                        payload: payload_copy.clone(),
                        recorded_at_utc: now.clone(),
                    })?;
                }
                crate::core::council::CouncilSubmitPayload::FixVerify(fv) => {
                    store.record_council_judge_event(&crate::core::council::CouncilJudgeEvent {
                        round_id: round_id.clone(),
                        stage: "fix_verify".to_owned(),
                        head_sha: state.head_sha.clone(),
                        judge_id: fv.judge_id.clone(),
                        payload: payload_copy.clone(),
                        recorded_at_utc: now.clone(),
                    })?;
                }
            }
            let ledger: VerificationLedger = store
                .get_meta(LEDGER_META_KEY)?
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
            let hard_gates_passed = ledger
                .passed_full_check_commits()
                .iter()
                .any(|sha| sha == &state.head_sha);
            let summary = state.to_run_summary(hard_gates_passed);
            let round_status = summary
                .rounds
                .last()
                .map_or_else(|| "pending".to_owned(), |r| r.status.clone());
            store.record_council_round(&crate::core::council::CouncilRoundRecord {
                round_id,
                head_sha: state.head_sha.clone(),
                fix_round: state.fix_round,
                hard_gates_passed,
                status: round_status,
                created_at_utc: now,
                summary,
            })?;
            Ok(())
        })?;
        drop(guard);
        self.record_council_member_answered(actor);
        self.post_council_auto_wakeup(&payload_copy, &state, &response);
        Ok(response)
    }

    /// Persists the resolved `t=0` Jev launch plan into `run.db`.
    pub fn set_jev_launch_plan(
        &self,
        plan: &crate::core::jev::ResolvedLaunchPlan,
    ) -> Result<(), BrokerError> {
        let encoded = serde_json::to_string(plan)?;
        let guard = self.lock_store()?;
        guard.set_meta(JEV_LAUNCH_PLAN_META_KEY, &encoded)?;
        Ok(())
    }

    /// Loads the persisted `t=0` Jev launch plan from `run.db`, if present.
    pub fn get_jev_launch_plan(
        &self,
    ) -> Result<Option<crate::core::jev::ResolvedLaunchPlan>, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(JEV_LAUNCH_PLAN_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).ok()),
            None => Ok(None),
        }
    }

    /// Records whether Jev classification was explicitly disabled for this run (`--no-jev`, etc.).
    pub fn set_jev_disabled(&self, disabled: bool) -> Result<(), BrokerError> {
        let encoded = serde_json::to_string(&disabled)?;
        let guard = self.lock_store()?;
        guard.set_meta(JEV_DISABLED_META_KEY, &encoded)?;
        Ok(())
    }

    /// Returns whether Jev classification was explicitly disabled for this run.
    pub fn is_jev_disabled(&self) -> Result<bool, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(JEV_DISABLED_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or(false)),
            None => Ok(false),
        }
    }

    /// Builds the compact Jev status summary for `plan.json` and `verify{action:"status"}`, or
    /// `None` when no Jev receipts or launch plan have been recorded.
    pub fn jev_status_summary(
        &self,
    ) -> Result<Option<crate::core::jev::JevStatusSummary>, BrokerError> {
        let receipts = self.get_jev_receipts()?;
        let launch_plan = self.get_jev_launch_plan()?;
        if receipts.is_empty() && launch_plan.is_none() {
            return Ok(None);
        }
        let (policy, _) = crate::adapters::jev::load_repo_jev_config(self.repo_root());
        Ok(Some(crate::core::jev::summarize_jev_receipts(
            &receipts,
            policy.confidence_threshold,
            launch_plan,
        )))
    }

    /// The run's tickets: the stored list, else the implicit single ticket `t1`.
    pub fn get_tickets(&self) -> Result<Vec<Ticket>, BrokerError> {
        let mode = self.get_workflow_mode()?;
        Self::tickets_in(&*self.lock_store()?, mode)
    }

    /// Explicitly stored tickets for this run, or empty for legacy pre-Batch runs.
    pub fn stored_tickets(&self) -> Result<Vec<Ticket>, BrokerError> {
        let guard = self.lock_store()?;
        Ok(match guard.get_meta(TICKETS_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw)?,
            None => Vec::new(),
        })
    }

    /// Returns `true` if `@coordinator` has posted `[done]` on `#main`, scanning all pages
    /// without advancing any member's `last_read_seq`.
    pub fn has_coordinator_done(&self) -> Result<bool, BrokerError> {
        let guard = self.lock_store()?;
        let mut since = Seq::ZERO;
        loop {
            let page = guard.read_posts(since, Some("main"), 500)?;
            if page
                .iter()
                .any(|p| p.sender.is_coordinator() && p.signals.is_done())
            {
                return Ok(true);
            }
            let Some(last) = page.last() else {
                return Ok(false);
            };
            if page.len() < 500 {
                return Ok(false);
            }
            since = last.seq;
        }
    }

    pub(super) fn tickets_in(
        store: &BoardStore,
        mode: WorkflowMode,
    ) -> Result<Vec<Ticket>, BrokerError> {
        Ok(match store.get_meta(TICKETS_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw)?,
            None => vec![Ticket::new(IMPLICIT_TICKET_ID, "", mode, Vec::new())],
        })
    }

    /// The stored tickets with `member` put on `ticket` (see [`assign_member`]), not saved.
    pub(super) fn tickets_with(
        store: &BoardStore,
        mode: WorkflowMode,
        ticket: Option<&str>,
        member: &MemberName,
        role: RoleId,
    ) -> Result<Vec<Ticket>, BrokerError> {
        let mut tickets = Self::tickets_in(store, mode)?;
        assign_member(&mut tickets, ticket, member, role)?;
        Ok(tickets)
    }

    /// Replaces the run's tickets; a campaign seeds one per brief at launch.
    pub fn set_tickets(&self, tickets: &[Ticket]) -> Result<(), BrokerError> {
        Self::save_tickets_in(&*self.lock_store()?, tickets)
    }

    /// Atomically appends a single ticket to the run's stored tickets under the store lock so
    /// concurrent worker ticket transitions (`builders`, `reviewers`, `merged_sha`) are preserved.
    pub fn append_ticket(&self, ticket: Ticket) -> Result<Vec<Ticket>, BrokerError> {
        let guard = self.lock_store()?;
        let mode = match guard.get_meta(WORKFLOW_MODE_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).unwrap_or(WorkflowMode::Standard),
            None => WorkflowMode::Standard,
        };
        let mut tickets = Self::tickets_in(&guard, mode)?;
        if tickets.iter().any(|existing| existing.id == ticket.id) {
            return Err(BrokerError::Core(CoreError::InvalidConfig(format!(
                "ticket '{}' already exists in this run",
                ticket.id
            ))));
        }
        tickets.push(ticket);
        Self::save_tickets_in(&guard, &tickets)?;
        Ok(tickets)
    }

    pub(super) fn save_tickets_in(
        store: &BoardStore,
        tickets: &[Ticket],
    ) -> Result<(), BrokerError> {
        store.set_meta(TICKETS_META_KEY, &serde_json::to_string(tickets)?)?;
        Ok(())
    }

    /// Reads, changes and saves the ledger under one store lock. With a reviewer per ticket,
    /// checks and sign-offs finish at the same moment, and a separate read and write loses one.
    pub(super) fn update_verification_ledger(
        &self,
        change: impl FnOnce(&mut VerificationLedger),
    ) -> Result<(), BrokerError> {
        let guard = self.lock_store()?;
        let mut ledger: VerificationLedger = match guard.get_meta(LEDGER_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            None => VerificationLedger::default(),
        };
        change(&mut ledger);
        guard.set_meta(LEDGER_META_KEY, &serde_json::to_string(&ledger)?)?;
        Ok(())
    }

    /// Current `HEAD` commit SHA of the repository root, or `None` outside a git repository.
    pub fn current_head_sha(&self) -> Option<String> {
        git::worktree_head_sha(self.repo_root())
    }

    /// `clean_commit`: the checked tree was exactly commit `head` for the whole check.
    pub(super) fn record_check_outcome(
        &self,
        actor: &MemberName,
        passed: bool,
        head: Option<&str>,
        mode: CheckMode,
        clean_commit: bool,
        on_repo_root: bool,
    ) {
        let runner_role = self.member_role(actor).unwrap_or(RoleId::Coordinator);
        let summary = match (mode, passed) {
            (CheckMode::Full, true) => "Full check passed",
            (CheckMode::Full, false) => "Full check failed",
            (CheckMode::Fast, true) => "Fast check passed",
            (CheckMode::Fast, false) => "Fast check failed",
        }
        .to_owned();
        let record = ProofRecord {
            kind: ProofKind::FullCheck,
            commit_sha: head.map(ToOwned::to_owned),
            runner: actor.clone(),
            runner_role,
            passed,
            summary,
            recorded_at_utc: Utc::now().to_rfc3339(),
            detail: ProofDetail::FullCheck {
                mode,
                clean_commit,
                on_repo_root,
            },
        };
        let _ = self.update_verification_ledger(|ledger| ledger.record(record));
    }

    pub fn record_visual_qa_outcome(
        &self,
        passed: bool,
        screenshots: Vec<String>,
        _smoke_passed: bool,
    ) {
        let runner =
            MemberName::parse_any("visual-critic").unwrap_or_else(|_| MemberName::coordinator());
        self.record_visual_qa_outcome_by(
            self.current_head_sha(),
            runner,
            RoleId::VisualCritic,
            passed,
            screenshots,
        );
    }

    /// Records a [`ProofKind::VisualQa`] proof anchored to `commit_sha` and attributed to `runner`.
    pub fn record_visual_qa_outcome_by(
        &self,
        commit_sha: Option<String>,
        runner: MemberName,
        runner_role: RoleId,
        passed: bool,
        screenshots: Vec<String>,
    ) {
        if let Ok(guard) = self.lock_store() {
            let _ = Self::record_visual_qa_in(
                &guard,
                commit_sha,
                runner,
                runner_role,
                passed,
                screenshots,
            );
        }
    }

    /// Appends a [`ProofKind::VisualQa`] [`ProofRecord`] through a store the caller already
    /// holds, so it shares the caller's transaction. An error reaches the caller.
    pub(super) fn record_visual_qa_in(
        store: &BoardStore,
        commit_sha: Option<String>,
        runner: MemberName,
        runner_role: RoleId,
        passed: bool,
        screenshots: Vec<String>,
    ) -> Result<(), BrokerError> {
        let mut ledger: VerificationLedger = match store.get_meta(LEDGER_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            None => VerificationLedger::default(),
        };
        let summary = if passed {
            format!("Visual QA passed ({} screenshot(s))", screenshots.len())
        } else {
            "Visual QA failed or invalidated".to_owned()
        };
        ledger.record(ProofRecord {
            kind: ProofKind::VisualQa,
            commit_sha,
            runner,
            runner_role,
            passed,
            summary,
            recorded_at_utc: Utc::now().to_rfc3339(),
            detail: ProofDetail::VisualQa { screenshots },
        });
        store.set_meta(LEDGER_META_KEY, &serde_json::to_string(&ledger)?)?;
        Ok(())
    }

    /// Executes a locked PDD spec's `build_command` / `test_command` in the target workspace and
    /// records a unified [`ProofKind::SpecTests`] (and optional [`ProofKind::MutationCheck`])
    /// [`ProofRecord`] in the verification ledger.
    ///
    /// Enforces independent-verifier role separation and requires the spec to be locked.
    /// If test execution fails, a failing `ProofRecord` is still recorded before returning `Err`.
    pub fn run_spec_tests(
        &self,
        actor: &MemberName,
        spec_id: &str,
        member: Option<&MemberName>,
        mutation_kill_rate_pct: Option<u8>,
    ) -> Result<(PddSpec, ProofRecord), BrokerError> {
        self.run_spec_tests_with_options(actor, spec_id, member, mutation_kill_rate_pct, false)
    }

    /// As [`Self::run_spec_tests`], with an explicit `force` bypass for clean-commit spec-test
    /// caching keyed on `(spec_id, commit_sha, test_cmd_sig)`.
    pub fn run_spec_tests_with_options(
        &self,
        actor: &MemberName,
        spec_id: &str,
        member: Option<&MemberName>,
        mutation_kill_rate_pct: Option<u8>,
        force: bool,
    ) -> Result<(PddSpec, ProofRecord), BrokerError> {
        if let Some(rate) = mutation_kill_rate_pct
            && rate > 100
        {
            return Err(BrokerError::Core(CoreError::InvalidConfig(
                "mutation_kill_rate_pct must be 0..=100".to_owned(),
            )));
        }
        let (role, spec) = self.load_verifier_and_spec(actor, spec_id)?;
        validate_spec_verifier(&spec, actor, role, "run_spec_tests")?;

        let target = self.resolve_spec_test_target(&spec, actor, member)?;
        let workspace = self.live_workspace(
            actor,
            &target,
            "run_spec_tests",
            "running spec tests executes the spec's commands where the built work is, so pass `member` to name a member whose workspace has it",
        )?;
        let clean_commit = self.clean_commit(&workspace);
        let commit_sha = clean_commit.clone().or_else(|| {
            if git::is_git_repo(&workspace) {
                git::head_sha(&workspace).ok()
            } else if workspace == self.repo_root() {
                self.current_head_sha()
            } else {
                None
            }
        });
        let cache_key = clean_commit.as_deref().map(|sha| {
            let cmd_sig = spec_test_command_signature(
                spec.build_command.as_deref(),
                spec.test_command.as_deref(),
            );
            spec_tests_cache_key(&spec.spec_id, sha, &cmd_sig)
        });

        let cache_hit = spec.test_command.is_some()
            && can_read_spec_tests_cache(clean_commit.is_some(), force)
            && cache_key.as_deref().is_some_and(|key| {
                self.lock_store()
                    .ok()
                    .and_then(|guard| guard.get_meta(key).ok().flatten())
                    .as_deref()
                    == Some("pass")
            });

        if !cache_hit && spec.test_command.is_some() {
            if let Err(err) = check_spec_passes(
                actor,
                &target,
                &workspace,
                &spec,
                &self.project_config().cache,
                check_timeout(),
            ) {
                let fail_rec = ProofRecord {
                    kind: ProofKind::SpecTests,
                    commit_sha,
                    runner: actor.clone(),
                    runner_role: role,
                    passed: false,
                    summary: format!("Spec '{}' tests failed: {err}", spec.spec_id),
                    recorded_at_utc: Utc::now().to_rfc3339(),
                    detail: ProofDetail::SpecTests {
                        spec_id: spec.spec_id.clone(),
                        target_member: Some(target),
                        command: spec.test_command.clone(),
                    },
                };
                let _ = self.update_verification_ledger(|ledger| ledger.record(fail_rec));
                return Err(err);
            }
            let still_clean =
                clean_commit.is_some() && self.clean_commit(&workspace) == clean_commit;
            if can_write_spec_tests_cache(still_clean, true)
                && let Some(key) = cache_key.as_deref()
                && let Ok(guard) = self.lock_store()
            {
                let _ = guard.set_meta(key, "pass");
            }
        }

        let proof = self.record_spec_test_pass_proofs(
            actor,
            role,
            &spec,
            target,
            commit_sha,
            mutation_kill_rate_pct,
        )?;
        Ok((spec, proof))
    }

    fn record_spec_test_pass_proofs(
        &self,
        actor: &MemberName,
        role: RoleId,
        spec: &PddSpec,
        target: MemberName,
        commit_sha: Option<String>,
        mutation_kill_rate_pct: Option<u8>,
    ) -> Result<ProofRecord, BrokerError> {
        let now = Utc::now().to_rfc3339();
        let proof = ProofRecord {
            kind: ProofKind::SpecTests,
            commit_sha: commit_sha.clone(),
            runner: actor.clone(),
            runner_role: role,
            passed: true,
            summary: format!("Spec '{}' tests passed", spec.spec_id),
            recorded_at_utc: now.clone(),
            detail: ProofDetail::SpecTests {
                spec_id: spec.spec_id.clone(),
                target_member: Some(target),
                command: spec.test_command.clone(),
            },
        };
        let mutation_proof = mutation_kill_rate_pct.map(|rate| {
            let passed = spec
                .tier
                .min_mutation_kill_rate()
                .is_none_or(|min| rate >= min);
            ProofRecord {
                kind: ProofKind::MutationCheck,
                commit_sha,
                runner: actor.clone(),
                runner_role: role,
                passed,
                summary: format!("Spec '{}' mutation kill rate {rate}%", spec.spec_id),
                recorded_at_utc: now,
                detail: ProofDetail::MutationCheck {
                    spec_id: spec.spec_id.clone(),
                    kill_rate_pct: rate,
                },
            }
        });
        self.update_verification_ledger(|ledger| {
            ledger.record(proof.clone());
            if let Some(m_rec) = mutation_proof {
                ledger.record(m_rec);
            }
        })?;
        Ok(proof)
    }

    /// Thin compatibility shim for legacy `pdd{action:"record_verification"}` callers.
    pub fn record_pdd_verification(
        &self,
        actor: &MemberName,
        spec_id: &str,
        args: &LegacyPddVerificationArgs,
    ) -> Result<PddSpec, BrokerError> {
        self.record_pdd_verification_in(actor, spec_id, args, None)
    }

    /// As [`Self::record_pdd_verification`], with an optional target `member` workspace.
    ///
    /// Forwards `l1_pass == Some(true)` (and optional `mutation_kill_rate_pct`) to
    /// [`Self::run_spec_tests`]; records a failing [`ProofKind::SpecTests`] record when
    /// `l1_pass == Some(false)`.
    pub fn record_pdd_verification_in(
        &self,
        actor: &MemberName,
        spec_id: &str,
        args: &LegacyPddVerificationArgs,
        member: Option<&MemberName>,
    ) -> Result<PddSpec, BrokerError> {
        if args.l1_pass == Some(true) {
            return self
                .run_spec_tests(actor, spec_id, member, args.mutation_kill_rate_pct)
                .map(|(spec, _)| spec);
        }
        if let Some(rate) = args.mutation_kill_rate_pct
            && rate > 100
        {
            return Err(BrokerError::Core(CoreError::InvalidConfig(
                "mutation_kill_rate_pct must be 0..=100".to_owned(),
            )));
        }
        let (role, spec) = self.load_verifier_and_spec(actor, spec_id)?;
        validate_spec_verifier(&spec, actor, role, "record_verification")?;
        let target = self.resolve_spec_test_target(&spec, actor, member)?;
        let commit_sha = self
            .member_workspace_path(&target)
            .ok()
            .filter(|ws| git::is_git_repo(ws))
            .and_then(|ws| git::head_sha(&ws).ok())
            .or_else(|| self.current_head_sha());
        let now = Utc::now().to_rfc3339();
        let fail_rec = (args.l1_pass == Some(false)).then(|| ProofRecord {
            kind: ProofKind::SpecTests,
            commit_sha: commit_sha.clone(),
            runner: actor.clone(),
            runner_role: role,
            passed: false,
            summary: format!("Spec '{}' reported failing", spec.spec_id),
            recorded_at_utc: now.clone(),
            detail: ProofDetail::SpecTests {
                spec_id: spec.spec_id.clone(),
                target_member: Some(target),
                command: spec.test_command.clone(),
            },
        });
        let mutation_rec = args.mutation_kill_rate_pct.map(|rate| {
            let passed = spec
                .tier
                .min_mutation_kill_rate()
                .is_none_or(|min| rate >= min);
            ProofRecord {
                kind: ProofKind::MutationCheck,
                commit_sha,
                runner: actor.clone(),
                runner_role: role,
                passed,
                summary: format!("Spec '{}' mutation kill rate {rate}%", spec.spec_id),
                recorded_at_utc: now,
                detail: ProofDetail::MutationCheck {
                    spec_id: spec.spec_id.clone(),
                    kill_rate_pct: rate,
                },
            }
        });
        if fail_rec.is_some() || mutation_rec.is_some() {
            self.update_verification_ledger(|ledger| {
                if let Some(rec) = fail_rec {
                    ledger.record(rec);
                }
                if let Some(rec) = mutation_rec {
                    ledger.record(rec);
                }
            })?;
        }
        Ok(spec)
    }

    /// Records standalone executed blast-radius safety proofs in the unified verification ledger.
    pub fn record_blast_radius(
        &self,
        actor: &MemberName,
        whole_run: bool,
        proofs: Vec<SafetyProof>,
        summary: Option<&str>,
    ) -> Result<ProofRecord, BrokerError> {
        if proofs.is_empty() {
            return Err(BrokerError::Core(CoreError::InvalidConfig(
                "blast-radius proof requires at least one safety proof entry".to_owned(),
            )));
        }
        validate_safety_proofs(&proofs)?;
        let proofs: Vec<SafetyProof> = proofs
            .into_iter()
            .map(|p| SafetyProof {
                surface: p.surface.trim().to_owned(),
                safety_fact: p.safety_fact.trim().to_owned(),
                proof_step: p.proof_step,
                command: p.command.trim().to_owned(),
                exit_code: p.exit_code,
                observed: p.observed.trim().to_owned(),
            })
            .collect();
        let role = self.member_role(actor)?;
        if !is_independent_qa_role(role) || role == RoleId::Builder {
            return Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: actor.as_str().to_owned(),
                action: "record_blast_radius",
                reason: format!(
                    "role '{}' cannot record blast-radius safety proofs; must be qa, reviewer, visual-critic, or formal-verifier",
                    role.as_str()
                ),
            }));
        }
        let commit_sha = self.current_head_sha();
        let passed = has_passing_step4_proof(&proofs);
        let scope = if whole_run { "whole-run" } else { "scoped" };
        let summary = summary
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || {
                    if passed {
                        format!(
                            "{} {scope} blast-radius safety proof(s) recorded (Step-4 passing)",
                            proofs.len()
                        )
                    } else {
                        format!(
                            "{} {scope} blast-radius safety proof(s) recorded (no passing Step-4 proof)",
                            proofs.len()
                        )
                    }
                },
                ToOwned::to_owned,
            );
        let record = ProofRecord {
            kind: ProofKind::BlastRadius,
            commit_sha,
            runner: actor.clone(),
            runner_role: role,
            passed,
            summary,
            recorded_at_utc: Utc::now().to_rfc3339(),
            detail: ProofDetail::BlastRadius { proofs },
        };
        self.update_verification_ledger(|ledger| ledger.record(record.clone()))?;
        Ok(record)
    }

    fn load_verifier_and_spec(
        &self,
        actor: &MemberName,
        spec_id: &str,
    ) -> Result<(RoleId, PddSpec), BrokerError> {
        let guard = self.lock_store()?;
        let role = guard
            .get_member(actor)?
            .ok_or_else(|| CoreError::MemberNotFound {
                name: actor.clone(),
            })?
            .role;
        let spec = guard
            .get_pdd_spec(spec_id)?
            .ok_or_else(|| CoreError::PddSpecNotFound {
                spec_id: spec_id.to_owned(),
            })?;
        Ok((role, spec))
    }

    fn resolve_spec_test_target(
        &self,
        spec: &PddSpec,
        actor: &MemberName,
        member: Option<&MemberName>,
    ) -> Result<MemberName, BrokerError> {
        if let Some(m) = member {
            return Ok(m.clone());
        }
        let [only] = spec.assigned_builders.as_slice() else {
            return Ok(actor.clone());
        };
        let live_unmerged = self.lock_store()?.get_member(only)?.is_some_and(|m| {
            if m.state == MemberState::Killed {
                return false;
            }
            if !git::is_git_repo(self.repo_root()) {
                return true;
            }
            let ws = Path::new(&m.workspace_path);
            match git::head_sha(ws) {
                Ok(tip) => !git::is_ancestor(self.repo_root(), &tip, "HEAD"),
                // Missing/removed worktree: keep targeting `only` so `live_workspace`
                // refuses explicitly instead of silently swapping in the repo root.
                Err(_) => true,
            }
        });
        Ok(if live_unmerged {
            only.clone()
        } else {
            actor.clone()
        })
    }

    /// Records an independent sign-off of `member`'s branch tip, or of the whole run at the repo
    /// root's HEAD. The broker reads the commit itself. In a builder's own worktree it refuses
    /// an approval while changes are uncommitted and runs the full check there first (a cached
    /// pass costs nothing).
    /// Without `member` it signs the run's only live builder; with several it signs the whole
    /// run, which only a verifier on no ticket (or on the run's only ticket) may do.
    /// An approval then runs the merge queue ([`Self::merge_ready`]).
    pub fn record_qa_signoff(
        &self,
        actor: &MemberName,
        member: Option<&MemberName>,
        approved: bool,
        summary: &str,
        evidence: &str,
        checks_run: Vec<String>,
    ) -> Result<QaSignOff, BrokerError> {
        self.record_signoff_and_merge(
            actor, member, false, approved, summary, evidence, checks_run,
        )
        .map(|(signoff, _)| signoff)
    }

    /// As [`Self::record_qa_signoff`]; `whole_run` signs the whole run at the repo root's HEAD
    /// however many builders are live. Also returns what the merge queue did after an approval
    /// (`None` after a rejection, or when the queue could not run: the sign-off stands anyway).
    #[allow(
        clippy::too_many_arguments,
        reason = "the sign-off's fields as the tool takes them"
    )]
    pub fn record_signoff_and_merge(
        &self,
        actor: &MemberName,
        member: Option<&MemberName>,
        whole_run: bool,
        approved: bool,
        summary: &str,
        evidence: &str,
        checks_run: Vec<String>,
    ) -> Result<(QaSignOff, Option<MergeReport>), BrokerError> {
        self.record_signoff_with_proofs(
            actor,
            member,
            whole_run,
            approved,
            summary,
            evidence,
            checks_run,
            Vec::new(),
        )
    }

    /// As [`Self::record_signoff_and_merge`], attaching validated blast-radius [`SafetyProof`]
    /// records to the persisted [`QaSignOff`].
    #[allow(
        clippy::too_many_arguments,
        reason = "the sign-off's fields plus attached safety proofs as the tool takes them"
    )]
    pub fn record_signoff_with_proofs(
        &self,
        actor: &MemberName,
        member: Option<&MemberName>,
        whole_run: bool,
        approved: bool,
        summary: &str,
        evidence: &str,
        checks_run: Vec<String>,
        safety_proofs: Vec<SafetyProof>,
    ) -> Result<(QaSignOff, Option<MergeReport>), BrokerError> {
        self.record_signoff_with_findings(
            actor,
            member,
            whole_run,
            approved,
            summary,
            evidence,
            checks_run,
            safety_proofs,
            Vec::new(),
        )
    }

    /// As [`Self::record_signoff_with_proofs`], keeping the review's structured `findings` on
    /// the sign-off: the returned [`QaSignOff`] carries them, and so does the sign-off that
    /// `verify{action:"status"}` lists afterwards.
    #[allow(
        clippy::too_many_arguments,
        reason = "the sign-off's fields, safety proofs and findings as the tool takes them"
    )]
    pub fn record_signoff_with_findings(
        &self,
        actor: &MemberName,
        member: Option<&MemberName>,
        whole_run: bool,
        approved: bool,
        summary: &str,
        evidence: &str,
        checks_run: Vec<String>,
        safety_proofs: Vec<SafetyProof>,
        findings: Vec<crate::core::completion::ReviewFinding>,
    ) -> Result<(QaSignOff, Option<MergeReport>), BrokerError> {
        if summary.trim().is_empty() {
            return Err(BrokerError::Core(CoreError::InvalidConfig(
                "QA sign-off summary must not be empty".to_owned(),
            )));
        }
        validate_safety_proofs(&safety_proofs)?;
        let safety_proofs: Vec<SafetyProof> = safety_proofs
            .into_iter()
            .map(|p| SafetyProof {
                surface: p.surface.trim().to_owned(),
                safety_fact: p.safety_fact.trim().to_owned(),
                proof_step: p.proof_step,
                command: p.command.trim().to_owned(),
                exit_code: p.exit_code,
                observed: p.observed.trim().to_owned(),
            })
            .collect();
        let refuse = |reason: String| signoff_refused(actor, reason);
        let actor_role = self.member_role(actor)?;
        if !is_independent_qa_role(actor_role) {
            return Err(refuse(format!(
                "role '{}' cannot record independent QA sign-off; must be qa, reviewer, formal-verifier, or visual-critic",
                actor_role.as_str()
            )));
        }
        let tickets = self.get_tickets()?;
        let builder = self.signoff_builder(actor, member, whole_run, &tickets)?;
        // The whole run is signed where the coordinator works: the repo root.
        let target = builder.clone().unwrap_or_else(MemberName::coordinator);
        let workspace = self.live_workspace(
            actor,
            &target,
            "record_signoff",
            "a sign-off is of the commit checked out there",
        )?;
        let commit = if git::is_git_repo(&workspace) {
            Some(git::head_sha(&workspace)?)
        } else {
            None
        };
        // ponytail: only a worktree the harness made is held to "committed and checked". The repo
        // root is the owner's own checkout, where their uncommitted files cannot be told from the
        // run's; there the gate's full check on HEAD applies as before. Record the root's state
        // at run start if a root sign-off ever needs the same rule.
        if approved && workspace != self.repo_root() {
            self.check_builder_commit(actor, &target, &workspace, commit.as_deref())?;
        }
        let now = Utc::now().to_rfc3339();
        let ticket = builder
            .as_ref()
            .and_then(|b| ticket_of(&tickets, b))
            .map(|t| t.id.clone());
        let signoff_record = ProofRecord {
            kind: ProofKind::ReviewSignOff,
            commit_sha: commit.clone(),
            runner: actor.clone(),
            runner_role: actor_role,
            passed: approved,
            summary: summary.trim().to_owned(),
            recorded_at_utc: now.clone(),
            detail: ProofDetail::ReviewSignOff {
                builder,
                ticket,
                evidence: evidence.trim().to_owned(),
                checks_run,
            },
        };
        let blast_record = (!safety_proofs.is_empty()).then(|| ProofRecord {
            kind: ProofKind::BlastRadius,
            commit_sha: commit,
            runner: actor.clone(),
            runner_role: actor_role,
            passed: approved && has_passing_step4_proof(&safety_proofs),
            summary: format!(
                "{} blast-radius safety proof(s) attached to sign-off",
                safety_proofs.len()
            ),
            recorded_at_utc: now,
            detail: ProofDetail::BlastRadius {
                proofs: safety_proofs.clone(),
            },
        });
        self.update_verification_ledger(|ledger| {
            ledger.record(signoff_record.clone());
            if let Some(blast) = blast_record {
                ledger.record(blast);
            }
            ledger.attach_findings(&signoff_record, findings.clone());
        })?;
        let mut signoff = signoff_record.to_qa_signoff(safety_proofs).ok_or_else(|| {
            BrokerError::Core(CoreError::InvalidConfig(
                "failed to project ReviewSignOff ProofRecord".to_owned(),
            ))
        })?;
        signoff.findings = findings;
        // A merge that fails or waits never fails the sign-off. A whole-run approval makes no
        // builder ready, and a merge after it would move HEAD off the commit just approved.
        let merged = (approved && !whole_run)
            .then(|| self.merge_ready().ok())
            .flatten();
        Ok((signoff, merged))
    }

    /// Appends a persistent verification pack run to the unified ledger as [`ProofKind::VerificationPack`].
    pub fn record_verification_pack_run(
        &self,
        run: VerificationPackRun,
    ) -> Result<(), BrokerError> {
        let runner = run
            .runner
            .as_deref()
            .and_then(|r| MemberName::parse_any(r).ok())
            .unwrap_or_else(MemberName::coordinator);
        let role = self.member_role(&runner).unwrap_or(RoleId::Qa);
        self.record_verification_pack_run_by(&runner, role, run)
    }

    /// Appends a persistent verification pack run attributed to `actor` and `role`.
    pub fn record_verification_pack_run_by(
        &self,
        actor: &MemberName,
        role: RoleId,
        run: VerificationPackRun,
    ) -> Result<(), BrokerError> {
        let passed = run.passed
            && run.doctor_passed
            && run.teardown_clean
            && run.git_clean
            && run.leaked_processes == 0;
        let recorded_at_utc = if run.recorded_at_utc.is_empty() {
            Utc::now().to_rfc3339()
        } else {
            run.recorded_at_utc.clone()
        };
        let record = ProofRecord {
            kind: ProofKind::VerificationPack,
            commit_sha: run.head_sha.clone(),
            runner: actor.clone(),
            runner_role: role,
            passed,
            summary: run.summary.clone(),
            recorded_at_utc,
            detail: ProofDetail::VerificationPack { run },
        };
        self.update_verification_ledger(|ledger| ledger.record(record))
    }

    /// Appends a formal TLA+/TLC model-check run to the unified ledger as [`ProofKind::FormalModel`].
    pub fn record_formal_check_run(&self, run: FormalCheckRun) -> Result<(), BrokerError> {
        let runner = run
            .runner
            .as_deref()
            .and_then(|r| MemberName::parse_any(r).ok())
            .unwrap_or_else(MemberName::coordinator);
        let role = self.member_role(&runner).unwrap_or(RoleId::FormalVerifier);
        self.record_formal_check_run_by(&runner, role, run)
    }

    /// Appends a formal TLA+/TLC model-check run attributed to `actor` and `role`.
    pub fn record_formal_check_run_by(
        &self,
        actor: &MemberName,
        role: RoleId,
        run: FormalCheckRun,
    ) -> Result<(), BrokerError> {
        let passed = run.is_passing();
        let summary = format!(
            "{} ({} distinct, {} generated, {} errors, falsified={}, arrows={})",
            run.spec_path,
            run.distinct_states,
            run.states_generated,
            run.errors,
            run.falsified,
            run.arrow_count
        );
        let recorded_at_utc = if run.recorded_at_utc.is_empty() {
            Utc::now().to_rfc3339()
        } else {
            run.recorded_at_utc.clone()
        };
        let record = ProofRecord {
            kind: ProofKind::FormalModel,
            commit_sha: run.head_sha.clone(),
            runner: actor.clone(),
            runner_role: role,
            passed,
            summary,
            recorded_at_utc,
            detail: ProofDetail::FormalModel { run },
        };
        self.update_verification_ledger(|ledger| ledger.record(record))
    }

    /// Appends a benchmark run to the unified ledger as [`ProofKind::Benchmark`].
    pub fn record_benchmark_run(&self, run: BenchmarkRun) -> Result<(), BrokerError> {
        let runner = run
            .runner
            .as_deref()
            .and_then(|r| MemberName::parse_any(r).ok())
            .unwrap_or_else(MemberName::coordinator);
        let role = self.member_role(&runner).unwrap_or(RoleId::Qa);
        self.record_benchmark_run_by(&runner, role, run)
    }

    /// Appends a benchmark run attributed to `actor` and `role`.
    pub fn record_benchmark_run_by(
        &self,
        actor: &MemberName,
        role: RoleId,
        run: BenchmarkRun,
    ) -> Result<(), BrokerError> {
        let passed = run.satisfies_gate(None);
        let recorded_at_utc = if run.recorded_at_utc.is_empty() {
            Utc::now().to_rfc3339()
        } else {
            run.recorded_at_utc.clone()
        };
        let record = ProofRecord {
            kind: ProofKind::Benchmark,
            commit_sha: run.head_sha.clone(),
            runner: actor.clone(),
            runner_role: role,
            passed,
            summary: run.summary.clone(),
            recorded_at_utc,
            detail: ProofDetail::Benchmark { run },
        };
        self.update_verification_ledger(|ledger| ledger.record(record))
    }

    /// An approval in a builder's own worktree is of a commit: nothing uncommitted before the
    /// full check, the check passes there, and the worktree is still that commit afterwards.
    fn check_builder_commit(
        &self,
        actor: &MemberName,
        target: &MemberName,
        workspace: &Path,
        commit: Option<&str>,
    ) -> Result<(), BrokerError> {
        let refuse = |reason: String| signoff_refused(actor, reason);
        let mut skip = worktree_cache::warmer_links(self.repo_root(), workspace);
        skip.push(".swarm");
        // A check override under `.swarm/jigs` decides what the check runs, so it must be
        // committed like any other change; `git status` hides it when `.swarm` is ignored.
        let uncommitted = || -> Result<Vec<String>, BrokerError> {
            if commit.is_none() {
                return Ok(Vec::new());
            }
            let mut paths = git::uncommitted_paths(workspace, &skip)?;
            if git::has_uncommitted_under(workspace, super::broker_checks::JIG_OVERRIDES) {
                paths.push(".swarm/jigs (a check override counts, even when ignored)".to_owned());
            }
            Ok(paths)
        };
        let before = uncommitted()?;
        if !before.is_empty() {
            return Err(refuse(format!(
                "'@{target}' has uncommitted files in its worktree ({}); an approval is of a commit, so they must be committed first. {CHECK_MADE_FILE_HINT}",
                some_of(&before)
            )));
        }
        // The broker runs the check (not the verifier, whose role may not target others).
        let report = self.run_checks_with_options(
            &MemberName::coordinator(),
            None,
            true,
            Some(target),
            CheckMode::Full,
            false,
        )?;
        if report.status != CheckStatus::Pass {
            let detail = format_check_failure_summary(&report);
            return Err(refuse(format!(
                "the full check fails on '@{target}' at {} ({:?}): {detail}",
                commit.unwrap_or("HEAD"),
                report.status,
            )));
        }
        // ponytail: a change made and undone while the check runs is not seen; check a clean
        // export of the commit if that ever matters.
        if git::head_sha(workspace).ok().as_deref() != commit {
            return Err(refuse(format!(
                "'@{target}' made a new commit while its check ran; sign off again"
            )));
        }
        let after = uncommitted()?;
        if !after.is_empty() {
            return Err(refuse(format!(
                "the worktree of '@{target}' was not the checked commit when the check finished ({}): either '@{target}' changed it while its check ran, or the check creates these files. {CHECK_MADE_FILE_HINT} Then sign off again.",
                some_of(&after)
            )));
        }
        Ok(())
    }

    /// The builder a sign-off by `actor` is of: `member`, else the run's only live builder; `None`
    /// (always with `whole_run`) signs the whole run.
    fn signoff_builder(
        &self,
        actor: &MemberName,
        member: Option<&MemberName>,
        whole_run: bool,
        tickets: &[Ticket],
    ) -> Result<Option<MemberName>, BrokerError> {
        let refuse = |reason: String| signoff_refused(actor, reason);
        if whole_run && member.is_some() {
            return Err(refuse(
                "pass either `member` (a builder) or `whole_run:true`, not both".to_owned(),
            ));
        }
        let live_builders: Vec<MemberName> = self
            .list_members()?
            .into_iter()
            .filter(|m| m.role == RoleId::Builder && m.state != MemberState::Killed)
            .map(|m| m.name)
            .collect();
        let builder = match (member, live_builders.as_slice()) {
            (Some(m), _) if live_builders.contains(m) => Some(m.clone()),
            (Some(m), _) => {
                return Err(refuse(format!(
                    "'@{m}' is not a live builder on this run; sign off a builder"
                )));
            }
            (None, [only]) if !whole_run => Some(only.clone()),
            (None, _) => None,
        };
        let own_ticket = ticket_of(tickets, actor).map(|t| t.id.clone());
        match &builder {
            Some(b) if !may_sign(tickets, actor, b) => {
                return Err(refuse(format!(
                    "you review ticket {}, and '@{b}' is not one of its builders",
                    own_ticket.as_deref().unwrap_or("?")
                )));
            }
            None if own_ticket.is_some() && tickets.len() > 1 => {
                return Err(refuse(
                    "pass `member` to name the builder you reviewed; only a verifier on no ticket signs the whole run (`whole_run:true`)"
                        .to_owned(),
                ));
            }
            _ => {}
        }
        Ok(builder)
    }

    /// Each builder's branch tip, and whether the repo root's HEAD contains it.
    pub(super) fn builder_tips(&self) -> Result<Vec<BuilderTip>, BrokerError> {
        let head = git::worktree_head_sha(self.repo_root());
        let is_git = head.is_some() || git::is_git_repo(self.repo_root());
        let members = self.list_members()?;
        Ok(self.builder_tips_for_head(&members, is_git, head.as_deref()))
    }

    /// [`Self::builder_tips`] of `members`, which are in a git repository when `is_git` is set.
    pub(super) fn builder_tips_from(
        &self,
        members: &[MemberRecord],
        is_git: bool,
    ) -> Vec<BuilderTip> {
        self.builder_tips_on(members, is_git, "HEAD")
    }

    /// Each builder's branch tip, and whether `target` in the repo root contains it.
    pub(super) fn builder_tips_on(
        &self,
        members: &[MemberRecord],
        is_git: bool,
        target: &str,
    ) -> Vec<BuilderTip> {
        self.builder_tips_resolved(members, is_git, target, None)
    }

    /// Each builder's branch tip, and whether `main_head` (already probed from the repo root)
    /// contains it, avoiding redundant `rev-parse HEAD` spawns.
    pub(super) fn builder_tips_for_head(
        &self,
        members: &[MemberRecord],
        is_git: bool,
        main_head: Option<&str>,
    ) -> Vec<BuilderTip> {
        self.builder_tips_resolved(members, is_git, main_head.unwrap_or("HEAD"), main_head)
    }

    fn builder_tips_resolved(
        &self,
        members: &[MemberRecord],
        is_git: bool,
        target: &str,
        root_head: Option<&str>,
    ) -> Vec<BuilderTip> {
        let builders: Vec<&MemberRecord> = members
            .iter()
            .filter(|m| m.role == RoleId::Builder)
            .collect();
        if builders.is_empty() {
            return Vec::new();
        }
        if !is_git {
            return builders
                .into_iter()
                .map(|m| BuilderTip {
                    name: m.name.clone(),
                    live: m.state != MemberState::Killed,
                    tip: None,
                    merged: true,
                })
                .collect();
        }
        let root = self.repo_root();
        let canon_root =
            crate::adapters::platform::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let has_separate_worktree = builders.iter().any(|m| {
            let ws = Path::new(&m.workspace_path);
            ws.is_dir()
                && ws != root
                && crate::adapters::platform::canonicalize(ws).map_or(true, |c| c != canon_root)
        });
        let wt_heads = if has_separate_worktree || root_head.is_none() {
            git::list_worktree_heads(root).ok()
        } else {
            None
        };
        let resolved_target: Option<&str> = if git::is_full_hex_sha(target) {
            Some(target)
        } else if target == "HEAD" {
            root_head.or_else(|| {
                wt_heads
                    .as_ref()
                    .and_then(|map| map.get(&canon_root))
                    .and_then(Option::as_deref)
            })
        } else {
            None
        };
        let effective_target = resolved_target.unwrap_or(target);

        builders
            .into_iter()
            .map(|m| {
                let ws = Path::new(&m.workspace_path);
                let tip = resolve_builder_tip(ws, &canon_root, root_head, wt_heads.as_ref());
                let merged = tip.as_deref().is_some_and(|t| {
                    resolved_target == Some(t) || self.cached_is_ancestor(t, effective_target)
                });
                BuilderTip {
                    name: m.name.clone(),
                    live: m.state != MemberState::Killed,
                    tip,
                    merged,
                }
            })
            .collect()
    }

    /// Evaluates the mechanical completion gate over current broker, git, PDD, and QA state.
    pub fn evaluate_completion_gate(
        &self,
        override_reason: Option<&str>,
    ) -> Result<CompletionGateResult, BrokerError> {
        Ok(self.evaluate_completion_gate_with_head(override_reason)?.1)
    }

    /// Evaluates the mechanical completion gate and also returns the freshly probed `HEAD` SHA
    /// from the same `git status` call so callers (such as `GET /board`) avoid a second spawn.
    pub fn evaluate_completion_gate_with_head(
        &self,
        override_reason: Option<&str>,
    ) -> Result<(Option<String>, CompletionGateResult), BrokerError> {
        let snap = self.load_gate_store_snapshot()?;
        Ok(self.evaluate_completion_gate_from_snapshot(&snap, override_reason))
    }

    /// Reads all board snapshot fields under a single SQLite store lock and evaluates the
    /// completion gate from that snapshot, avoiding duplicate store locks and git probes.
    pub(crate) fn board_snapshot_data(&self) -> Result<BoardSnapshotData, BrokerError> {
        let (channels, posts, title, snap, council, jev_receipts) = {
            let guard = self.lock_store()?;
            let channels = guard.list_channels()?;
            let head = guard.head_seq()?.as_u64();
            let since = Seq(head.saturating_sub(500));
            let posts = guard.read_posts(since, Some("*"), 500)?;
            let title = guard.get_meta("title")?;
            let snap = Self::read_gate_store_snapshot(&guard)?;
            let council = guard.load_council_summary()?;
            let jev_receipts = guard.list_jev_receipts()?;
            (channels, posts, title, snap, council, jev_receipts)
        };
        let (head_sha, completion_gate) = self.evaluate_completion_gate_from_snapshot(&snap, None);
        let jev = if jev_receipts.is_empty() && snap.jev_launch_plan.is_none() {
            None
        } else {
            let (policy, _) = crate::adapters::jev::load_repo_jev_config(self.repo_root());
            Some(crate::core::jev::summarize_jev_receipts(
                &jev_receipts,
                policy.confidence_threshold,
                snap.jev_launch_plan,
            ))
        };
        Ok(BoardSnapshotData {
            members: snap.members,
            channels,
            posts,
            specs: snap.specs,
            title,
            workflow_mode: snap.workflow_mode,
            proof_tier: snap.proof_tier,
            ledger: snap.ledger,
            head_sha,
            completion_gate,
            council,
            jev,
        })
    }

    fn load_gate_store_snapshot(&self) -> Result<GateStoreSnapshot, BrokerError> {
        let guard = self.lock_store()?;
        Self::read_gate_store_snapshot(&guard)
    }

    fn read_gate_store_snapshot(guard: &BoardStore) -> Result<GateStoreSnapshot, BrokerError> {
        let workflow_mode = match guard.get_meta(WORKFLOW_MODE_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).unwrap_or(WorkflowMode::Standard),
            None => WorkflowMode::Standard,
        };
        let proof_tier = guard.get_proof_tier()?;
        let ledger = match guard.get_meta(LEDGER_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            None => VerificationLedger::default(),
        };
        let specs = guard.list_pdd_specs()?;
        let members = guard.list_members()?;
        let base_sha = guard.get_meta("base_sha")?;
        let tickets = Self::tickets_in(guard, workflow_mode)?;
        let benchmark_required = match guard.get_meta(BENCHMARK_REQUIRED_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).unwrap_or(false),
            None => false,
        };
        let visual_waiver = match guard.get_meta(VISUAL_WAIVER_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).ok(),
            None => None,
        };
        let council_state = guard.load_council_state()?;
        let jev_launch_plan = match guard.get_meta(JEV_LAUNCH_PLAN_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).ok(),
            None => None,
        };
        let council_override = match guard.get_meta(COUNCIL_OVERRIDE_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).unwrap_or(None),
            None => None,
        };
        Ok(GateStoreSnapshot {
            workflow_mode,
            proof_tier,
            ledger,
            specs,
            members,
            base_sha,
            tickets,
            benchmark_required,
            visual_waiver,
            council_state,
            jev_launch_plan,
            council_override,
        })
    }

    /// The council's gate decision at the current `HEAD` (`None` when no council is active or
    /// required) and the active council state, evaluated as the completion gate does.
    pub(crate) fn council_gate_view(
        &self,
    ) -> Result<
        (
            Option<crate::core::council::CouncilState>,
            Option<crate::core::council::CouncilGateDecision>,
        ),
        BrokerError,
    > {
        let snap = self.load_gate_store_snapshot()?;
        let (_, _, decision) = self.evaluate_gate_and_council(&snap, None);
        Ok((snap.council_state, decision))
    }

    fn evaluate_completion_gate_from_snapshot(
        &self,
        snap: &GateStoreSnapshot,
        override_reason: Option<&str>,
    ) -> (Option<String>, CompletionGateResult) {
        let (head, gate, _) = self.evaluate_gate_and_council(snap, override_reason);
        (head, gate)
    }

    fn evaluate_gate_and_council(
        &self,
        snap: &GateStoreSnapshot,
        override_reason: Option<&str>,
    ) -> (
        Option<String>,
        CompletionGateResult,
        Option<crate::core::council::CouncilGateDecision>,
    ) {
        let has_builders = snap.members.iter().any(|m| m.role == RoleId::Builder);
        let (
            current_head_sha,
            changed_files,
            formal_files_changed,
            bench_files_changed,
            unreviewed,
            builders,
        ) = self.probe_gate_git_state(snap);

        let frontend_ui_active = has_ui_profile(&self.project_config().project.domains);
        let ui_files_changed = changed_files.iter().any(|p| is_ui_file(p));
        let pack_names: Vec<String> =
            crate::adapters::verify_pack::discover_verification_packs(self.repo_root())
                .into_iter()
                .map(|p| p.name)
                .collect();
        let benchmark_names: Vec<String> =
            crate::adapters::benchmark::discover_benchmarks(self.repo_root())
                .into_iter()
                .map(|b| b.name)
                .collect();
        let benchmark_opt_in = self.project_config().project.benchmarks || snap.benchmark_required;

        let tickets: Vec<TicketGateStatus> = snap
            .tickets
            .iter()
            .map(|t| TicketGateStatus {
                id: t.id.clone(),
                has_builder: !t.builders.is_empty(),
                merged: t.merged_sha.is_some(),
            })
            .collect();
        let min_mutation_kill_rate = self
            .project_config()
            .project
            .mutation_testing
            .then(|| snap.proof_tier.min_mutation_kill_rate())
            .flatten();

        let eval_with = |council_gate: Option<&crate::core::council::CouncilGateDecision>,
                         override_arg: Option<&str>| {
            evaluate_completion_gate(&CompletionGateContext {
                workflow_mode: snap.workflow_mode,
                proof_tier: snap.proof_tier,
                current_head_sha: current_head_sha.as_deref(),
                changed_files_count: changed_files.len(),
                has_builders,
                builders: &builders,
                tickets: &tickets,
                specs: &snap.specs,
                ledger: &snap.ledger,
                frontend_ui_active,
                ui_files_changed,
                visual_waiver: snap.visual_waiver.as_ref(),
                formal_files_changed,
                override_reason: override_arg,
                min_mutation_kill_rate,
                unreviewed_commits: &unreviewed,
                discovered_verification_packs: &pack_names,
                bench_files_changed,
                benchmark_opt_in,
                discovered_benchmarks: &benchmark_names,
                council_gate,
            })
        };

        let decision = self.resolve_council_gate_decision(
            snap,
            current_head_sha.as_deref(),
            has_builders || !changed_files.is_empty(),
            || eval_with(None, None).passed,
        );
        let gate = eval_with(decision.as_ref(), override_reason);
        (current_head_sha, gate, decision)
    }

    fn resolve_council_gate_decision(
        &self,
        snap: &GateStoreSnapshot,
        current_head_sha: Option<&str>,
        has_work: bool,
        base_gate_passed: impl FnOnce() -> bool,
    ) -> Option<crate::core::council::CouncilGateDecision> {
        use crate::core::council::{
            CouncilGateDecision, CouncilTriggerDecision, resolve_council_trigger,
        };

        if snap.council_override == Some(false) {
            return None;
        }
        if let Some(ref council_state) = snap.council_state {
            let decision = if current_head_sha.is_some_and(|head| head != council_state.head_sha) {
                CouncilGateDecision::Pending {
                    reason: format!(
                        "Active council evaluation is anchored to {}, not current HEAD.",
                        council_state.head_sha
                    ),
                }
            } else {
                council_state.evaluate_gate(base_gate_passed())
            };
            return Some(decision);
        }
        if !has_work {
            return None;
        }
        let trigger_input =
            council_trigger_input_from_snapshot(snap, self.models_config().council.enabled);
        match resolve_council_trigger(&trigger_input) {
            CouncilTriggerDecision::TwoJudgeCouncil { reason, .. } => {
                Some(CouncilGateDecision::Pending {
                    reason: format!(
                        "2-judge blind council required ({reason}) but not started; run `council_submit{{stage:\"start\"}}` (or, with owner approval when only 1 provider family is available, `council_submit{{stage:\"downgrade\", reason:\"...\"}}`)."
                    ),
                })
            }
            CouncilTriggerDecision::SingleCrossFamilyReviewer { .. } => None,
        }
    }

    fn probe_gate_git_state(
        &self,
        snap: &GateStoreSnapshot,
    ) -> (
        Option<String>,
        Vec<String>,
        bool,
        bool,
        Vec<String>,
        Vec<BuilderTip>,
    ) {
        let Ok(probe) = git::probe_repo_status(self.repo_root()) else {
            let builders = self.builder_tips_for_head(&snap.members, false, None);
            return (None, Vec::new(), false, false, Vec::new(), builders);
        };
        let head = probe.head_sha;
        let builders = self.builder_tips_for_head(&snap.members, true, head.as_deref());
        let raw_changed = match (snap.base_sha.as_deref(), head.as_deref()) {
            (Some(base), Some(head_sha)) if git::is_full_hex_sha(base) => {
                let mut combined = BTreeSet::new();
                if base != head_sha
                    && let Ok(committed) = self.cached_committed_diff_files(base, head_sha)
                {
                    combined.extend(committed);
                }
                combined.extend(probe.working_tree_files);
                combined.into_iter().collect()
            }
            (Some(base), _) => git::changed_files_since(self.repo_root(), base).unwrap_or_default(),
            (None, Some(_)) => probe.working_tree_files,
            (None, None) => Vec::new(),
        };
        let formal_changed = raw_changed.iter().any(|p| is_formal_model_file(p));
        let bench_changed = raw_changed.iter().any(|p| is_benchmark_file(p));
        let changed: Vec<String> = raw_changed
            .into_iter()
            .filter(|p| {
                let norm = p.replace('\\', "/");
                let norm = norm.trim_start_matches("./");
                norm != ".swarm" && !norm.starts_with(".swarm/")
            })
            .collect();
        let unreviewed = match (head.as_deref(), snap.base_sha.as_deref()) {
            (Some(head_sha), Some(base)) if head_sha == base => Vec::new(),
            (Some(head_sha), Some(base)) => {
                self.unreviewed_commits(base, head_sha, &snap.ledger, &builders)
            }
            _ => Vec::new(),
        };
        (
            head,
            changed,
            formal_changed,
            bench_changed,
            unreviewed,
            builders,
        )
    }

    /// Commits in `base..head` that no standing approval covers (see [`approved_commits`]) and
    /// that are not merge commits the merge queue made. If git cannot list them, HEAD itself is
    /// reported; an approval at HEAD covers everything.
    pub(super) fn unreviewed_commits(
        &self,
        base: &str,
        head: &str,
        ledger: &VerificationLedger,
        builders: &[BuilderTip],
    ) -> Vec<String> {
        let covered = approved_commits(ledger, builders);
        if covered.iter().any(|c| c == head) {
            return Vec::new();
        }
        let Ok(commits) = self.cached_commits_between(base, head) else {
            return vec![head.to_owned()];
        };
        commits
            .into_iter()
            .filter(|sha| {
                !ledger.queue_merges.contains(sha)
                    && !covered
                        .iter()
                        .any(|tip| sha == tip || self.cached_is_ancestor(sha, tip))
            })
            .collect()
    }

    /// Posts a board message, enforcing the hard completion gate when `@coordinator` attempts
    /// to emit an unaddressed terminal `[done]` post.
    pub fn post_message_with_gate(
        &self,
        sender: &MemberName,
        channel: Option<&str>,
        text: &str,
        override_gate_reason: Option<&str>,
    ) -> Result<BoardPost, BrokerError> {
        let signals = parse_post_signals(text);
        let is_terminal_done = sender.is_coordinator()
            && signals.is_done()
            && signals.member_mentions.is_empty()
            && !signals.mentions_all;

        if !is_terminal_done {
            return self.post_message(sender, channel, text);
        }

        // Hold the batch lifecycle lock across gate evaluation and posting so a mid-run
        // ticket add cannot interleave between checking tickets and posting `[done]`.
        let _lifecycle_guard = self.lock_batch_lifecycle()?;
        let mut gate = self.evaluate_completion_gate(override_gate_reason)?;
        let mut auto_pack_failures = Vec::new();
        if !gate.passed
            && !gate.blockers.is_empty()
            && gate
                .blockers
                .iter()
                .all(|b| b.code == "verification_pack_required")
        {
            auto_pack_failures = self.auto_run_missing_verification_packs()?;
            gate = self.evaluate_completion_gate(override_gate_reason)?;
        }
        if !gate.passed {
            let mut reasons: Vec<String> = gate
                .blockers
                .iter()
                .map(|b| format!("- [{}] {}: {}", b.code, b.title, b.detail))
                .collect();
            for detail in auto_pack_failures {
                reasons.push(format!(
                    "- [verification_pack_failed] Broker auto-verify failed: {detail}"
                ));
            }
            return Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: sender.as_str().to_owned(),
                action: "close_swarm",
                reason: format!(
                    "Completion gate blocked terminal [done]:\n{}\nResolve the gate(s) above. Pass `override_gate_reason` (>= 10 chars) only for a gate that cannot apply to this run (for example, the work lives in another repository); the owner is shown that reason.",
                    reasons.join("\n")
                ),
            }));
        }

        let mut final_text = if let Some(reason) = gate.override_reason {
            let _ = self.update_verification_ledger(|ledger| {
                ledger.gate_override_reason = Some(reason.clone());
            });
            format!("{}\n\n[gate-override: {reason}]", text.trim())
        } else {
            text.to_owned()
        };

        let secrets: Vec<String> =
            crate::adapters::secrets::load_secret_env_map(&self.effective_hub_home())
                .into_values()
                .collect();
        if let Ok(Some(council)) = self.get_council_summary() {
            let md = crate::core::council::format_council_pr_summary(&council, &secrets);
            if !md.is_empty() {
                final_text.push_str("\n\n");
                final_text.push_str(&md);
            }
        }
        if let Ok(Some(jev)) = self.jev_status_summary() {
            let md = crate::core::jev::format_jev_pr_summary(&jev, &secrets);
            if !md.is_empty() {
                final_text.push_str("\n\n");
                final_text.push_str(&md);
            }
        }

        let post = self.post_message(sender, channel, &final_text)?;
        self.cleanup_blind_council_snapshot();
        self.cleanup_spec_council_snapshots();
        Ok(post)
    }

    /// Deterministically executes all discovered `.swarm/verify/*/ctl` packs that are missing a
    /// clean `target="all"` pass on `HEAD` at $0 extra `@qa` LLM turns, recording each run as
    /// [`ProofKind::VerificationPack`] in the unified verification ledger.
    fn auto_run_missing_verification_packs(&self) -> Result<Vec<String>, BrokerError> {
        let pack_names: Vec<String> = discover_verification_packs(self.repo_root())
            .into_iter()
            .map(|p| p.name)
            .collect();
        if pack_names.is_empty() {
            return Ok(Vec::new());
        }
        let current_head = self.current_head_sha();
        let existing_runs = self.get_verification_ledger()?.verification_pack_runs();
        let status = evaluate_pack_runs(&pack_names, &existing_runs, current_head.as_deref());
        if status.missing_packs.is_empty() {
            return Ok(Vec::new());
        }

        let broker_runner =
            MemberName::parse_any("broker").unwrap_or_else(|_| MemberName::coordinator());
        let repo_root = self.repo_root().to_path_buf();
        let run_dir = self.run_dir().to_path_buf();

        off_async_threads(|| {
            let mut failures = Vec::new();
            for pack_name in status.missing_packs {
                let res = run_verification_pack(VerifyPackRunOptions {
                    repo_root: repo_root.clone(),
                    run_dir: run_dir.clone(),
                    pack_name: pack_name.clone(),
                    target: "all".to_owned(),
                    seed: None,
                    runner: Some(broker_runner.as_str().to_owned()),
                });
                match res {
                    Ok(run) => {
                        let satisfied = run.satisfies_gate(current_head.as_deref());
                        let summary = run.summary.clone();
                        self.record_verification_pack_run_by(
                            &broker_runner,
                            RoleId::Coordinator,
                            run,
                        )?;
                        if !satisfied {
                            failures.push(summary);
                        }
                    }
                    Err(err) => {
                        failures.push(format!("pack '{pack_name}' execution error: {err}"));
                    }
                }
            }
            Ok(failures)
        })
    }

    /// Diagnoses whether a non-coordinator worker just ended a turn prematurely (e.g. waiting on a
    /// backgrounded command or parking right after an `[fyi]` status post without `[done]` or an
    /// `@mention` handoff), so the supervisor can auto-continue it immediately instead of waiting
    /// 3–5 minutes for the stall watchdog.
    ///
    /// Role-aware: early-spawned verifiers (`reviewer`, `qa`, `visual-critic`, `formal-verifier`)
    /// with no submitted PDD spec or peer `[done]` handoff to act on park cleanly (`None`) instead
    /// of receiving false builder-style auto-continue nudges.
    pub(crate) fn diagnose_premature_park(
        &self,
        member: &MemberName,
        pre_turn_head_seq: Seq,
        had_activity: bool,
    ) -> Option<PrematureParkReason> {
        if member.is_coordinator()
            || crate::core::council::is_spec_challenger_name(member.as_str())
            || crate::core::council::is_council_judge_identity(member.as_str())
        {
            return None;
        }
        let guard = self.lock_store().ok()?;
        let member_rec = guard.get_member(member).ok()??;
        let head = guard.head_seq().ok()?;
        let since = Seq(head.as_u64().saturating_sub(200));
        let posts = guard.read_posts(since, Some("*"), 200).ok()?;

        let is_verifier = is_independent_qa_role(member_rec.role);
        if is_verifier
            && !Self::verifier_has_actionable_work(&guard, &member_rec, &posts).unwrap_or(false)
        {
            return None;
        }

        let turn_posts: Vec<&BoardPost> = posts
            .iter()
            .filter(|p| p.seq > pre_turn_head_seq && &p.sender == member)
            .collect();

        if turn_posts.is_empty() {
            if !had_activity {
                return None;
            }
            let has_unanswered_assignment = posts.iter().rev().any(|p| {
                !p.signals.is_stall()
                    && (is_verifier || !p.signals.is_done())
                    && !p.signals.informational
                    && member_rec.is_addressed_by(p)
                    && p.seq > member_rec.last_post_seq
            });
            return has_unanswered_assignment.then_some(PrematureParkReason::SilentAfterWork);
        }

        let all_progress_fyi = turn_posts.iter().all(|p| {
            let trimmed = p.text.trim_start();
            let starts_fyi = trimmed
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("[fyi]"));
            (p.signals.informational || starts_fyi)
                && !p.signals.is_done()
                && p.signals.member_mentions.is_empty()
                && !p.signals.mentions_all
        });
        all_progress_fyi.then_some(PrematureParkReason::ProgressFyiOnly)
    }

    /// Returns `true` when a verifier (`reviewer`, `qa`, `visual-critic`, `formal-verifier`) has
    /// actionable verification work to act on: at least one submitted PDD spec, or a peer `[done]`
    /// handoff post (excluding coordinator and read-only scouts) visible to this verifier.
    fn verifier_has_actionable_work(
        store: &BoardStore,
        member: &MemberRecord,
        posts: &[BoardPost],
    ) -> Result<bool, crate::adapters::store::StoreError> {
        if !store.list_pdd_specs()?.is_empty() {
            return Ok(true);
        }
        let scoped_to_ticket_channel = member.channels.iter().any(|ch| !ch.is_main());
        for post in posts.iter().rev() {
            if !post.signals.is_done() || post.sender == member.name || post.sender.is_coordinator()
            {
                continue;
            }
            if scoped_to_ticket_channel
                && !(member.sees_channel(&post.channel) || member.is_addressed_by(post))
            {
                continue;
            }
            let sender_role = store.get_member(&post.sender)?.map(|m| m.role);
            if sender_role != Some(RoleId::Scout) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// What to do about a file that makes a builder's worktree differ from its commit.
const CHECK_MADE_FILE_HINT: &str = "A file the check itself creates comes back when deleted: commit it or add it to .gitignore (the coordinator can let the builder change that path with `swarm{action:\"own\"}`).";

/// Maximum bytes of per-step failing output included in a `record_signoff` refusal.
const SIGNOFF_STEP_TAIL_BYTES: usize = 1200;
/// Maximum tail lines of per-step failing output included in a `record_signoff` refusal.
const SIGNOFF_STEP_TAIL_LINES: usize = 20;

fn bounded_output_tail(text: &str, max_lines: usize, max_bytes: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    let tail_lines = if lines.len() > max_lines {
        lines[lines.len() - max_lines..].join("\n")
    } else {
        trimmed.to_owned()
    };
    if tail_lines.len() <= max_bytes {
        return tail_lines;
    }
    let mut start = tail_lines.len().saturating_sub(max_bytes);
    while !tail_lines.is_char_boundary(start) {
        start += 1;
    }
    format!("...{}", tail_lines[start..].trim_start())
}

/// Concise, bounded failure diagnostic for `check_builder_commit` inside `record_signoff` so
/// verifiers see failing step names + tail output (or static/locked-spec failures) immediately.
fn format_check_failure_summary(report: &CheckSuiteReport) -> String {
    let mut parts = Vec::new();
    if !report.static_findings.is_empty() {
        let items: Vec<String> = report
            .static_findings
            .iter()
            .take(5)
            .map(|f| format!("{:?} {}:{} ({})", f.kind, f.path, f.line, f.message))
            .collect();
        let extra = report.static_findings.len().saturating_sub(5);
        let suffix = if extra > 0 {
            format!(" (+{extra} more)")
        } else {
            String::new()
        };
        parts.push(format!("static finding(s): {}{suffix}", items.join("; ")));
    }
    if !report.locked_spec_violations.is_empty() {
        let items: Vec<&str> = report
            .locked_spec_violations
            .iter()
            .take(5)
            .map(String::as_str)
            .collect();
        let extra = report.locked_spec_violations.len().saturating_sub(5);
        let suffix = if extra > 0 {
            format!(" (+{extra} more)")
        } else {
            String::new()
        };
        parts.push(format!(
            "locked-spec violation(s): {}{suffix}",
            items.join("; ")
        ));
    }
    let failing_steps: Vec<_> = report
        .jig_steps
        .iter()
        .filter(|s| s.status != CheckStatus::Pass)
        .collect();
    if !failing_steps.is_empty() {
        let step_names: Vec<String> = failing_steps
            .iter()
            .map(|s| format!("{} (exit {})", s.name, s.exit_code))
            .collect();
        let mut step_details = Vec::new();
        for step in failing_steps.iter().take(2) {
            let tail = bounded_output_tail(
                &step.output,
                SIGNOFF_STEP_TAIL_LINES,
                SIGNOFF_STEP_TAIL_BYTES,
            );
            if tail.is_empty() {
                step_details.push(format!("{} (exit {})", step.name, step.exit_code));
            } else {
                step_details.push(format!(
                    "{} (exit {}) tail:\n{tail}",
                    step.name, step.exit_code
                ));
            }
        }
        parts.push(format!(
            "failing step(s) [{}]:\n{}",
            step_names.join(", "),
            step_details.join("\n---\n")
        ));
    }
    if parts.is_empty() {
        "check returned non-passing status with no diagnostic details".to_owned()
    } else {
        parts.join("; ")
    }
}

/// Up to five of `paths`, for one error line.
fn some_of(paths: &[String]) -> String {
    let shown = paths
        .iter()
        .take(5)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(5) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn validate_spec_verifier(
    spec: &PddSpec,
    actor: &MemberName,
    role: RoleId,
    action: &'static str,
) -> Result<(), BrokerError> {
    if !is_independent_qa_role(role) {
        return Err(BrokerError::Core(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action,
            reason: format!(
                "role '{}' cannot verify spec '{}'; an independent qa, reviewer, visual-critic, or formal-verifier must",
                role.as_str(),
                spec.spec_id
            ),
        }));
    }
    let mut existing_roles = Vec::new();
    if spec.assigned_builders.contains(actor) {
        existing_roles.push(RoleId::Builder);
    }
    if &spec.author == actor {
        existing_roles.push(RoleId::SpecAuthor);
    }
    validate_role_separation(actor, &existing_roles, role)?;
    if !spec.is_locked() {
        return Err(BrokerError::Core(CoreError::InvalidConfig(format!(
            "PDD spec '{}' must be locked before running spec tests",
            spec.spec_id
        ))));
    }
    Ok(())
}

fn is_formal_model_file(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    norm.starts_with(".swarm/formal/")
        && !norm.starts_with(".swarm/formal/out/")
        && !norm.starts_with(".swarm/formal/states/")
}

fn is_benchmark_file(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    norm.strip_prefix(".swarm/bench/")
        .is_some_and(|rest| !rest.split('/').any(|seg| matches!(seg, "out" | "tmp")))
}

fn council_trigger_input_from_snapshot(
    snap: &GateStoreSnapshot,
    config_enabled: bool,
) -> crate::core::council::CouncilTriggerInput {
    use crate::core::jev::{DecisionSource, ReviewGateMode};

    let merged_ticket_count = snap
        .tickets
        .iter()
        .filter(|t| t.merged_sha.is_some())
        .count();
    let (plan_cli, jev_council) = match snap.jev_launch_plan.as_ref() {
        Some(plan) => match plan.review_gate_source {
            DecisionSource::ExplicitOverride => (
                Some(plan.review_gate == ReviewGateMode::TwoJudgeCouncil),
                None,
            ),
            DecisionSource::JevLocked => (
                None,
                Some(plan.review_gate == ReviewGateMode::TwoJudgeCouncil),
            ),
            DecisionSource::DeterministicDiffTrigger | DecisionSource::DeterministicDefault => {
                (None, None)
            }
        },
        None => (None, None),
    };
    let cli_council = snap.council_override.or(plan_cli);
    crate::core::council::CouncilTriggerInput {
        merged_ticket_count,
        proof_tier: snap.proof_tier,
        cli_council,
        jev_council,
        config_enabled,
        hardened_tier: snap.proof_tier == ProofTier::Formal,
    }
}

/// Probes the provider CLIs for `hub_home` on a helper thread (safe inside a Tokio runtime);
/// `None` when the probe could not run.
pub(super) fn discover_provider_catalog_blocking(
    hub_home: &Path,
) -> Option<crate::core::providers::ProviderCatalog> {
    let hub_owned = hub_home.to_path_buf();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|rt| {
                rt.block_on(crate::adapters::providers::discover_providers_in(
                    &hub_owned,
                ))
            })
    })
    .join()
    .ok()
    .flatten()
}

fn council_denied(actor: &MemberName, reason: String) -> BrokerError {
    BrokerError::Core(CoreError::PermissionDenied {
        actor: actor.as_str().to_owned(),
        action: "council_submit",
        reason,
    })
}

fn ensure_matching_judge_id(
    actor: &MemberName,
    submitted_judge_id: &str,
) -> Result<(), BrokerError> {
    if submitted_judge_id != actor.as_str() {
        return Err(council_denied(
            actor,
            format!(
                "spoofed judge_id '{submitted_judge_id}': authenticated bearer token belongs to '{}'",
                actor.as_str()
            ),
        ));
    }
    Ok(())
}

fn apply_council_submission(
    state: &mut crate::core::council::CouncilState,
    actor: &MemberName,
    actor_role: RoleId,
    payload: crate::core::council::CouncilSubmitPayload,
    changed_files: &[String],
) -> Result<serde_json::Value, BrokerError> {
    use crate::core::council::{CouncilSubmitPayload, is_council_judge_identity};

    let actor_name = actor.as_str();
    let is_judge = is_council_judge_identity(actor_name)
        || state.expected_judges.iter().any(|j| j == actor_name);

    match payload {
        CouncilSubmitPayload::Judge(sub) => {
            ensure_matching_judge_id(actor, &sub.judge_id)?;
            if !is_independent_qa_role(actor_role) {
                return Err(council_denied(
                    actor,
                    format!(
                        "role '{}' cannot submit Stage 1 council judge evaluations",
                        actor_role.as_str()
                    ),
                ));
            }
            state.submit_judge(sub)?;
            Ok(serde_json::json!({
                "status": "accepted",
                "stage": "judge",
                "judge_id": actor_name,
                "submitted_judges": state.judge_submissions.len(),
                "expected_judges": state.expected_judges.len(),
            }))
        }
        CouncilSubmitPayload::TraceAudit(sub) => {
            if is_judge {
                return Err(council_denied(
                    actor,
                    format!(
                        "blind council judge '{actor_name}' may not submit Stage 2 trace_audit"
                    ),
                ));
            }
            if !is_independent_qa_role(actor_role) && !actor.is_coordinator() {
                return Err(council_denied(
                    actor,
                    format!(
                        "role '{}' cannot submit Stage 2 trace_audit",
                        actor_role.as_str()
                    ),
                ));
            }
            let outcome = state.submit_trace_audit_with_changed_files(sub, changed_files)?;
            Ok(serde_json::json!({
                "status": "accepted",
                "stage": "trace_audit",
                "outcome": outcome,
            }))
        }
        CouncilSubmitPayload::Appeal(sub) => {
            ensure_matching_judge_id(actor, &sub.judge_id)?;
            state.submit_appeal(sub)?;
            Ok(serde_json::json!({
                "status": "accepted",
                "stage": "appeal",
                "judge_id": actor_name,
            }))
        }
        CouncilSubmitPayload::FixVerify(sub) => {
            ensure_matching_judge_id(actor, &sub.judge_id)?;
            state.submit_fix_verify(sub)?;
            Ok(serde_json::json!({
                "status": "accepted",
                "stage": "fix_verify",
                "judge_id": actor_name,
                "fix_round": state.fix_round,
            }))
        }
    }
}

fn signoff_refused(actor: &MemberName, reason: String) -> BrokerError {
    BrokerError::Core(CoreError::PermissionDenied {
        actor: actor.as_str().to_owned(),
        action: "record_signoff",
        reason,
    })
}

/// Most of a command's output a refusal quotes; enough to show the failing lines.
const OUTPUT_TAIL_BYTES: usize = 3000;

/// Exit code (`None` on signal termination) and output tail of `command` run in `workspace` via
/// the single `sh` runner; `Err` with `"command could not run ..."` when spawning fails (mapped
/// before [`classify_command_outcome`]) or when stopped at `limit`.
fn run_spec_command(
    command: &str,
    workspace: &Path,
    cache: &CacheConfig,
    limit: Option<Duration>,
) -> Result<(Option<i32>, String), String> {
    let out = run_shell_within_limit(command, workspace, cache, limit)
        .map_err(|e| format!("command could not run (`{command}`): {e}"))?
        .ok_or_else(|| {
            format!(
                "`{command}` did not finish within {}s and was stopped; make it finish faster (or raise SWARM_CHECK_TIMEOUT_SECS) and try again",
                limit.unwrap_or_default().as_secs()
            )
        })?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    let mut start = text.len().saturating_sub(OUTPUT_TAIL_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    Ok((out.status.code(), text[start..].trim().to_owned()))
}

fn format_exit_code(code: Option<i32>) -> String {
    code.map_or_else(|| "none".to_owned(), |c| c.to_string())
}

/// Build/cache output directory names whose untracked files generated during `lock_spec`'s
/// `build_command` / `test_command` are tolerated (while pre-lock dirtiness and tracked-file
/// mutations remain strictly refused).
const LOCK_BUILD_ARTIFACT_DIRS: &[&str] = &[
    ".build",
    "target",
    "build",
    "dist",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".parcel-cache",
    ".vite",
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "DerivedData",
    ".swiftpm",
    "coverage",
    ".nyc_output",
    "out",
];

fn is_build_artifact_path(rel_path: &str) -> bool {
    let trimmed = rel_path.trim_matches('"');
    let norm = trimmed.replace('\\', "/");
    let norm = norm.trim_start_matches("./");
    norm.split('/')
        .any(|seg| LOCK_BUILD_ARTIFACT_DIRS.contains(&seg))
}

fn shell_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn find_cargo_package_dir(workspace: &Path, rel_file: &str) -> Option<PathBuf> {
    let mut cur = workspace.join(rel_file).parent()?.to_path_buf();
    loop {
        if cur.join("Cargo.toml").is_file() {
            return Some(cur);
        }
        if cur == workspace {
            return None;
        }
        if !cur.pop() || !cur.starts_with(workspace) {
            return None;
        }
    }
}

fn parse_cargo_edition(cargo_toml: &Path) -> Option<&'static str> {
    let text = std::fs::read_to_string(cargo_toml).ok()?;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        if lhs.trim() != "edition" {
            continue;
        }
        match rhs.trim().trim_matches('"') {
            "2024" => return Some("2024"),
            "2021" => return Some("2021"),
            "2018" => return Some("2018"),
            "2015" => return Some("2015"),
            _ => {}
        }
    }
    None
}

fn detect_cargo_edition(pkg_dir: &Path, workspace: &Path) -> &'static str {
    parse_cargo_edition(&pkg_dir.join("Cargo.toml"))
        .or_else(|| {
            (pkg_dir != workspace)
                .then(|| parse_cargo_edition(&workspace.join("Cargo.toml")))
                .flatten()
        })
        .unwrap_or("2021")
}

fn is_rust_source_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
}

/// Collects locked `.rs` files in `workspace` grouped by their nearest enclosing Cargo package
/// directory (`Cargo.toml`). Non-Rust repos or non-existent paths return an empty map.
fn locked_cargo_rust_files(
    workspace: &Path,
    locked_paths: &[String],
) -> BTreeMap<PathBuf, Vec<String>> {
    let mut concrete_rs = BTreeSet::new();
    let mut glob_patterns = Vec::new();
    for raw in locked_paths {
        let norm = raw
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_owned();
        if norm.is_empty() || norm.contains("..") {
            continue;
        }
        if norm.contains('*') || norm.contains('?') || norm.ends_with('/') {
            glob_patterns.push(norm);
        } else if is_rust_source_path(&norm) && workspace.join(&norm).is_file() {
            concrete_rs.insert(norm);
        }
    }
    if !glob_patterns.is_empty() {
        for sf in collect_source_files(workspace, &[]) {
            if is_rust_source_path(&sf.path)
                && glob_patterns
                    .iter()
                    .any(|pat| matches_simple_glob(pat, &sf.path))
            {
                concrete_rs.insert(sf.path);
            }
        }
    }
    let mut by_pkg: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
    for rel in concrete_rs {
        if let Some(pkg_dir) = find_cargo_package_dir(workspace, &rel) {
            by_pkg.entry(pkg_dir).or_default().push(rel);
        }
    }
    by_pkg
}

fn integration_test_target_name(
    pkg_dir: &Path,
    workspace: &Path,
    rel_file: &str,
) -> Option<String> {
    let full = workspace.join(rel_file);
    let in_pkg = full.strip_prefix(pkg_dir).ok()?;
    let norm = in_pkg.to_string_lossy().replace('\\', "/");
    let rest = norm.strip_prefix("tests/")?;
    if !rest.contains('/') {
        return rest.strip_suffix(".rs").map(ToOwned::to_owned);
    }
    rest.strip_suffix("/main.rs")
        .filter(|dir| !dir.contains('/'))
        .map(ToOwned::to_owned)
}

fn is_missing_rust_lint_tool(tool: &str, code: Option<i32>, output: &str) -> bool {
    if matches!(
        classify_command_exit(code, output),
        SpecCommandOutcome::CommandNotRunnable { .. }
    ) {
        return true;
    }
    let lower = output.to_ascii_lowercase();
    lower.contains("no such command: `clippy`")
        || lower.contains("no such subcommand: `clippy`")
        || (lower.contains("is not installed") && lower.contains(tool))
        || (lower.contains("is not applicable") && lower.contains(tool))
}

fn strip_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for seq_c in chars.by_ref() {
                if ('@'..='~').contains(&seq_c) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn clippy_locked_file_diagnostics(output: &str, locked_paths: &[String]) -> Vec<String> {
    let normalized_locked: Vec<String> = locked_paths
        .iter()
        .map(|p| {
            p.trim()
                .replace('\\', "/")
                .trim_start_matches("./")
                .to_owned()
        })
        .filter(|p| !p.is_empty())
        .collect();
    let mut hits = Vec::new();
    for raw_line in output.lines() {
        let stripped = strip_ansi_escapes(raw_line);
        let line = stripped.trim();
        let norm_line = line.replace('\\', "/");
        let norm_line = norm_line.strip_prefix("./").unwrap_or(&norm_line);
        let matches_locked = normalized_locked.iter().any(|locked| {
            norm_line
                .strip_prefix(locked.as_str())
                .is_some_and(|rest| rest.starts_with(':'))
        });
        if !matches_locked {
            continue;
        }
        // `--message-format=short` emits `<path>:<line>:<col>: <level>: <msg>`.
        // Refuse only on warnings/errors in locked files, not `note:` or `help:` lines.
        let is_warn_or_err = norm_line.contains(": warning:")
            || norm_line.contains(": error:")
            || norm_line.contains(": error[");
        if is_warn_or_err {
            hits.push(line.to_owned());
        }
    }
    hits
}

fn run_spec_command_full(
    command: &str,
    workspace: &Path,
    cache: &CacheConfig,
    limit: Option<Duration>,
) -> Result<(Option<i32>, String), String> {
    let out = run_shell_within_limit(command, workspace, cache, limit)
        .map_err(|e| format!("command could not run (`{command}`): {e}"))?
        .ok_or_else(|| {
            format!(
                "`{command}` did not finish within {}s and was stopped; make it finish faster (or raise SWARM_CHECK_TIMEOUT_SECS) and try again",
                limit.unwrap_or_default().as_secs()
            )
        })?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !text.is_empty() && !text.ends_with('\n') && !out.stderr.is_empty() {
        text.push('\n');
    }
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.code(), text))
}

fn tail_output_bytes(text: &str, max_bytes: usize) -> String {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].trim().to_owned()
}

fn check_locked_rust_fmt(
    workspace: &Path,
    rust_files_by_pkg: &BTreeMap<PathBuf, Vec<String>>,
    cache: &CacheConfig,
    limit: Option<Duration>,
    refuse: &impl Fn(String) -> BrokerError,
) -> Result<(), BrokerError> {
    for (pkg_dir, files) in rust_files_by_pkg {
        let edition = detect_cargo_edition(pkg_dir, workspace);
        let quoted: Vec<String> = files.iter().map(|f| shell_quote(f)).collect();
        let cmd = format!("rustfmt --edition {edition} --check {}", quoted.join(" "));
        let (code, tail) = run_spec_command(&cmd, workspace, cache, limit).map_err(refuse)?;
        if code != Some(0) {
            if is_missing_rust_lint_tool("rustfmt", code, &tail) {
                tracing::warn!(
                    command = %cmd,
                    "skipping pre-lock rustfmt check because rustfmt is not installed in this environment"
                );
                continue;
            }
            let code_label = format_exit_code(code);
            return Err(refuse(format!(
                "locked Rust spec file(s) failed rustfmt formatting check (`{cmd}`, exit {code_label}): run `cargo fmt`, commit, and lock again. Output tail:\n{tail}"
            )));
        }
    }
    Ok(())
}

fn check_locked_rust_clippy(
    workspace: &Path,
    rust_files_by_pkg: &BTreeMap<PathBuf, Vec<String>>,
    cache: &CacheConfig,
    limit: Option<Duration>,
    refuse: &impl Fn(String) -> BrokerError,
) -> Result<(), BrokerError> {
    for (pkg_dir, files) in rust_files_by_pkg {
        let mut test_targets = BTreeSet::new();
        let mut needs_all_tests = false;
        let mut locked_candidates = Vec::new();
        for rel in files {
            locked_candidates.push(rel.clone());
            if let Ok(in_pkg) = workspace.join(rel).strip_prefix(pkg_dir) {
                let norm = in_pkg.to_string_lossy().replace('\\', "/");
                if !locked_candidates.contains(&norm) {
                    locked_candidates.push(norm);
                }
            }
            if let Some(target_name) = integration_test_target_name(pkg_dir, workspace, rel) {
                test_targets.insert(target_name);
            } else {
                needs_all_tests = true;
            }
        }
        let manifest_arg = if pkg_dir == workspace {
            String::new()
        } else {
            let manifest_path = pkg_dir.join("Cargo.toml");
            let rel_manifest = manifest_path.strip_prefix(workspace).map_or_else(
                |_| manifest_path.to_string_lossy().into_owned(),
                |p| p.to_string_lossy().replace('\\', "/"),
            );
            format!(" --manifest-path {}", shell_quote(&rel_manifest))
        };
        let target_args = if needs_all_tests || test_targets.is_empty() {
            " --tests".to_owned()
        } else {
            let mut args = String::new();
            for target in &test_targets {
                args.push_str(" --test ");
                args.push_str(&shell_quote(target));
            }
            args
        };
        // Run clippy with `--message-format=short` and `--cap-lints=warn` (no `-D warnings`) so
        // pre-existing warnings or stub outline unused-parameter warnings outside the locked spec
        // files never block lock_spec, while any warning/error inside a locked file or real
        // compile failure is still refused.
        let cmd = format!(
            "cargo clippy --color=never --message-format=short{manifest_arg}{target_args} -- --cap-lints=warn"
        );
        let (code, full_output) =
            run_spec_command_full(&cmd, workspace, cache, limit).map_err(refuse)?;
        if code != Some(0) && is_missing_rust_lint_tool("clippy", code, &full_output) {
            tracing::warn!(
                command = %cmd,
                "skipping pre-lock cargo clippy check because clippy is not installed in this environment"
            );
            continue;
        }
        let locked_diags = clippy_locked_file_diagnostics(&full_output, &locked_candidates);
        if !locked_diags.is_empty() {
            let diag_text = tail_output_bytes(&locked_diags.join("\n"), OUTPUT_TAIL_BYTES);
            return Err(refuse(format!(
                "locked Rust spec file(s) failed clippy lint check (`{cmd}`): fix clippy warnings in the spec test(s), commit, and lock again. Diagnostics:\n{diag_text}"
            )));
        }
        if code != Some(0) {
            let code_label = format_exit_code(code);
            let tail = tail_output_bytes(&full_output, OUTPUT_TAIL_BYTES);
            return Err(refuse(format!(
                "locked Rust spec file(s) failed clippy compilation check (`{cmd}`, exit {code_label}): fix compilation errors, commit, and lock again. Output tail:\n{tail}"
            )));
        }
    }
    Ok(())
}

/// Refuses a spec lock unless, in the author's `workspace` at exactly `commit` with nothing
/// uncommitted or untracked, locked Rust tests pass `rustfmt` and `cargo clippy`, `build_command`
/// (if any) succeeds, and `test_command` fails: tests that pass before anything is implemented
/// prove nothing. After the commands run, `HEAD` and tracked files must remain unchanged (untracked
/// build output artifacts like `.build/` or `target/` created during the build are tolerated). A
/// spec without `test_command` passes unchecked.
pub(super) fn check_spec_fails_against_outlines(
    actor: &MemberName,
    repo_root: &Path,
    workspace: &Path,
    commit: &str,
    spec: &PddSpec,
    cache: &CacheConfig,
    limit: Option<Duration>,
) -> Result<Option<String>, BrokerError> {
    let Some(test_command) = spec.test_command.as_deref() else {
        return Ok(None);
    };
    let refuse = |reason: String| {
        BrokerError::Core(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action: "lock_spec",
            reason,
        })
    };
    let where_ = workspace.display();
    let check_head = |after: &str| -> Result<(), BrokerError> {
        let head = git::head_sha(workspace).map_err(|e| {
            refuse(format!(
                "cannot read the spec author's workspace {where_} ({e}); the spec's tests run there at lock"
            ))
        })?;
        if head != commit {
            return Err(refuse(format!(
                "the spec author's workspace {where_} is at {head}, not {commit}{after}; lock at its HEAD, or check out {commit} there first"
            )));
        }
        Ok(())
    };
    // An author on the main checkout has the untracked run directory `.swarm/`; a worktree
    // has the harness's cache links. Ignored files (`target/`) are not listed.
    let mut skip = worktree_cache::warmer_links(repo_root, workspace);
    skip.push(".swarm");

    // 1. Pre-lock cleanliness: refuse ANY uncommitted or untracked file before build/lint runs.
    check_head("")?;
    if !git::is_worktree_pristine(workspace, &skip)? {
        return Err(refuse(format!(
            "the spec author's workspace {where_} has uncommitted or untracked files; commit the spec and outlines (tests included), then lock at the new commit"
        )));
    }

    // 2. Pre-lock rustfmt check on locked Rust test files inside Cargo crates.
    let locked_rust_files = locked_cargo_rust_files(workspace, &spec.locked_paths);
    if !locked_rust_files.is_empty() {
        check_locked_rust_fmt(workspace, &locked_rust_files, cache, limit, &refuse)?;
    }

    // 3. Build check (if configured).
    let run = |command: &str| run_spec_command(command, workspace, cache, limit).map_err(refuse);
    if let Some(build) = spec.build_command.as_deref() {
        let (code, tail) = run(build)?;
        match classify_command_exit(code, &tail) {
            SpecCommandOutcome::Passed => {}
            SpecCommandOutcome::CommandNotRunnable { code, reason } => {
                let code_label = format_exit_code(code);
                return Err(refuse(format!(
                    "the build command could not run (`{build}`, exit {code_label}: {reason}) — fix the command or toolchain before locking. Output tail:\n{tail}"
                )));
            }
            SpecCommandOutcome::TestFailed => {
                let code_label = format_exit_code(code);
                return Err(refuse(format!(
                    "the spec does not build against the outlines: `{build}` exited {code_label}; fix the spec or outlines, commit, and lock again. Output tail:\n{tail}"
                )));
            }
        }
    }

    // 4. Pre-lock clippy check on locked Rust test targets (after build_command warms artifacts).
    if !locked_rust_files.is_empty() {
        check_locked_rust_clippy(workspace, &locked_rust_files, cache, limit, &refuse)?;
    }

    // 5. Verify spec tests fail against outlines (never lock a hollow spec).
    let (code, tail) = run(test_command)?;
    match classify_command_outcome(code, &tail) {
        SpecCommandOutcome::Passed => {
            return Err(refuse(format!(
                "the spec is hollow: `{test_command}` passes at {commit}, so these tests already pass before any implementation exists and prove nothing. Make them exercise the outlined functions so they fail until the work is built. Output tail:\n{tail}"
            )));
        }
        SpecCommandOutcome::CommandNotRunnable { code, reason } => {
            let code_label = format_exit_code(code);
            return Err(refuse(format!(
                "the test command could not run (`{test_command}`, exit {code_label}: {reason}) — fix the command or toolchain; a non-runnable command cannot prove tests fail. Output tail:\n{tail}"
            )));
        }
        SpecCommandOutcome::TestFailed => {}
    }

    // 6. Post-command integrity check: HEAD and tracked files must be untouched, while untracked
    //    build output artifacts (e.g. `ios/.build/`, `target/`) created by the build are tolerated.
    check_head(" after the spec's commands ran")?;
    if !git::is_working_tree_clean(workspace)? {
        return Err(refuse(format!(
            "the spec author's workspace {where_} has modified tracked files after the spec's commands ran; spec commands must not mutate tracked files during lock"
        )));
    }
    let unexpected_untracked: Vec<String> = git::uncommitted_paths(workspace, &skip)?
        .into_iter()
        .filter(|p| !is_build_artifact_path(p))
        .collect();
    if !unexpected_untracked.is_empty() {
        return Err(refuse(format!(
            "the spec author's workspace {where_} has uncommitted or untracked files after the spec's commands ran ({}); commit or clean them, then lock again",
            some_of(&unexpected_untracked)
        )));
    }
    Ok(Some(tail))
}

/// Refuses a Layer 1 pass unless, in `target`'s `workspace`, the spec's `build_command` (if any)
/// and `test_command` both exit 0. A spec without `test_command` passes unchecked.
pub(super) fn check_spec_passes(
    actor: &MemberName,
    target: &MemberName,
    workspace: &Path,
    spec: &PddSpec,
    cache: &CacheConfig,
    limit: Option<Duration>,
) -> Result<(), BrokerError> {
    let refuse = |reason: String| {
        BrokerError::Core(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action: "record_verification",
            reason,
        })
    };
    let Some(test_command) = &spec.test_command else {
        return Ok(());
    };
    for command in spec.build_command.iter().chain([test_command]) {
        let (code, tail) = run_spec_command(command, workspace, cache, limit).map_err(refuse)?;
        match classify_command_exit(code, &tail) {
            SpecCommandOutcome::Passed => {}
            SpecCommandOutcome::CommandNotRunnable { code, reason } => {
                let code_label = format_exit_code(code);
                return Err(refuse(format!(
                    "Layer 1 not recorded as pass: command could not run (`{command}`, exit {code_label}: {reason}) in @{target}'s workspace {} — fix the command or toolchain. Output tail:\n{tail}",
                    workspace.display()
                )));
            }
            SpecCommandOutcome::TestFailed => {
                let code_label = format_exit_code(code);
                return Err(refuse(format!(
                    "Layer 1 not recorded as pass: recording it runs the spec's commands in @{target}'s workspace {}, which must have the built work checked out (pass `member` to run them in another member's workspace), and `{command}` exited {code_label}. Output tail:\n{tail}",
                    workspace.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, reason = "unit tests assert invariants directly")]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::check_spec_fails_against_outlines;
    use crate::adapters::config::CacheConfig;
    use crate::core::pdd::PddSpec;
    use crate::core::types::{MemberName, ProofTier};

    #[test]
    fn a_command_past_the_time_limit_refuses_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "outlines"]);
        let head = String::from_utf8(git(&["rev-parse", "HEAD"]).stdout).unwrap();
        let actor = MemberName::coordinator();
        let start = Instant::now();
        let limit = Some(Duration::from_millis(300));
        let cache = CacheConfig::default();
        let spec = |build: Option<&str>, test: &str| {
            let mut spec = PddSpec::new(
                "s".to_owned(),
                ProofTier::Standard,
                actor.clone(),
                vec![],
                vec![],
            );
            spec.build_command = build.map(ToOwned::to_owned);
            spec.test_command = Some(test.to_owned());
            spec
        };
        let check = |spec: &PddSpec| {
            check_spec_fails_against_outlines(
                &actor,
                dir.path(),
                dir.path(),
                head.trim(),
                spec,
                &cache,
                limit,
            )
        };
        // A hung test command fails, but a stopped command is never taken as a result.
        let res = check(&spec(None, "sleep 30"));
        let msg = res.unwrap_err().to_string();
        assert!(msg.contains("did not finish"), "{msg}");
        assert!(start.elapsed() < Duration::from_secs(20));
        // So is a hung build.
        let res = check(&spec(Some("sleep 30"), "false"));
        assert!(res.unwrap_err().to_string().contains("did not finish"));
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert git gate cache and freshness invariants directly"
)]
mod gate_cache_tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use tempfile::TempDir;

    use crate::adapters::broker::{AddWorkerParams, SwarmBroker};
    use crate::adapters::git;
    use crate::core::types::{MemberName, RoleId, WorkspaceMode};

    fn git_cmd(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@test.local"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo(dir: &Path) -> String {
        git_cmd(dir, &["init", "-q"]);
        fs::write(dir.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("write lib.rs");
        git_cmd(dir, &["add", "."]);
        git_cmd(dir, &["commit", "-q", "-m", "initial"]);
        git::head_sha(dir).expect("initial head")
    }

    #[test]
    fn gate_cache_hits_on_immutable_shas_and_never_caches_symbolic_refs() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&run_dir).expect("mkdir run");
        let base_sha = init_repo(&repo);

        let (broker, _) =
            SwarmBroker::open_in_memory(repo.clone(), run_dir).expect("open_in_memory");

        // Symbolic refs must never enter `GitGateCache`.
        assert!(broker.cached_is_ancestor(&base_sha, "HEAD"));
        assert!(broker.cached_is_ancestor("HEAD", &base_sha));
        {
            let cache = broker.git_gate_cache.lock().expect("lock cache");
            assert!(cache.is_ancestor.is_empty());
            assert!(cache.committed_diff.is_empty());
            assert!(cache.commits_between.is_empty());
        }

        // Advance HEAD by one commit and evaluate gate twice.
        fs::write(repo.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").expect("edit lib.rs");
        git_cmd(&repo, &["add", "lib.rs"]);
        git_cmd(&repo, &["commit", "-q", "-m", "commit-2"]);
        let head2 = git::head_sha(&repo).expect("head2");

        let (seen_head, gate1) = broker
            .evaluate_completion_gate_with_head(None)
            .expect("gate1");
        assert_eq!(seen_head.as_deref(), Some(head2.as_str()));
        assert!(!gate1.passed);

        {
            let cache = broker.git_gate_cache.lock().expect("lock cache");
            assert_eq!(
                cache.committed_diff.get(&(base_sha.clone(), head2.clone())),
                Some(&vec!["lib.rs".to_owned()])
            );
            assert_eq!(
                cache
                    .commits_between
                    .get(&(base_sha.clone(), head2.clone())),
                Some(&vec![head2.clone()])
            );
        }

        // Second evaluation hits the cache and produces the identical result.
        let (seen_head_again, gate2) = broker
            .evaluate_completion_gate_with_head(None)
            .expect("gate2");
        assert_eq!(seen_head_again.as_deref(), Some(head2.as_str()));
        assert_eq!(gate1.blockers, gate2.blockers);

        // Advancing HEAD again immediately misses cache and observes the new SHA + commit.
        fs::write(repo.join("extra.rs"), "pub fn extra() {}\n").expect("write extra.rs");
        git_cmd(&repo, &["add", "extra.rs"]);
        git_cmd(&repo, &["commit", "-q", "-m", "commit-3"]);
        let head3 = git::head_sha(&repo).expect("head3");
        assert_ne!(head3, head2);

        let (seen_head3, _) = broker
            .evaluate_completion_gate_with_head(None)
            .expect("gate3");
        assert_eq!(seen_head3.as_deref(), Some(head3.as_str()));
        let cache = broker.git_gate_cache.lock().expect("lock cache");
        assert_eq!(
            cache.committed_diff.get(&(base_sha.clone(), head3.clone())),
            Some(&vec!["extra.rs".to_owned(), "lib.rs".to_owned()])
        );
        assert_eq!(
            cache.commits_between.get(&(base_sha, head3.clone())),
            Some(&vec![head3, head2])
        );
    }

    #[test]
    fn gate_freshness_detects_builder_worktree_commit_and_uncommitted_working_tree_changes() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&run_dir).expect("mkdir run");
        let base_sha = init_repo(&repo);

        let (broker, _) =
            SwarmBroker::open_in_memory(repo.clone(), run_dir).expect("open_in_memory");

        let added = broker
            .add_worker(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: "b1".to_owned(),
                    role: RoleId::Builder,
                    brief: "Build feature".to_owned(),
                    model: None,
                    workspace: WorkspaceMode::Share,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add share builder");
        let wt_path = Path::new(&added.workspace_path);

        // Initially builder tip == base_sha (merged).
        let (head0, gate0) = broker
            .evaluate_completion_gate_with_head(None)
            .expect("gate0");
        assert_eq!(head0.as_deref(), Some(base_sha.as_str()));
        let tips0 = broker.builder_tips().expect("tips0");
        assert_eq!(tips0.len(), 1);
        assert_eq!(tips0[0].tip.as_deref(), Some(base_sha.as_str()));
        assert!(tips0[0].merged);
        let short_base = &base_sha[..8];
        assert!(
            gate0
                .blockers
                .iter()
                .any(|b| b.code == "independent_signoff_required"
                    && b.detail.contains("@b1")
                    && b.detail.contains(short_base)),
            "initial gate should cite builder tip {short_base}: {:?}",
            gate0.blockers
        );

        // Builder commits on its share worktree -> gate must IMMEDIATELY see the new unmerged tip!
        fs::write(wt_path.join("feat.rs"), "pub fn feat() {}\n").expect("write feat.rs");
        git_cmd(wt_path, &["add", "feat.rs"]);
        git_cmd(wt_path, &["commit", "-q", "-m", "builder work"]);
        let builder_tip = git::head_sha(wt_path).expect("builder tip");
        assert_ne!(builder_tip, base_sha);

        let (_, gate_after_builder_commit) = broker
            .evaluate_completion_gate_with_head(None)
            .expect("gate after builder commit");
        let short_tip = &builder_tip[..8];
        assert!(
            gate_after_builder_commit
                .blockers
                .iter()
                .any(|b| b.code == "independent_signoff_required"
                    && b.detail.contains("@b1")
                    && b.detail.contains(short_tip)),
            "builder commit must immediately surface new tip {short_tip} in gate blockers: {:?}",
            gate_after_builder_commit.blockers
        );
        let tips1 = broker.builder_tips().expect("tips1");
        assert_eq!(tips1[0].tip.as_deref(), Some(builder_tip.as_str()));
        assert!(!tips1[0].merged);
        {
            let cache = broker.git_gate_cache.lock().expect("lock cache");
            assert_eq!(
                cache.is_ancestor.get(&(builder_tip, base_sha)),
                Some(&false),
                "immutable (builder_tip, head) ancestry result should be cached"
            );
        }

        // Uncommitted working-tree change (without any commit) must immediately trigger formal gate.
        let formal_dir = repo.join(".swarm/formal");
        fs::create_dir_all(&formal_dir).expect("mkdir .swarm/formal");
        fs::write(formal_dir.join("Spec.tla"), "---- MODULE Spec ----\n====\n")
            .expect("write Spec.tla");

        let (_, gate_dirty) = broker
            .evaluate_completion_gate_with_head(None)
            .expect("gate dirty");
        assert!(
            gate_dirty
                .blockers
                .iter()
                .any(|b| b.code == "formal_verification_required"),
            "uncommitted .swarm/formal file must immediately trigger formal_verification_required: {:?}",
            gate_dirty.blockers
        );

        // Removing the uncommitted file immediately clears the formal blocker without a commit.
        fs::remove_file(formal_dir.join("Spec.tla")).expect("remove Spec.tla");
        let (_, gate_clean_again) = broker
            .evaluate_completion_gate_with_head(None)
            .expect("gate clean again");
        assert!(
            !gate_clean_again
                .blockers
                .iter()
                .any(|b| b.code == "formal_verification_required"),
            "removing uncommitted .swarm/formal file must immediately clear formal_verification_required: {:?}",
            gate_clean_again.blockers
        );
    }

    #[test]
    fn role_aware_premature_park_ignores_scout_done_and_unrelated_ticket_channels() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&run_dir).expect("mkdir run");
        git_cmd(&repo, &["init", "-q"]);
        git_cmd(&repo, &["config", "core.autocrlf", "false"]);
        git_cmd(&repo, &["config", "core.eol", "lf"]);
        fs::write(repo.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("write lib.rs");
        git_cmd(&repo, &["add", "."]);
        git_cmd(&repo, &["commit", "-q", "-m", "initial"]);

        let (broker, _) = SwarmBroker::open_in_memory(repo, run_dir).expect("open_in_memory");
        broker
            .set_inherit_workspace_consent(true)
            .expect("inherit consent");
        let coord = MemberName::coordinator();
        let add = |name: &str, role: RoleId, ch: &str| {
            broker
                .add_worker(
                    &coord,
                    AddWorkerParams {
                        name: name.to_owned(),
                        role,
                        brief: format!("Assignment for {name}"),
                        model: None,
                        workspace: WorkspaceMode::Inherit,
                        channels: vec![ch.to_owned()],
                        fork: None,
                        owned_paths: Vec::new(),
                    },
                )
                .expect("add worker")
                .name
        };

        let scout = add("scout-1", RoleId::Scout, "main");
        let builder_t1 = add("builder-t1", RoleId::Builder, "t1-alpha");
        let rev_t2 = add("rev-t2", RoleId::Reviewer, "t2-beta");

        // A scout `[done]` and an unrelated `#t1-alpha` builder `[done]` must NOT trigger a false
        // premature-park continuation on `#t2-beta`'s reviewer.
        broker
            .post_message(&scout, Some("main"), "@coordinator [done] mapped files")
            .expect("scout done");
        broker
            .post_message(
                &builder_t1,
                Some("t1-alpha"),
                "@coordinator [done] T1 built",
            )
            .expect("builder-t1 done");

        let before = broker.latest_seq().expect("latest seq");
        broker
            .post_message(&rev_t2, Some("t2-beta"), "[fyi] standing by for T2")
            .expect("rev-t2 fyi");
        assert_eq!(
            broker.diagnose_premature_park(&rev_t2, before, true),
            None,
            "scout [done] and unrelated ticket channel [done] must not wake T2 reviewer"
        );

        // Once a builder posts `[done]` on `#t2-beta`, a progress-only `[fyi]` park DOES trigger.
        let builder_t2 = add("builder-t2", RoleId::Builder, "t2-beta");
        broker
            .post_message(
                &builder_t2,
                Some("t2-beta"),
                "@rev-t2 [done] T2 ready for review",
            )
            .expect("builder-t2 done");
        let before_review = broker.latest_seq().expect("latest seq");
        broker
            .post_message(&rev_t2, Some("t2-beta"), "[fyi] starting review")
            .expect("rev-t2 fyi");
        assert_eq!(
            broker.diagnose_premature_park(&rev_t2, before_review, true),
            Some(super::PrematureParkReason::ProgressFyiOnly)
        );
    }

    fn init_outline_warning_crate(repo: &Path) {
        fs::create_dir_all(repo.join("src")).expect("mkdir src");
        fs::write(repo.join(".gitignore"), "target/\n").expect("write .gitignore");
        fs::write(
            repo.join("Cargo.toml"),
            "[package]\nname = \"pdd_outline_warn_fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo.toml");
        // Outline with unused params (`a`, `b`) AND a pre-existing clippy warning (`v.len() == 0`)
        // in `src/lib.rs` (outside locked files).
        fs::write(
            repo.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    let v: Vec<i32> = Vec::new();\n    let _ = v.len() == 0;\n    todo!(\"outline\")\n}\n",
        )
        .expect("write src/lib.rs");
        let lock_out = Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(repo)
            .output()
            .expect("cargo generate-lockfile");
        assert!(
            lock_out.status.success(),
            "cargo generate-lockfile failed: {}",
            String::from_utf8_lossy(&lock_out.stderr)
        );
        git_cmd(repo, &["init", "-q", "-b", "main"]);
        git_cmd(repo, &["config", "core.autocrlf", "false"]);
        git_cmd(repo, &["config", "core.eol", "lf"]);
        git_cmd(repo, &["add", "-A"]);
        git_cmd(repo, &["commit", "-q", "-m", "initial outline crate"]);
    }

    #[test]
    fn lock_spec_clippy_ignores_warnings_outside_locked_files_and_catches_locked_defects() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("crate-repo");
        let run_dir = tmp.path().join("run");
        fs::create_dir_all(&run_dir).expect("mkdir run");
        init_outline_warning_crate(&repo);

        let (broker, _) =
            SwarmBroker::open_in_memory(repo.clone(), run_dir).expect("open_in_memory");
        broker
            .set_proof_tier(crate::core::types::ProofTier::Standard)
            .expect("set tier");
        let coord = MemberName::coordinator();
        let add = |name: &str, role: RoleId, workspace: WorkspaceMode| {
            broker
                .add_worker(
                    &coord,
                    AddWorkerParams {
                        name: name.to_owned(),
                        role,
                        brief: format!("Brief for {name}"),
                        model: None,
                        workspace,
                        channels: vec!["main".to_owned()],
                        fork: None,
                        owned_paths: Vec::new(),
                    },
                )
                .expect("add worker")
                .workspace_path
        };
        let spec_wt_str = add("spec-1", RoleId::SpecAuthor, WorkspaceMode::Share);
        let spec_wt = Path::new(&spec_wt_str);
        add("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit);
        let spec_author = MemberName::parse_any("spec-1").expect("spec-1");
        let reviewer = MemberName::parse_any("rev-1").expect("rev-1");

        let submit_and_lock = |spec_id: &str, body: &str| {
            fs::create_dir_all(spec_wt.join("tests")).expect("mkdir spec tests");
            fs::write(spec_wt.join("tests/pdd_outline_clean.rs"), body).expect("write test");
            git_cmd(spec_wt, &["add", "-A"]);
            git_cmd(spec_wt, &["commit", "-q", "-m", spec_id]);
            let sha = git::head_sha(spec_wt).expect("sha");
            broker
                .submit_pdd_spec(
                    &spec_author,
                    spec_id.to_owned(),
                    vec!["add sums ints".to_owned()],
                    vec!["tests/pdd_outline_clean.rs".to_owned()],
                    Some(crate::core::types::ProofTier::Standard),
                    Some("cargo test --test pdd_outline_clean".to_owned()),
                    Some("cargo test --test pdd_outline_clean --no-run".to_owned()),
                )
                .expect("submit");
            broker
                .approve_invariants_as_member(&reviewer, spec_id)
                .expect("approve");
            (
                sha.clone(),
                broker.lock_pdd_spec(&coord, spec_id, Some(sha)),
            )
        };

        // 1) Clean locked test against stub outline with unused params + lib clippy warning MUST lock.
        let (clean_sha, clean_res) = submit_and_lock(
            "outline-clean",
            "#[test]\nfn fails_against_outline() {\n    assert_eq!(pdd_outline_warn_fixture::add(1, 2), 3);\n}\n",
        );
        let locked = clean_res
            .expect("clean locked test with stub outline warnings in src/lib.rs must lock");
        assert_eq!(locked.locked_commit.as_deref(), Some(clean_sha.as_str()));

        // 2) Clippy warning inside the locked test file itself MUST still be refused.
        let (_, bad_res) = submit_and_lock(
            "outline-bad-test",
            "#[test]\nfn fails_against_outline() {\n    let xs: Vec<i32> = Vec::new();\n    assert!(xs.len() == 0);\n    assert_eq!(pdd_outline_warn_fixture::add(1, 2), 3);\n}\n",
        );
        let err = bad_res.expect_err("clippy warning inside locked test must still be refused");
        let msg = err.to_string().to_ascii_lowercase();
        assert!(
            msg.contains("clippy") && msg.contains("pdd_outline_clean.rs"),
            "expected locked-file clippy diagnostic, got: {err}"
        );
    }

    #[test]
    fn clippy_diagnostic_filter_and_missing_tool_detection_handle_edge_cases() {
        let sample = "\
src/lib.rs:1:12: warning: unused variable: `a`\n\
src/lib.rs:3:13: warning: length comparison to zero\n\
tests/pdd_demo.rs:5:1: note: related note\n\
tests\\pdd_demo.rs:4:13: warning: length comparison to zero\n";
        let hits = super::clippy_locked_file_diagnostics(sample, &["tests/pdd_demo.rs".to_owned()]);
        assert_eq!(hits.len(), 1, "only warning/error in locked file: {hits:?}");
        assert!(hits[0].contains("length comparison to zero"));
        assert!(super::is_missing_rust_lint_tool(
            "clippy",
            Some(101),
            "error: no such command: `clippy`"
        ));
        assert!(super::is_missing_rust_lint_tool(
            "rustfmt",
            Some(127),
            "sh: rustfmt: command not found"
        ));
        assert!(!super::is_missing_rust_lint_tool(
            "rustfmt",
            Some(1),
            "Diff in tests/pdd_demo.rs"
        ));
    }

    fn init_council_test_repo(dir: &Path) {
        fs::create_dir_all(dir.join("src")).expect("mkdir src");
        fs::write(dir.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("write lib.rs");
        fs::create_dir_all(dir.join(".swarm")).expect("mkdir .swarm");
        fs::write(dir.join(".swarm/advisor.md"), "SECRET INTERNAL ADVISOR").expect("advisor");
        git_cmd(dir, &["init", "-q", "-b", "main"]);
        git_cmd(dir, &["config", "core.autocrlf", "false"]);
        git_cmd(dir, &["config", "core.eol", "lf"]);
        git_cmd(dir, &["add", "-A"]);
        git_cmd(dir, &["commit", "-q", "-m", "initial commit"]);
        // Also drop untracked run.db inside .swarm
        fs::write(dir.join(".swarm/run.db"), "untracked-db").expect("run.db");
    }

    fn council_two_family_models() -> crate::core::providers::ModelsConfig {
        use crate::core::providers::{FailoverConfig, ModelsConfig, RoleModelTarget};
        use std::collections::BTreeMap;
        let mut roles = BTreeMap::new();
        roles.insert(
            "reviewer".to_owned(),
            RoleModelTarget {
                driver: "claude".to_owned(),
                provider: "claude".to_owned(),
                model: "opus".to_owned(),
                command: Vec::new(),
                reasoning_effort: None,
                billing: None,
                fallbacks: Vec::new(),
            },
        );
        ModelsConfig {
            defaults: RoleModelTarget {
                driver: "acp".to_owned(),
                provider: "antigravity".to_owned(),
                model: "carbon".to_owned(),
                command: Vec::new(),
                reasoning_effort: None,
                billing: None,
                fallbacks: Vec::new(),
            },
            roles,
            failover: FailoverConfig::default(),
            tools: BTreeMap::new(),
            council: crate::core::council::CouncilConfig::default(),
        }
    }

    fn add_council_test_worker(
        broker: &SwarmBroker,
        name: &str,
        role: RoleId,
        workspace: WorkspaceMode,
        ticket: Option<&str>,
    ) -> crate::adapters::broker::AddedWorker {
        broker
            .add_worker_on_ticket(
                &MemberName::coordinator(),
                AddWorkerParams {
                    name: name.to_owned(),
                    role,
                    brief: format!("Brief for {name}"),
                    model: None,
                    workspace,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
                ticket,
            )
            .expect("add worker")
    }

    fn no_council_override_plan() -> crate::core::jev::ResolvedLaunchPlan {
        use crate::core::jev::{DecisionSource, ResolvedLaunchPlan, ReviewGateMode};
        use crate::core::types::{ProofTier, WorkflowMode};
        use std::collections::BTreeMap;

        ResolvedLaunchPlan {
            workflow_mode: WorkflowMode::Standard,
            workflow_mode_source: DecisionSource::DeterministicDefault,
            proof_tier: ProofTier::Fast,
            proof_tier_source: DecisionSource::ExplicitOverride,
            needs_formal: false,
            needs_formal_source: DecisionSource::DeterministicDefault,
            needs_benchmark: false,
            needs_benchmark_source: DecisionSource::DeterministicDefault,
            review_gate: ReviewGateMode::SingleCrossFamilyReviewer,
            review_gate_source: DecisionSource::ExplicitOverride,
            needs_scouts: false,
            needs_scouts_source: DecisionSource::DeterministicDefault,
            needs_visual_critic: false,
            needs_visual_critic_source: DecisionSource::DeterministicDefault,
            needs_verify_pack_extension: false,
            needs_verify_pack_extension_source: DecisionSource::DeterministicDefault,
            needs_exploratory_qa: false,
            needs_exploratory_qa_source: DecisionSource::DeterministicDefault,
            multi_ticket_batch: true,
            multi_ticket_batch_source: DecisionSource::DeterministicDefault,
            gated: BTreeMap::new(),
        }
    }

    fn setup_two_ticket_merged_run(repo: &Path, run_dir: &Path) -> (SwarmBroker, MemberName) {
        use crate::core::ticket::Ticket;
        use crate::core::types::{ProofTier, WorkflowMode};

        init_council_test_repo(repo);
        let (broker, _) = SwarmBroker::open_with_models_config(
            repo.to_path_buf(),
            run_dir.to_path_buf(),
            council_two_family_models(),
        )
        .expect("open broker");
        broker.set_proof_tier(ProofTier::Fast).expect("fast tier");
        let coord = MemberName::coordinator();
        broker
            .set_tickets(&[
                Ticket::new("t1", "first", WorkflowMode::Standard, Vec::new()),
                Ticket::new("t2", "second", WorkflowMode::Standard, Vec::new()),
            ])
            .expect("set 2 tickets");
        let b1 = add_council_test_worker(
            &broker,
            "b1",
            RoleId::Builder,
            WorkspaceMode::Share,
            Some("t1"),
        );
        let b2 = add_council_test_worker(
            &broker,
            "b2",
            RoleId::Builder,
            WorkspaceMode::Share,
            Some("t2"),
        );
        let r1 = add_council_test_worker(
            &broker,
            "r1",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            Some("t1"),
        );
        let r2 = add_council_test_worker(
            &broker,
            "r2",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            Some("t2"),
        );
        let qa = add_council_test_worker(
            &broker,
            "qa-whole",
            RoleId::Qa,
            WorkspaceMode::Inherit,
            None,
        );
        for (b, file, body) in [(&b1, "a.txt", "a\n"), (&b2, "b.txt", "b\n")] {
            let wt = broker.member_workspace_path(&b.name).expect("wt");
            fs::write(wt.join(file), body).expect("write");
            git_cmd(&wt, &["add", "."]);
            git_cmd(&wt, &["commit", "-q", "-m", file]);
        }
        broker
            .record_qa_signoff(&r1.name, Some(&b1.name), true, "ok1", "", Vec::new())
            .expect("sign b1");
        broker
            .record_qa_signoff(&r2.name, Some(&b2.name), true, "ok2", "", Vec::new())
            .expect("sign b2");
        broker
            .record_signoff_and_merge(&qa.name, None, true, true, "whole ok", "", Vec::new())
            .expect("whole signoff");
        broker.run_checks(&coord, None, true, None).expect("checks");
        (broker, r1.name)
    }

    #[test]
    fn council_gate_fails_closed_on_two_ticket_run_and_respects_no_council_override() {
        let tmp = TempDir::new().expect("tempdir");
        let (broker, r1_name) =
            setup_two_ticket_merged_run(&tmp.path().join("repo"), &tmp.path().join("run"));
        let coord = MemberName::coordinator();

        // 2 merged tickets with no council started -> MUST fail closed (`council_pending`).
        let blocked = broker.evaluate_completion_gate(None).expect("gate eval");
        assert!(
            !blocked.passed,
            "2-ticket run without council must fail closed: {blocked:?}"
        );
        assert!(
            blocked.blockers.iter().any(|b| b.code == "council_pending"),
            "expected council_pending blocker, got: {:?}",
            blocked.blockers
        );

        // Coordinator downgrade requires >= 10 char reason and coordinator identity; non-coordinator rejected.
        assert!(
            broker
                .downgrade_council_to_single_reviewer(&r1_name, "reviewer trying to downgrade")
                .is_err()
        );
        assert!(
            broker
                .downgrade_council_to_single_reviewer(&coord, "too short")
                .is_err()
        );
        let downgraded = broker
            .downgrade_council_to_single_reviewer(
                &coord,
                "Owner confirmed single healthy provider downgrade for this run",
            )
            .expect("coordinator downgrade");
        assert_eq!(downgraded["status"], "downgraded");
        assert!(
            broker
                .evaluate_completion_gate(None)
                .expect("gate after downgrade")
                .passed,
            "explicit downgrade must allow gate to pass"
        );

        // Clearing downgrade re-blocks, then explicit `--no-council` via launch plan passes cleanly.
        broker.set_council_override(None).expect("clear override");
        assert!(
            !broker
                .evaluate_completion_gate(None)
                .expect("reblocked")
                .passed
        );
        broker
            .set_jev_launch_plan(&no_council_override_plan())
            .expect("set no-council plan");
        let passed = broker.evaluate_completion_gate(None).expect("gate eval");
        assert!(
            passed.passed,
            "explicit --no-council must allow gate to pass: {passed:?}"
        );
    }

    #[test]
    fn launch_blind_council_enforces_snapshot_blinding_and_missing_provider_policy() {
        use crate::core::providers::ProviderId;
        use crate::core::types::Seq;
        use std::path::PathBuf;

        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_council_test_repo(&repo);
        // Production layout: run_dir lives INSIDE `<repo>/.swarm/runs/<id>` (gitignored).
        fs::write(repo.join(".gitignore"), ".swarm/\n").expect("gitignore");
        // Committed, so the launch guard finds a clean repository root.
        git_cmd(&repo, &["add", ".gitignore"]);
        git_cmd(&repo, &["commit", "-q", "-m", "gitignore"]);
        let run_dir = repo.join(".swarm/runs/live-test");
        let (broker, _) = SwarmBroker::open_with_models_config(
            repo.clone(),
            run_dir,
            council_two_family_models(),
        )
        .expect("open broker");
        let coord = MemberName::coordinator();

        // 1. Explicit `--council` with only 1 healthy provider -> PreflightError (Err).
        let err = broker
            .launch_blind_council(&coord, Some(&[ProviderId::Claude]), Some(true))
            .expect_err("explicit --council with 1 provider must error loudly");
        assert!(
            err.to_string().contains("2 distinct healthy"),
            "unexpected preflight error: {err}"
        );

        // 2. Auto-triggered with only 1 healthy provider -> escalation pointing to live `stage:"downgrade"`.
        let esc = broker
            .launch_blind_council(&coord, Some(&[ProviderId::Claude]), Some(false))
            .expect("auto-trigger 1 family escalates");
        assert_eq!(esc["status"], "escalated");
        assert_eq!(esc["outcome"], "escalate_single_family");
        let posts = broker
            .read_board(&coord, Seq::ZERO, Some("main"), 50)
            .expect("board");
        assert!(
            posts
                .iter()
                .any(|p| p.text.contains("[escalation:external_action_required]")),
            "expected escalation post on board"
        );

        // 3. Two distinct healthy families -> blind snapshot STRICTLY OUTSIDE repo_root,
        //    no `.swarm/`, `git -C <snapshot> rev-parse` FAILS, judges work in snapshot with Rule 5.
        let started = broker
            .launch_blind_council(
                &coord,
                Some(&[ProviderId::Antigravity, ProviderId::Claude]),
                Some(true),
            )
            .expect("launch 2-judge blind council");
        assert_eq!(started["status"], "started");
        let snap_path = PathBuf::from(
            started["snapshot_path"]
                .as_str()
                .expect("snapshot_path string"),
        );
        let canon_repo = crate::adapters::platform::canonicalize(&repo).expect("canon repo");
        let canon_snap = crate::adapters::platform::canonicalize(&snap_path).expect("canon snap");
        assert!(
            !canon_snap.starts_with(&canon_repo),
            "blind snapshot MUST live outside repo_root ({} vs {})",
            canon_snap.display(),
            canon_repo.display()
        );
        let git_probe = Command::new("git")
            .args([
                "-C",
                &snap_path.to_string_lossy(),
                "rev-parse",
                "--show-toplevel",
            ])
            .output()
            .expect("git probe");
        assert!(
            !git_probe.status.success(),
            "git -C <snapshot> rev-parse MUST fail so judge cannot reach real repo: stdout={}",
            String::from_utf8_lossy(&git_probe.stdout)
        );
        assert!(snap_path.join("src/lib.rs").is_file());
        assert!(!snap_path.join(".swarm").exists());
        assert!(!snap_path.join("../../run.db").exists());

        for judge_name in ["council-judge-1", "council-judge-2"] {
            let member = MemberName::parse_any(judge_name).expect("judge name");
            let ws = broker.member_workspace_path(&member).expect("judge ws");
            assert_eq!(ws, snap_path, "{judge_name} must work in blind snapshot");
        }
        let posts_after = broker
            .read_board(&coord, Seq::ZERO, Some("main"), 50)
            .expect("board after start");
        assert!(
            posts_after
                .iter()
                .any(|p| p.text.contains("Inherited / Baseline Gap")
                    && p.text.contains("@council-judge-1")),
            "judge brief must embed rubric with Rule 5"
        );
        broker.cleanup_blind_council_snapshot();
        assert!(
            !snap_path.exists(),
            "cleanup must remove temp blind snapshot"
        );
    }

    fn submit_conceded_p1_round(broker: &SwarmBroker, auditor: &MemberName) {
        use crate::core::council::{
            CouncilFinding, CouncilSubmitPayload, CouncilVerdict,
            DEFAULT_COUNCIL_RUBRIC_CATEGORIES, FindingSeverity, JudgeSubmission, Rule5Tag,
            TraceAuditSubmission, TriageDisposition, TriageEntry,
        };
        use crate::core::providers::ModelFamily;
        use std::collections::BTreeMap;

        let scores = |ded: u32| -> BTreeMap<String, u32> {
            let mut m = BTreeMap::new();
            let mut rem = ded;
            for (k, max) in DEFAULT_COUNCIL_RUBRIC_CATEGORIES {
                let d = rem.min(max);
                rem -= d;
                m.insert(k.to_owned(), max - d);
            }
            m
        };
        let j1 = MemberName::parse_any("council-judge-1").expect("j1");
        let j2 = MemberName::parse_any("council-judge-2").expect("j2");
        broker
            .submit_council(
                &j1,
                CouncilSubmitPayload::Judge(JudgeSubmission {
                    judge_id: "council-judge-1".to_owned(),
                    family: ModelFamily::Google,
                    verdict: CouncilVerdict::Rework,
                    category_scores: scores(15),
                    findings: vec![CouncilFinding {
                        id: "f-p1".to_owned(),
                        severity: FindingSeverity::P1,
                        file: "src/lib.rs".to_owned(),
                        line: Some(1),
                        mechanism: "v() returns 2 instead of 3".to_owned(),
                        trigger_scenario: Some("Any caller of v() after the change".to_owned()),
                        root_cause: Some("v() returns the wrong constant".to_owned()),
                        suggested_fix: None,
                        rule5_tag: Rule5Tag::None,
                    }],
                    strengths: vec!["Clean".to_owned()],
                    weaknesses: Vec::new(),
                }),
            )
            .expect("j1 submit");
        broker
            .submit_council(
                &j2,
                CouncilSubmitPayload::Judge(JudgeSubmission {
                    judge_id: "council-judge-2".to_owned(),
                    family: ModelFamily::Anthropic,
                    verdict: CouncilVerdict::Ship,
                    category_scores: scores(3),
                    findings: Vec::new(),
                    strengths: vec!["Clean".to_owned()],
                    weaknesses: Vec::new(),
                }),
            )
            .expect("j2 submit");
        broker
            .submit_council(
                auditor,
                CouncilSubmitPayload::TraceAudit(TraceAuditSubmission {
                    entries: vec![TriageEntry {
                        finding_id: "f-p1".to_owned(),
                        judge_id: "council-judge-1".to_owned(),
                        severity: FindingSeverity::P1,
                        disposition: TriageDisposition::Concede,
                        rationale: "Confirmed bug".to_owned(),
                        appeal_bullets: Vec::new(),
                    }],
                }),
            )
            .expect("trace audit");
    }

    fn land_and_verify_builder_change(
        broker: &SwarmBroker,
        builder: &MemberName,
        reviewer: &MemberName,
        body: &str,
        msg: &str,
    ) {
        let wt = broker.member_workspace_path(builder).expect("wt");
        fs::write(wt.join("src/lib.rs"), body).expect("write lib.rs");
        // A council fix round must carry a regression test.
        fs::create_dir_all(wt.join("tests")).expect("mkdir tests");
        fs::write(wt.join("tests/v.rs"), format!("// covers: {msg}\n")).expect("write test");
        git_cmd(&wt, &["add", "."]);
        git_cmd(&wt, &["commit", "-q", "-m", msg]);
        broker
            .record_qa_signoff(reviewer, Some(builder), true, msg, "", Vec::new())
            .expect("sign b1");
        broker
            .record_qa_signoff(reviewer, None, true, msg, "", Vec::new())
            .expect("whole signoff");
        broker
            .run_checks(&MemberName::coordinator(), None, true, None)
            .expect("checks");
    }

    fn submit_fix_verify_resolved(broker: &SwarmBroker, judge: &MemberName, finding_id: &str) {
        use crate::core::council::{
            CouncilSubmitPayload, FixVerifyItem, FixVerifyStatus, FixVerifySubmission,
        };
        broker
            .submit_council(
                judge,
                CouncilSubmitPayload::FixVerify(FixVerifySubmission {
                    judge_id: judge.as_str().to_owned(),
                    fix_round: 1,
                    items: vec![FixVerifyItem {
                        finding_id: finding_id.to_owned(),
                        status: FixVerifyStatus::Resolved,
                        note: "verified fixed".to_owned(),
                    }],
                }),
            )
            .expect("fix_verify resolved");
    }

    fn setup_remediation_council_run(
        repo: &Path,
        run_dir: &Path,
    ) -> (SwarmBroker, MemberName, MemberName) {
        use crate::core::providers::ProviderId;

        init_council_test_repo(repo);
        let (broker, _) = SwarmBroker::open_with_models_config(
            repo.to_path_buf(),
            run_dir.to_path_buf(),
            council_two_family_models(),
        )
        .expect("open broker");
        broker
            .set_proof_tier(crate::core::types::ProofTier::Fast)
            .expect("fast tier");
        let coord = MemberName::coordinator();
        let b1 =
            add_council_test_worker(&broker, "b1", RoleId::Builder, WorkspaceMode::Share, None);
        let rev = add_council_test_worker(
            &broker,
            "rev",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            None,
        );
        let aud = add_council_test_worker(
            &broker,
            "aud",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            None,
        );
        land_and_verify_builder_change(
            &broker,
            &b1.name,
            &rev.name,
            "pub fn v() -> u32 { 2 }\n",
            "v2",
        );
        broker
            .launch_blind_council(
                &coord,
                Some(&[ProviderId::Antigravity, ProviderId::Claude]),
                Some(true),
            )
            .expect("launch council");
        submit_conceded_p1_round(&broker, &aud.name);
        (broker, b1.name, rev.name)
    }

    #[test]
    fn council_remediation_merge_start_fix_round_and_fix_verify_unblocks_gate() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let (broker, b1, rev) =
            setup_remediation_council_run(&repo, &repo.join(".swarm/runs/fix-test"));
        let coord = MemberName::coordinator();
        assert!(
            !broker
                .evaluate_completion_gate(None)
                .expect("pre fix")
                .passed
        );

        land_and_verify_builder_change(&broker, &b1, &rev, "pub fn v() -> u32 { 3 }\n", "fix v3");
        assert!(
            !broker
                .evaluate_completion_gate(None)
                .expect("drifted")
                .passed
        );

        let j1 = MemberName::parse_any("council-judge-1").expect("j1");
        let j1_live_cwd = broker.member_workspace_path(&j1).expect("j1 live cwd");
        assert!(
            fs::read_to_string(j1_live_cwd.join("src/lib.rs"))
                .expect("pre")
                .contains('2')
        );

        // Bad commit SHA MUST fail without advancing fix_round in run.db!
        assert!(
            broker
                .start_council_fix_round(
                    &coord,
                    Some("0000000000000000000000000000000000000000".to_owned())
                )
                .is_err()
        );
        assert_eq!(
            broker
                .get_council_state()
                .expect("st")
                .expect("some")
                .fix_round,
            0
        );

        let dispatch = broker
            .start_council_fix_round(&coord, None)
            .expect("start_fix_round");
        assert_eq!(dispatch.fix_round, 1);
        assert_eq!(
            Some(dispatch.head_sha.as_str()),
            broker.current_head_sha().as_deref()
        );
        assert_eq!(
            dispatch.target_judges.keys().cloned().collect::<Vec<_>>(),
            vec!["council-judge-1".to_owned()]
        );

        // The EXACT SAME directory where the running judge works is refreshed in place!
        assert!(
            fs::read_to_string(j1_live_cwd.join("src/lib.rs"))
                .expect("snap")
                .contains('3')
        );
        assert!(!j1_live_cwd.join(".swarm").exists());

        submit_fix_verify_resolved(&broker, &j1, "f-p1");
        broker
            .post_message_with_gate(&coord, Some("main"), "[done] council verified", None)
            .expect("terminal done must pass after fix_verify Resolved");
        assert!(
            !j1_live_cwd.exists(),
            "terminal [done] must clean up temp blind snapshot"
        );
    }

    fn setup_spec_council_t1_broker(tmp: &TempDir) -> (SwarmBroker, MemberName) {
        use crate::core::types::ProofTier;

        let repo = tmp.path().join("repo");
        init_council_test_repo(&repo);
        let run_dir = tmp.path().join("run-sc-regressions");
        let (broker, _) =
            SwarmBroker::open_with_models_config(repo, run_dir, council_two_family_models())
                .expect("open broker");
        let author = add_council_test_worker(
            &broker,
            "spec-author",
            RoleId::SpecAuthor,
            WorkspaceMode::Inherit,
            Some("t1"),
        );
        let rev_t1 = add_council_test_worker(
            &broker,
            "reviewer-t1",
            RoleId::Reviewer,
            WorkspaceMode::Inherit,
            Some("t1"),
        );
        broker
            .submit_pdd_spec(
                &author.name,
                "pdd_t1_spec".to_owned(),
                vec!["INV-1".to_owned()],
                vec!["tests/t1.rs".to_owned()],
                Some(ProofTier::Standard),
                Some("cargo test --test t1".to_owned()),
                Some("cargo test --test t1 --no-run".to_owned()),
            )
            .expect("submit pdd_t1_spec");
        (broker, rev_t1.name)
    }

    #[test]
    fn spec_council_delegates_do_not_premature_park_and_relaunch_cleans_prior_snapshot() {
        use std::path::PathBuf;

        use crate::adapters::broker::BrokerError;
        use crate::core::error::CoreError;
        use crate::core::providers::ProviderId;
        use crate::core::types::Seq;

        let tmp = TempDir::new().expect("tempdir");
        let (broker, _) = setup_spec_council_t1_broker(&tmp);
        let coord = MemberName::coordinator();
        let providers = [ProviderId::Claude, ProviderId::Antigravity];

        let missing =
            broker.launch_spec_council(&coord, "nonexistent_spec", None, Some(&providers));
        assert!(matches!(
            missing,
            Err(BrokerError::Core(CoreError::PddSpecNotFound { .. }))
        ));

        let first = broker
            .launch_spec_council(&coord, "pdd_t1_spec", None, Some(&providers))
            .expect("first launch");
        let snap1 = PathBuf::from(first["snapshot_path"].as_str().expect("snap1"));
        assert!(snap1.is_dir());

        // B1: Spawned spec-council-1 (with submitted spec, had_activity=true, zero posts) -> None.
        let d1 = MemberName::parse_any("spec-council-1").expect("d1");
        assert_eq!(broker.diagnose_premature_park(&d1, Seq::ZERO, true), None);

        // B3: Re-launching spec_start for the same spec_id removes the prior snapshot directory.
        let second = broker
            .launch_spec_council(&coord, "pdd_t1_spec", None, Some(&providers))
            .expect("second launch");
        let snap2 = PathBuf::from(second["snapshot_path"].as_str().expect("snap2"));
        assert!(snap2.is_dir());
        assert!(
            !snap1.exists(),
            "prior snapshot must be removed on relaunch"
        );

        broker.cleanup_spec_council_snapshots();
        assert!(!snap2.exists());
    }

    #[test]
    fn spec_council_advisory_wakes_ticket_reviewer_handle() {
        use crate::core::council::SpecReviewSubmission;
        use crate::core::providers::ProviderId;
        use crate::core::types::Seq;

        let tmp = TempDir::new().expect("tempdir");
        let (broker, rev_t1_name) = setup_spec_council_t1_broker(&tmp);
        let coord = MemberName::coordinator();
        let providers = [ProviderId::Claude, ProviderId::Antigravity];

        broker
            .launch_spec_council(&coord, "pdd_t1_spec", None, Some(&providers))
            .expect("launch");
        for (id, score) in [("spec-council-1", 8), ("spec-council-2", 10)] {
            let actor = MemberName::parse_any(id).expect("delegate");
            broker
                .submit_spec_council_review(
                    &actor,
                    SpecReviewSubmission {
                        spec_id: "pdd_t1_spec".to_owned(),
                        delegate_id: id.to_owned(),
                        score_out_of_10: score,
                        findings: Vec::new(),
                    },
                )
                .expect("submit review");
        }

        let posts = broker
            .read_board(&coord, Seq::ZERO, Some("main"), 100)
            .expect("read board");
        let rev_rec = broker
            .list_members()
            .expect("members")
            .into_iter()
            .find(|m| m.name == rev_t1_name)
            .expect("reviewer-t1");
        let advisory_post = posts
            .iter()
            .find(|p| p.text.contains("pdd_t1_spec") && p.text.contains("9.0/10"))
            .expect("synthesized advisory post");
        assert!(
            advisory_post
                .signals
                .addressed_members
                .iter()
                .any(|m| m == "reviewer-t1"),
            "advisory post must address @reviewer-t1: {:?}",
            advisory_post.text
        );
        assert!(rev_rec.is_addressed_by(advisory_post));
        broker.cleanup_spec_council_snapshots();
    }
}
