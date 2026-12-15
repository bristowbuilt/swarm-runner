//! Council orchestration on the broker: the status read path, the launch and fix-round guards,
//! judge naming across restarts, and the board posts that move a council from stage to stage.
//!
//! New council helpers go here, not in `broker_gates.rs`. The launch, submit and fix-round entry
//! points in `broker_gates.rs` call into this module.
//!
//! Slice A outline: every method documents its contract and returns the behavior the run had
//! before Slice A (or "not yet implemented" for a new read path) until implemented.
//! `tests/it/pdd_council_integrity.rs` holds the acceptance tests.

use serde_json::Value;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::core::council::{CouncilState, CouncilSubmitPayload, allocate_council_judge_ids};
use crate::core::error::CoreError;
use crate::core::types::MemberName;

impl SwarmBroker {
    /// `council_submit{stage:"status"}`: where the council stands and what to do next. Read-only.
    /// Blind council members never reach this (the MCP blind guards refuse `stage:"status"`).
    ///
    /// Returns an object with:
    /// - `stage`: `"status"`;
    /// - `active`: whether a whole-run council was started in this run;
    /// - `head_sha`, `fix_round`, `max_fix_rounds`, `expected_judges`, `submitted_judges` (the
    ///   expected judges whose Stage 1 submission is recorded): from the council state, or
    ///   `null` / `0` / empty when `active` is `false`;
    /// - `gate`: `{ "decision": <tag> }`, the tag of the council's gate decision at the current
    ///   `HEAD` (`pending`, `blocked_hard_gates`, `allow_done`, `trigger_remediation`,
    ///   `escalate_to_owner`), or `null` when no council is active or required;
    /// - `spec_council`: one `{ spec_id, commit_sha, status, expected_delegates,
    ///   submitted_delegates }` per spec-council review in this run;
    /// - `next_action`: one sentence naming the next `council_submit` stage and who calls it
    ///   (the judges still owed, `trace_audit`, the judges owing an `appeal` or `fix_verify`,
    ///   `start` or `start_fix_round` to re-anchor on a new `HEAD`, `downgrade`, or nothing).
    pub fn council_status(&self, actor: &MemberName) -> Result<Value, BrokerError> {
        let _ = actor;
        Err(not_yet_implemented("council_submit{stage:\"status\"}"))
    }

    /// The `"council"` field of `verify{action:"status"}`: `active`, `head_sha`, `fix_round`,
    /// `expected_judges`, `submitted_judges`, `gate` and `next_action` as in
    /// [`Self::council_status`]. `None` when no council is active and the completion gate does
    /// not require one.
    pub fn council_status_compact(&self) -> Result<Option<Value>, BrokerError> {
        Ok(None)
    }

    /// Refuses `council_submit{stage:"start"}` while the work is not all at the repository
    /// root's `HEAD`, with an error that names what to commit or merge first:
    /// 1. the repository root has uncommitted tracked or untracked changes, other than `.swarm`
    ///    and the worktree cache links; or
    /// 2. a live (not killed) builder in its own worktree has commits that are not merged into
    ///    the root's `HEAD`, or uncommitted tracked changes.
    pub fn check_council_launch_ready(&self) -> Result<(), BrokerError> {
        Ok(())
    }

    /// The judge names for a new council attempt of `count` judges: the first attempt prefix no
    /// member of this run (killed ones included) uses. See [`allocate_council_judge_ids`].
    pub fn next_council_judge_ids(&self, count: usize) -> Result<Vec<String>, BrokerError> {
        let names: Vec<String> = self
            .list_members()?
            .into_iter()
            .map(|m| m.name.as_str().to_owned())
            .collect();
        Ok(allocate_council_judge_ids(&names, count))
    }

    /// Marks every live `council-judge-*` member not named in `keep` as killed, and returns the
    /// names it retired. A restart on a new `HEAD` calls this for the earlier attempts' judges.
    ///
    /// A restart must leave the run consistent when it fails part-way: spawn the new judges
    /// first (or remove the ones already added), and only then save the new council state, so a
    /// failed restart never replaces the earlier state with one naming judges that do not exist.
    /// When adding a judge fails after others were added, the ones already added are removed or
    /// marked killed, and the earlier attempt keeps its saved state, its live judges and its
    /// snapshot directory: this is called only once every new judge exists.
    /// A retired judge's later submission is refused.
    pub fn retire_council_judges_except(
        &self,
        keep: &[String],
    ) -> Result<Vec<String>, BrokerError> {
        let _ = keep;
        Ok(Vec::new())
    }

