use std::path::Path;
use std::time::Duration;

use chrono::Utc;

use crate::adapters::broker::{BrokerError, MergeReport, SwarmBroker};
use crate::adapters::config::CacheConfig;
use crate::adapters::git;
use crate::adapters::jigs::{CheckStatus, check_timeout, run_shell_within_limit};
use crate::adapters::store::BoardStore;
use crate::adapters::worktree_cache;
use crate::core::board::{BoardPost, MemberRecord};
use crate::core::check_mode::CheckMode;
use crate::core::completion::{
    BuilderTip, CompletionGateContext, CompletionGateResult, PddVerificationUpdate, QaSignOff,
    SafetyProof, SpecCommandOutcome, TicketGateStatus, VerificationLedger, apply_pdd_verification,
    approved_commits, classify_command_outcome, evaluate_completion_gate, is_independent_qa_role,
    validate_safety_proofs,
};
use crate::core::error::CoreError;
use crate::core::formal::FormalCheckRun;
use crate::core::mentions::parse_post_signals;
use crate::core::pdd::{LayerStatus, PddSpec};
use crate::core::ticket::{IMPLICIT_TICKET_ID, Ticket, assign_member, may_sign, ticket_of};
use crate::core::types::{MemberName, MemberState, ProofTier, RoleId, Seq, WorkflowMode};
use crate::core::verify_pack::VerificationPackRun;