    /// Refuses a council submission from a member that is killed, whatever the council state
    /// says: a judge killed while it is still an expected judge can no longer submit `judge`,
    /// `appeal` or `fix_verify`, and nothing is recorded. A member with no record, such as
    /// `@coordinator` under another name in a test, is not refused here.
    ///
    /// Slice A outline: nobody is refused until implemented.
    pub fn check_council_submitter_live(&self, actor: &MemberName) -> Result<(), BrokerError> {
        let _ = actor;
        Ok(())
    }

    /// Marks every post so far as answered by `actor` when it is a blind council member
    /// ([`crate::core::council::is_blind_council_member`]): its `last_post_seq` becomes the
    /// board's newest sequence number. A blind member cannot call `post_message`, so its
    /// accepted `council_submit` is its answer; without this the stall watchdog would report it
    /// stuck on its brief (an unanswered mention) as soon as it parks, and nudge it with
    /// `[stall]` posts. A later post that addresses it, such as an appeal or fix-verify
    /// dispatch, is unanswered again until its next accepted submission. Does nothing for any
    /// other member. Called by `submit_council` and `submit_spec_council_review` after the
    /// submission is saved and before any post that submission triggers; a failure is logged,
    /// never returned.
    ///
    /// Slice A outline: does nothing until implemented.
    pub fn record_council_member_answered(&self, actor: &MemberName) {
        let _ = actor;
    }

    /// Refuses a `trace_audit` from `@coordinator` while the run has a live (not killed)
    /// independent verifier: a reviewer, QA, visual critic or formal verifier that is not a
    /// blind council member. With none, the coordinator may submit it.
    pub fn check_trace_audit_actor(&self, actor: &MemberName) -> Result<(), BrokerError> {
        let _ = actor;
        Ok(())
    }

    /// Repo-relative paths the run changed between its base commit and the active council's
    /// `head_sha`, without `.swarm/**`; empty with no council, no base or outside git. Feeds
    /// [`CouncilState::submit_trace_audit_with_changed_files`].
    pub fn council_changed_files(&self) -> Result<Vec<String>, BrokerError> {
        Ok(Vec::new())
    }

    /// Refuses `start_fix_round` from `prev_head` to `target_head` unless the change between
    /// them carries a regression test
    /// ([`crate::core::council::fix_round_has_regression_test`]), with an error that asks for
    /// one before `start_fix_round` is called again.
    pub fn check_fix_round_regression_test(
        &self,
        prev_head: &str,
        target_head: &str,
    ) -> Result<(), BrokerError> {
        let _ = (prev_head, target_head);
        Ok(())
    }

    /// The text of `.council-diff/CHECK_RESULTS.txt`: one line per check or proof the
    /// verification ledger records on `head_sha` (kind, `pass` or `fail`, summary; a full
    /// `run_check` is the kind `full check`), with no member names and no `.swarm` paths. `None`
    /// when the ledger records nothing on `head_sha`.
    pub fn council_check_results(&self, head_sha: &str) -> Option<String> {
        let _ = head_sha;
        None
    }

    /// Posts the `#main` message that moves the council on after `payload` was applied and
    /// `state` saved. Called with no store lock held; a post that fails is logged, never
    /// returned, as the submission is already recorded. The sender is a system name, so the
    /// members it addresses are woken.
    ///
    /// 1. The Stage 1 `judge` submission that completes the panel: one post addressing
    ///    `@coordinator`, and each live independent verifier, with the finding counts as
    ///    `<n> P0`, `<n> P1`, `<n> P2` and the instruction to submit Stage 2 `trace_audit`.
    /// 2. A `trace_audit` that needs Stage 3: one post per judge in `appeal_targets`, addressing
    ///    only that judge, holding only its findings' ids and anonymized appeal bullets (`file`,
    ///    `line`, `citation`, `rationale`) and the `council_submit{stage:"appeal", ...}` call.
    ///    Never the auditor's own rationale or anything else from the board.
    /// 3. The `appeal` that completes Stage 3, and the `fix_verify` that completes a fix round:
    ///    one post addressing `@coordinator` with the gate decision tag (`allow_done`,
    ///    `trigger_remediation`, `escalate_to_owner` or `blocked_hard_gates`) and the next step.
    ///
    /// Any other submission posts nothing.
    pub fn post_council_auto_wakeup(
        &self,
        payload: &CouncilSubmitPayload,
        state: &CouncilState,
        response: &Value,
    ) {
        let _ = (payload, state, response);
    }
}

fn not_yet_implemented(what: &str) -> BrokerError {
    BrokerError::Core(CoreError::InvalidConfig(format!(
        "{what}: not yet implemented"
    )))
}