const LEDGER_META_KEY: &str = "verification_ledger";
const TICKETS_META_KEY: &str = "tickets";
const WORKFLOW_MODE_META_KEY: &str = "workflow_mode";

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

    pub fn get_verification_ledger(&self) -> Result<VerificationLedger, BrokerError> {
        let guard = self.lock_store()?;
        match guard.get_meta(LEDGER_META_KEY)? {
            Some(raw) => Ok(serde_json::from_str(&raw).unwrap_or_default()),
            None => Ok(VerificationLedger::default()),
        }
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

    /// `clean_commit`: the checked tree was exactly commit `head` for the whole check.
    pub(super) fn record_check_outcome(
        &self,
        passed: bool,
        head: Option<&str>,
        mode: crate::core::check_mode::CheckMode,
        clean_commit: bool,
    ) {
        let _ = self.update_verification_ledger(|ledger| {
            ledger.last_check_passed = passed;
            ledger.last_check_head_sha = head.map(ToOwned::to_owned);
            ledger.last_check_mode = Some(mode);
            if mode.is_full() {
                ledger.last_full_check_head_sha = passed.then(|| head.unwrap_or("HEAD").to_owned());
            } else if !passed && ledger.last_full_check_head_sha.as_deref() == head {
                ledger.last_full_check_head_sha = None;
            }
            // A pass with uncommitted changes says nothing about the commit, so it is not added.
            if let Some(sha) = head
                && (!passed || (mode.is_full() && clean_commit))
            {
                ledger.full_check_passes.retain(|s| s != sha);
                if passed {
                    ledger.full_check_passes.push(sha.to_owned());
                    // ponytail: the newest 64 commits; an older one is checked again if needed.
                    let extra = ledger.full_check_passes.len().saturating_sub(64);
                    ledger.full_check_passes.drain(..extra);
                }
            }
        });
    }

    pub fn record_visual_qa_outcome(
        &self,
        passed: bool,
        screenshots: Vec<String>,
        smoke_passed: bool,
    ) {
        if let Ok(guard) = self.lock_store() {
            let _ = Self::record_visual_qa_in(&guard, passed, screenshots, smoke_passed);
        }
    }

    /// The visual-QA fields of the ledger, read and written through a store the caller already
    /// holds, so they can share the caller's transaction. An error reaches the caller.
    pub(super) fn record_visual_qa_in(
        store: &BoardStore,
        passed: bool,
        screenshots: Vec<String>,
        smoke_passed: bool,
    ) -> Result<(), BrokerError> {
        let mut ledger: VerificationLedger = match store.get_meta(LEDGER_META_KEY)? {
            Some(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            None => VerificationLedger::default(),
        };
        ledger.last_visual_qa_passed = passed;
        if !screenshots.is_empty() {
            ledger.last_visual_qa_screenshots = screenshots;
        }
        if smoke_passed {
            ledger.smoke_checks_passed = true;
        }
        store.set_meta(LEDGER_META_KEY, &serde_json::to_string(&ledger)?)?;
        Ok(())
    }

    /// Updates a PDD spec's 3-layer verification stack (`L1`, `L2`, `L3`, `mutation_kill_rate_pct`)
    /// with mechanical separation-of-duties (builders cannot self-certify).
    pub fn record_pdd_verification(
        &self,
        actor: &MemberName,
        spec_id: &str,
        update: &PddVerificationUpdate,
    ) -> Result<PddSpec, BrokerError> {
        self.record_pdd_verification_in(actor, spec_id, update, None)
    }

    /// As [`Self::record_pdd_verification`], naming the member whose workspace holds the built
    /// work. A Layer 1 pass runs the spec's commands there; without `member` that is the spec's
    /// builder when it has exactly one, otherwise the caller.
    pub fn record_pdd_verification_in(
        &self,
        actor: &MemberName,
        spec_id: &str,
        update: &PddVerificationUpdate,
        member: Option<&MemberName>,
    ) -> Result<PddSpec, BrokerError> {
        let load = |guard: &BoardStore| -> Result<(RoleId, PddSpec), BrokerError> {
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
        };
        let (role, spec) = load(&*self.lock_store()?)?;
        if update.l1_invariants == Some(LayerStatus::Pass) {
            // Refuse a caller who may not record before spending minutes on the commands, which
            // run with the store guard released: every board call needs it.
            apply_pdd_verification(&mut spec.clone(), actor, role, update)?;
            if spec.test_command.is_some() {
                let sole_builder = match spec.assigned_builders.as_slice() {
                    [only] => Some(only),
                    _ => None,
                };
                let target = member.or(sole_builder).unwrap_or(actor);
                let workspace = self.live_workspace(
                    actor,
                    target,
                    "record_verification",
                    "a Layer 1 pass runs the spec's tests where the built work is, so pass `member` to name a member whose workspace has it",
                )?;
                check_spec_passes(
                    actor,
                    target,
                    &workspace,
                    &spec,
                    &self.project_config().cache,
                    check_timeout(),
                )?;
            }
        }
        let guard = self.lock_store()?;
        let (role, mut spec) = load(&guard)?;
        apply_pdd_verification(&mut spec, actor, role, update)?;
        guard.save_pdd_spec(&spec)?;
        Ok(spec)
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
                "role '{}' cannot record independent QA sign-off; must be qa, reviewer, seam-reviewer, formal-verifier, visual-critic, tester, or challenger",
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
        let signoff = QaSignOff {
            verifier: actor.clone(),
            role: actor_role,
            approved,
            summary: summary.trim().to_owned(),
            evidence: evidence.trim().to_owned(),
            checks_run,
            recorded_at_utc: Utc::now().to_rfc3339(),
            ticket: builder
                .as_ref()
                .and_then(|b| ticket_of(&tickets, b))
                .map(|t| t.id.clone()),
            builder,
            commit_sha: commit,
            safety_proofs,
        };
        self.update_verification_ledger(|ledger| ledger.qa_sign_offs.push(signoff.clone()))?;
        // A merge that fails or waits never fails the sign-off. A whole-run approval makes no
        // builder ready, and a merge after it would move HEAD off the commit just approved.
        let merged = (approved && !whole_run)
            .then(|| self.merge_ready().ok())
            .flatten();
        Ok((signoff, merged))
    }

    /// Appends a persistent verification pack run to the ledger, retaining the newest 32 entries.
    pub fn record_verification_pack_run(
        &self,
        run: VerificationPackRun,
    ) -> Result<(), BrokerError> {
        self.update_verification_ledger(|ledger| {
            ledger.verification_packs.push(run);
            let extra = ledger.verification_packs.len().saturating_sub(32);
            ledger.verification_packs.drain(..extra);
        })
    }

    /// Appends a formal TLA+/TLC model-check run to the ledger, retaining the newest 32 entries.
    pub fn record_formal_check_run(&self, run: FormalCheckRun) -> Result<(), BrokerError> {
        self.update_verification_ledger(|ledger| {
            ledger.formal_checks.push(run);
            let extra = ledger.formal_checks.len().saturating_sub(32);
            ledger.formal_checks.drain(..extra);
        })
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
            return Err(refuse(format!(
                "the full check fails on '@{target}' at {}; run `run_check{{member:\"{target}\"}}` to see why",
                commit.unwrap_or("HEAD")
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
        let is_git = git::is_git_repo(self.repo_root());
        Ok(self.builder_tips_from(&self.list_members()?, is_git))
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
        let root = self.repo_root();
        members
            .iter()
            .filter(|m| m.role == RoleId::Builder)
            .map(|m| {
                let tip = is_git
                    .then(|| git::head_sha(Path::new(&m.workspace_path)).ok())
                    .flatten();
                let merged = !is_git
                    || tip
                        .as_deref()
                        .is_some_and(|t| git::is_ancestor(root, t, target));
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
        let workflow_mode = self.get_workflow_mode()?;
        let proof_tier = self.get_proof_tier()?;
        let ledger = self.get_verification_ledger()?;
        let specs = self.list_pdd_specs()?;
        let has_builders = self
            .list_members()?
            .iter()
            .any(|m| m.role == RoleId::Builder);
        let builders = self.builder_tips()?;

        let (current_head_sha, changed_files, unreviewed) = if git::is_git_repo(self.repo_root()) {
            let head = git::head_sha(self.repo_root()).ok();
            let base = self.lock_store()?.get_meta("base_sha")?;
            let changed: Vec<String> =
                git::changed_files_since(self.repo_root(), base.as_deref().unwrap_or("HEAD"))
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| p != ".swarm" && !p.starts_with(".swarm/"))
                    .collect();
            let unreviewed = match (&head, &base) {
                (Some(head), Some(base)) => self.unreviewed_commits(base, head, &ledger, &builders),
                _ => Vec::new(),
            };
            (head, changed, unreviewed)
        } else {
            (None, Vec::new(), Vec::new())
        };

        let frontend_ui_active = self
            .project_config()
            .project
            .domains
            .iter()
            .any(|d| d.eq_ignore_ascii_case("frontend-ui"));
        let ui_files_changed = changed_files.iter().any(|p| is_ui_file(p));
        let pack_names: Vec<String> =
            crate::adapters::verify_pack::discover_verification_packs(self.repo_root())
                .into_iter()
                .map(|p| p.name)
                .collect();

        let tickets: Vec<TicketGateStatus> = self
            .get_tickets()?
            .into_iter()
            .map(|t| TicketGateStatus {
                id: t.id,
                has_builder: !t.builders.is_empty(),
                merged: t.merged_sha.is_some(),
            })
            .collect();
        Ok(evaluate_completion_gate(&CompletionGateContext {
            workflow_mode,
            proof_tier,
            current_head_sha: current_head_sha.as_deref(),
            changed_files_count: changed_files.len(),
            has_builders,
            builders: &builders,
            tickets: &tickets,
            specs: &specs,
            ledger: &ledger,
            frontend_ui_active,
            ui_files_changed,
            override_reason,
            min_mutation_kill_rate: proof_tier
                .min_mutation_kill_rate()
                .filter(|_| self.project_config().project.mutation_testing),
            unreviewed_commits: &unreviewed,
            discovered_verification_packs: &pack_names,
        }))
    }

    /// Commits in `base..head` that no standing approval covers (see [`approved_commits`]) and
    /// that are not merge commits the merge queue made. If git cannot list them, HEAD itself is
    /// reported; an approval at HEAD covers everything.
    fn unreviewed_commits(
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
        match git::commits_not_covered(self.repo_root(), base, head, &covered) {
            Ok(commits) => commits
                .into_iter()
                .filter(|c| !ledger.queue_merges.contains(c))
                .collect(),
            Err(_) => vec![head.to_owned()],
        }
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
        let gate = self.evaluate_completion_gate(override_gate_reason)?;
        if !gate.passed {
            let reasons: Vec<String> = gate
                .blockers
                .iter()
                .map(|b| format!("- [{}] {}: {}", b.code, b.title, b.detail))
                .collect();
            return Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: sender.as_str().to_owned(),
                action: "close_swarm",
                reason: format!(
                    "Completion gate blocked terminal [done]:\n{}\nResolve the gate(s) above. Pass `override_gate_reason` (>= 10 chars) only for a gate that cannot apply to this run (for example, the work lives in another repository); the owner is shown that reason.",
                    reasons.join("\n")
                ),
            }));
        }

        let final_text = if let Some(reason) = gate.override_reason {
            let _ = self.update_verification_ledger(|ledger| {
                ledger.gate_override_reason = Some(reason.clone());
            });
            format!("{}\n\n[gate-override: {reason}]", text.trim())
        } else {
            text.to_owned()
        };

        self.post_message(sender, channel, &final_text)
    }

    /// Diagnoses whether a non-coordinator worker just ended a turn prematurely (e.g. waiting on a
    /// backgrounded command or parking right after an `[fyi]` status post without `[done]` or an
    /// `@mention` handoff), so the supervisor can auto-continue it immediately instead of waiting
    /// 3–5 minutes for the stall watchdog.
    pub(crate) fn diagnose_premature_park(
        &self,
        member: &MemberName,
        pre_turn_head_seq: Seq,
        had_activity: bool,
    ) -> Option<PrematureParkReason> {
        if member.is_coordinator() {
            return None;
        }
        let guard = self.lock_store().ok()?;
        let member_rec = guard.get_member(member).ok()??;
        let head = guard.head_seq().ok()?;
        let since = Seq(head.as_u64().saturating_sub(200));
        let posts = guard.read_posts(since, Some("*"), 200).ok()?;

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
                    && !p.signals.is_done()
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
}

/// What to do about a file that makes a builder's worktree differ from its commit.
const CHECK_MADE_FILE_HINT: &str = "A file the check itself creates comes back when deleted: commit it or add it to .gitignore (the coordinator can let the builder change that path with `swarm{action:\"own\"}`).";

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

fn signoff_refused(actor: &MemberName, reason: String) -> BrokerError {
    BrokerError::Core(CoreError::PermissionDenied {
        actor: actor.as_str().to_owned(),
        action: "record_signoff",
        reason,
    })
}

fn is_ui_file(path: &str) -> bool {
    if path.starts_with("ui/") || path.starts_with("UI/") {
        return true;
    }
    let Some(ext) = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
    else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "html" | "css" | "scss" | "tsx" | "jsx" | "vue" | "svelte"
    )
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

/// Refuses a spec lock unless, in the author's `workspace` at exactly `commit` with nothing
/// uncommitted or untracked, `build_command` (if any) succeeds and `test_command` fails: tests
/// that pass before anything is implemented prove nothing. The workspace must still be at
/// `commit` and untouched after the commands. A spec without `test_command` passes unchecked.
pub(super) fn check_spec_fails_against_outlines(
    actor: &MemberName,
    repo_root: &Path,
    workspace: &Path,
    commit: &str,
    spec: &PddSpec,
    cache: &CacheConfig,
    limit: Option<Duration>,
) -> Result<(), BrokerError> {
    let Some(test_command) = spec.test_command.as_deref() else {
        return Ok(());
    };
    let refuse = |reason: String| {
        BrokerError::Core(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action: "lock_spec",
            reason,
        })
    };
    let where_ = workspace.display();
    let at_commit_and_pristine = |after: &str| -> Result<(), BrokerError> {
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
        // An author on the main checkout has the untracked run directory `.swarm/`; a worktree
        // has the harness's cache links. Ignored files (`target/`) are not listed.
        let mut skip = worktree_cache::warmer_links(repo_root, workspace);
        skip.push(".swarm");
        if !git::is_worktree_pristine(workspace, &skip)? {
            return Err(refuse(format!(
                "the spec author's workspace {where_} has uncommitted or untracked files{after}; commit the spec and outlines (tests included), then lock at the new commit"
            )));
        }
        Ok(())
    };
    at_commit_and_pristine("")?;
    let run = |command: &str| run_spec_command(command, workspace, cache, limit).map_err(refuse);
    if let Some(build) = spec.build_command.as_deref() {
        let (code, tail) = run(build)?;
        match classify_command_outcome(code, &tail) {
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
    // A result only counts for `commit` if nothing moved or wrote tracked files meanwhile.
    at_commit_and_pristine(" after the spec's commands ran")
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
        match classify_command_outcome(code, &tail) {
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
                ProofTier::Stateful,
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
