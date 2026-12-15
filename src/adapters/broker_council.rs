//! Council orchestration on the broker: the status read path, the launch and fix-round guards,
//! judge naming across restarts, and the board posts that move a council from stage to stage.
//!
//! New council helpers go here, not in `broker_gates.rs`. The launch, submit and fix-round entry
//! points in `broker_gates.rs` call into this module.
//! `tests/it/pdd_council_integrity.rs` holds the acceptance tests.

use serde_json::{Value, json};

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::git;
use crate::core::council::{
    CouncilAwaiting, CouncilGateDecision, CouncilState, CouncilSubmitPayload, FindingSeverity,
    TraceAuditOutcome, TriageDisposition, allocate_council_judge_ids,
    fix_round_has_regression_test, is_blind_council_member, is_council_judge_identity,
};
use crate::core::error::CoreError;
use crate::core::types::{MemberName, MemberState, RoleId};

/// The system sender of the council's own board posts, so the members they address are woken.
const COUNCIL_SENDER: &str = "council";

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
    pub fn council_status(&self, _actor: &MemberName) -> Result<Value, BrokerError> {
        let (state, decision) = self.council_gate_view()?;
        let mut out = self.council_summary(state.as_ref(), decision.as_ref());
        let spec_council: Vec<Value> = self
            .list_spec_council_states()?
            .into_iter()
            .map(|s| {
                json!({
                    "spec_id": s.spec_id,
                    "commit_sha": s.commit_sha,
                    "status": s.status,
                    "expected_delegates": s.expected_delegates,
                    "submitted_delegates": s.submissions.keys().collect::<Vec<_>>(),
                })
            })
            .collect();
        out["stage"] = json!("status");
        out["max_fix_rounds"] = json!(state.as_ref().map_or(0, |s| s.max_fix_rounds));
        out["spec_council"] = json!(spec_council);
        Ok(out)
    }

    /// The `"council"` field of `verify{action:"status"}`: `active`, `head_sha`, `fix_round`,
    /// `expected_judges`, `submitted_judges`, `gate` and `next_action` as in
    /// [`Self::council_status`]. `None` when no council is active and the completion gate does
    /// not require one.
    pub fn council_status_compact(&self) -> Result<Option<Value>, BrokerError> {
        let (state, decision) = self.council_gate_view()?;
        if state.is_none() && decision.is_none() {
            return Ok(None);
        }
        Ok(Some(
            self.council_summary(state.as_ref(), decision.as_ref()),
        ))
    }

    fn council_summary(
        &self,
        state: Option<&CouncilState>,
        decision: Option<&CouncilGateDecision>,
    ) -> Value {
        let submitted: Vec<&String> = state.map_or_else(Vec::new, |s| {
            s.expected_judges
                .iter()
                .filter(|j| s.judge_submissions.contains_key(j.as_str()))
                .collect()
        });
        json!({
            "active": state.is_some(),
            "head_sha": state.map(|s| s.head_sha.clone()),
            "fix_round": state.map_or(0, |s| s.fix_round),
            "expected_judges": state.map_or_else(Vec::new, |s| s.expected_judges.clone()),
            "submitted_judges": submitted,
            "gate": decision.map(|d| json!({ "decision": gate_tag(d) })),
            "next_action": self.council_next_action(state, decision),
        })
    }

    fn council_next_action(
        &self,
        state: Option<&CouncilState>,
        decision: Option<&CouncilGateDecision>,
    ) -> String {
        let Some(state) = state else {
            return if decision.is_some() {
                "@coordinator: call council_submit{stage:\"start\"} to start the required 2-judge blind council (or, with owner approval when only one provider family is available, council_submit{stage:\"downgrade\"}).".to_owned()
            } else {
                "No council is active or required; nothing to do.".to_owned()
            };
        };
        if self
            .current_head_sha()
            .is_some_and(|head| head != state.head_sha)
        {
            return format!(
                "HEAD moved past the council's commit {}: @coordinator re-anchors with council_submit{{stage:\"start_fix_round\"}} after a fix, or council_submit{{stage:\"start\"}} to restart the council on HEAD.",
                state.head_sha
            );
        }
        match state.awaiting() {
            CouncilAwaiting::Judges(owed) => format!(
                "Waiting on Stage 1 council_submit{{stage:\"judge\"}} from {}.",
                at_list(&owed)
            ),
            CouncilAwaiting::TraceAudit => "Stage 1 is complete: a live independent verifier (or @coordinator when none is live) submits council_submit{stage:\"trace_audit\"}.".to_owned(),
            CouncilAwaiting::Appeals(owed) => format!(
                "Waiting on Stage 3 council_submit{{stage:\"appeal\"}} from {}.",
                at_list(&owed)
            ),
            CouncilAwaiting::FixVerify(owed) => format!(
                "Waiting on council_submit{{stage:\"fix_verify\"}} for fix round {} from {}.",
                state.fix_round,
                at_list(&owed)
            ),
            CouncilAwaiting::Nothing => match decision {
                Some(CouncilGateDecision::AllowDone {
                    hard_gates_passed: true,
                    ..
                }) => "The council passed; nothing more to submit.".to_owned(),
                Some(CouncilGateDecision::TriggerRemediation { .. }) => "@coordinator: land a fix with a regression test for the surviving P0/P1 findings, then call council_submit{stage:\"start_fix_round\"}.".to_owned(),
                Some(CouncilGateDecision::EscalateToOwner { .. }) => "@coordinator: no fix round is left; escalate the surviving P0/P1 findings to the owner, or council_submit{stage:\"downgrade\"} with the owner's approval.".to_owned(),
                _ => "@coordinator: pass the hard gates on HEAD (a full run_check and the other completion checks); nothing more to submit to the council.".to_owned(),
            },
        }
    }

    /// Refuses a same-HEAD council restart when the active council already completed on
    /// `head_sha` with surviving P0/P1 findings (`TriggerRemediation` or `EscalateToOwner`),
    /// because overwriting `CouncilState` on the same `HEAD` would erase findings and reset
    /// `fix_round`. Restarting on a new `HEAD`, or recovering a `Pending` council, remains allowed.
    pub(crate) fn check_council_restart_allowed(&self, head_sha: &str) -> Result<(), BrokerError> {
        let Some(existing) = self.get_council_state()? else {
            return Ok(());
        };
        if existing.head_sha != head_sha {
            return Ok(());
        }
        let decision = existing.evaluate_gate(true);
        if matches!(
            decision,
            CouncilGateDecision::TriggerRemediation { .. }
                | CouncilGateDecision::EscalateToOwner { .. }
        ) {
            return Err(launch_refused(&format!(
                "active council on HEAD `{head_sha}` already completed with surviving P0/P1 findings (`{}`); land a fix with a regression test and call `council_submit{{stage:\"start_fix_round\"}}`, or escalate to the owner / call `council_submit{{stage:\"downgrade\"}}` with owner approval — restarting on the same HEAD would wipe findings and reset fix_round",
                gate_tag(&decision)
            )));
        }
        Ok(())
    }

    /// Refuses `council_submit{stage:"start"}` while the work is not all at the repository
    /// root's `HEAD`, with an error that names what to commit or merge first:
    /// 1. the repository root has uncommitted tracked or untracked changes, other than `.swarm`
    ///    and the worktree cache links; or
    /// 2. a live (not killed) builder in its own worktree has commits that are not merged into
    ///    the root's `HEAD`, or uncommitted tracked changes.
    pub fn check_council_launch_ready(&self) -> Result<(), BrokerError> {
        let root = self.repo_root();
        let dirty = git::uncommitted_paths(root, &[".swarm"])?;
        if !dirty.is_empty() {
            return Err(launch_refused(&format!(
                "the repository root has uncommitted changes ({}); commit them (or remove them) so the council reviews the work at HEAD, then start again",
                dirty.join(", ")
            )));
        }
        let root_head = git::head_sha(root)?;
        let canon_root =
            crate::adapters::platform::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        for m in self.list_members()? {
            if m.role != RoleId::Builder || m.state == MemberState::Killed {
                continue;
            }
            let ws = std::path::Path::new(&m.workspace_path);
            let own_worktree = ws.is_dir()
                && crate::adapters::platform::canonicalize(ws).map_or(true, |c| c != canon_root);
            if !own_worktree {
                continue;
            }
            let tip = git::head_sha(ws)?;
            if tip != root_head && !git::is_ancestor(root, &tip, &root_head) {
                return Err(launch_refused(&format!(
                    "@{} has commits not merged into the repository root's HEAD; merge them (swarm{{action:\"merge\"}}) or kill the builder, then start again",
                    m.name
                )));
            }
            let mut skip = crate::adapters::worktree_cache::warmer_links(root, ws);
            skip.push(".swarm");
            let uncommitted = git::uncommitted_tracked_paths(ws, &skip)?;
            if !uncommitted.is_empty() {
                return Err(launch_refused(&format!(
                    "@{} has uncommitted changes in its worktree ({}); have it commit and merge them first, then start again",
                    m.name,
                    uncommitted.join(", ")
                )));
            }
        }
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
    /// names it retired. A restart on a new `HEAD` calls this for the earlier attempts' judges,
    /// only once every new judge exists. A retired judge's later submission is refused.
    pub fn retire_council_judges_except(
        &self,
        keep: &[String],
    ) -> Result<Vec<String>, BrokerError> {
        let retire: Vec<String> = self
            .list_members()?
            .into_iter()
            .filter(|m| {
                m.state != MemberState::Killed
                    && is_council_judge_identity(m.name.as_str())
                    && !keep.iter().any(|k| k == m.name.as_str())
            })
            .map(|m| m.name.as_str().to_owned())
            .collect();
        self.kill_council_members(&retire)?;
        Ok(retire)
    }

    /// Marks each of `names` killed (as the coordinator), stopping its actor.
    pub(crate) fn kill_council_members(&self, names: &[String]) -> Result<(), BrokerError> {
        let coordinator = MemberName::coordinator();
        for name in names {
            self.kill_worker(&coordinator, name)?;
        }
        Ok(())
    }

    /// Refuses a council submission from a member that is killed, whatever the council state
    /// says: a judge killed while it is still an expected judge can no longer submit `judge`,
    /// `appeal` or `fix_verify`, and nothing is recorded. A member with no record, such as
    /// `@coordinator` under another name in a test, is not refused here.
    pub fn check_council_submitter_live(&self, actor: &MemberName) -> Result<(), BrokerError> {
        let killed = self
            .lock_store()?
            .get_member(actor)?
            .is_some_and(|m| m.state == MemberState::Killed);
        if killed {
            return Err(BrokerError::Core(CoreError::PermissionDenied {
                actor: actor.as_str().to_owned(),
                action: "council_submit",
                reason: format!(
                    "'@{actor}' is killed or retired and can no longer submit to the council"
                ),
            }));
        }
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
    pub fn record_council_member_answered(&self, actor: &MemberName) {
        if !is_blind_council_member(actor.as_str()) {
            return;
        }
        let result = (|| -> Result<(), BrokerError> {
            let guard = self.lock_store()?;
            if let Some(mut member) = guard.get_member(actor)? {
                member.last_post_seq = guard.head_seq()?;
                guard.update_member(&member)?;
            }
            Ok(())
        })();
        if let Err(err) = result {
            tracing::warn!(member = %actor, error = %err, "could not mark council submission as answered");
        }
    }

    /// Refuses a `trace_audit` from `@coordinator` while the run has a live (not killed)
    /// independent verifier: a reviewer, QA, visual critic or formal verifier that is not a
    /// blind council member. With none, the coordinator may submit it.
    pub fn check_trace_audit_actor(&self, actor: &MemberName) -> Result<(), BrokerError> {
        if !actor.is_coordinator() {
            return Ok(());
        }
        let verifiers = self.live_independent_verifiers()?;
        if verifiers.is_empty() {
            return Ok(());
        }
        Err(BrokerError::Core(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action: "council_submit",
            reason: format!(
                "@coordinator may not submit Stage 2 trace_audit while an independent verifier is live; ask {} to submit it",
                at_list(&verifiers)
            ),
        }))
    }

    /// Live (not killed) reviewers, QA, visual critics and formal verifiers that are not blind
    /// council members.
    fn live_independent_verifiers(&self) -> Result<Vec<String>, BrokerError> {
        Ok(self
            .list_members()?
            .into_iter()
            .filter(|m| {
                m.state != MemberState::Killed
                    && crate::core::completion::is_independent_qa_role(m.role)
                    && !is_blind_council_member(m.name.as_str())
            })
            .map(|m| m.name.as_str().to_owned())
            .collect())
    }

    /// Repo-relative paths the run changed between its base commit and the active council's
    /// `head_sha`, without `.swarm/**`; empty with no council, no base or outside git. Feeds
    /// [`CouncilState::submit_trace_audit_with_changed_files`].
    pub fn council_changed_files(&self) -> Result<Vec<String>, BrokerError> {
        let Some(state) = self.get_council_state()? else {
            return Ok(Vec::new());
        };
        let Some(base) = self.base_sha()?.filter(|s| !s.trim().is_empty()) else {
            return Ok(Vec::new());
        };
        if !git::is_git_repo(self.repo_root()) {
            return Ok(Vec::new());
        }
        Ok(
            git::committed_diff_files(self.repo_root(), &base, &state.head_sha)?
                .into_iter()
                .filter(|f| crate::core::council::is_council_judge_path_allowed(f))
                .collect(),
        )
    }

    /// Refuses `start_fix_round` from `prev_head` to `target_head` unless the change between
    /// them carries a regression test
    /// ([`crate::core::council::fix_round_has_regression_test`]), counting only added or modified
    /// test files that themselves contain at least one added non-whitespace line so deleting a
    /// test file or committing a blank/delete-only test change cannot satisfy the gate.
    pub fn check_fix_round_regression_test(
        &self,
        prev_head: &str,
        target_head: &str,
    ) -> Result<(), BrokerError> {
        let repo = self.repo_root();
        let files = git::committed_added_or_modified_files(repo, prev_head, target_head)?;
        let patch = git::diff_patch_between(repo, prev_head, target_head)?;
        let added_files = files_with_non_empty_additions(&patch);
        let files_with_additions: Vec<String> = files
            .into_iter()
            .filter(|f| added_files.contains(f))
            .collect();
        if !added_files.is_empty() && fix_round_has_regression_test(&files_with_additions, &patch) {
            return Ok(());
        }
        Err(BrokerError::Core(CoreError::InvalidConfig(format!(
            "the fix in {prev_head}..{target_head} carries no regression test (no test file changed with added lines and no #[test] added); land a regression test for the surviving P0/P1 findings, then call council_submit{{stage:\"start_fix_round\"}} again"
        ))))
    }

    /// The text of `.council-diff/CHECK_RESULTS.txt`: one line per check or proof the
    /// verification ledger records on `head_sha` (kind, `pass` or `fail`, summary; a full
    /// `run_check` is the kind `full check`), with no member names, host paths, or `.swarm` paths.
    /// `None` when the ledger records nothing on `head_sha`.
    pub fn council_check_results(&self, head_sha: &str) -> Option<String> {
        use crate::core::completion::ProofKind;

        let ledger = self.get_verification_ledger().ok()?;
        let names: Vec<String> = self
            .list_members()
            .map(|ms| ms.into_iter().map(|m| m.name.as_str().to_owned()).collect())
            .unwrap_or_default();
        let host_paths = self.host_redaction_paths();
        let lines: Vec<String> = ledger
            .proofs
            .iter()
            .filter(|p| {
                p.commit_sha.as_deref() == Some(head_sha) && p.kind != ProofKind::ReviewSignOff
            })
            .map(|p| {
                let kind = match p.kind {
                    ProofKind::FullCheck => "full check",
                    ProofKind::SpecTests => "spec tests",
                    ProofKind::BlastRadius => "blast radius",
                    ProofKind::VerificationPack => "verification pack",
                    ProofKind::VisualQa => "visual qa",
                    ProofKind::FormalModel => "formal model",
                    ProofKind::MutationCheck => "mutation check",
                    ProofKind::ReviewSignOff => "review sign-off",
                    ProofKind::Benchmark => "benchmark",
                };
                let verdict = if p.passed { "pass" } else { "fail" };
                let summary = redact_check_summary(&p.summary, &names, &host_paths);
                format!("- {kind}: {verdict} - {summary}")
            })
            .collect();
        (!lines.is_empty())
            .then(|| format!("Checks recorded on {head_sha}:\n{}\n", lines.join("\n")))
    }

    fn host_redaction_paths(&self) -> Vec<(String, &'static str)> {
        let mut pairs: Vec<(String, &'static str)> = Vec::new();
        for (path, label) in [
            (self.run_dir().to_path_buf(), "[run-dir]"),
            (self.repo_root().to_path_buf(), "[repo]"),
        ] {
            let raw = path.to_string_lossy().into_owned();
            if raw.len() > 1 {
                pairs.push((raw, label));
            }
            if let Ok(canon) = crate::adapters::platform::canonicalize(&path) {
                let canon_str = canon.to_string_lossy().into_owned();
                if canon_str.len() > 1 {
                    pairs.push((canon_str, label));
                }
            }
        }
        // Longer prefixes first so a run_dir nested under repo_root maps to `[run-dir]`.
        pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        pairs.dedup_by(|a, b| a.0 == b.0);
        pairs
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
    ///    Never the auditor's own rationale or anything else from the board. When a `trace_audit`
    ///    needs no Stage 3 appeals, posts the gate outcome addressing `@coordinator`.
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
        let posts = match payload {
            CouncilSubmitPayload::Judge(_)
                if state.trace_audit.is_none()
                    && matches!(state.awaiting(), CouncilAwaiting::TraceAudit) =>
            {
                self.stage1_complete_post(state).map(|p| vec![p])
            }
            CouncilSubmitPayload::TraceAudit(audit) => {
                let appeals = appeal_posts(&audit.entries, response.get("outcome").cloned());
                if appeals.is_empty() {
                    self.gate_outcome_post("Stage 2 trace audit is complete")
                        .map(|p| vec![p])
                } else {
                    Ok(appeals)
                }
            }
            CouncilSubmitPayload::Appeal(_)
                if !matches!(state.awaiting(), CouncilAwaiting::Appeals(_)) =>
            {
                self.gate_outcome_post("Stage 3 appeals are complete")
                    .map(|p| vec![p])
            }
            CouncilSubmitPayload::FixVerify(_)
                if !matches!(state.awaiting(), CouncilAwaiting::FixVerify(_)) =>
            {
                self.gate_outcome_post(&format!(
                    "Fix round {} verification is complete",
                    state.fix_round
                ))
                .map(|p| vec![p])
            }
            _ => Ok(Vec::new()),
        };
        let result = posts.and_then(|texts| {
            let sender = MemberName::parse_any(COUNCIL_SENDER)?;
            for text in texts {
                self.post_message(&sender, Some("main"), &text)?;
            }
            Ok(())
        });
        if let Err(err) = result {
            tracing::warn!(error = %err, "could not post the council's wake-up");
        }
    }

    fn stage1_complete_post(&self, state: &CouncilState) -> Result<String, BrokerError> {
        let count = |sev: FindingSeverity| {
            state
                .judge_submissions
                .values()
                .flat_map(|s| s.findings.iter())
                .filter(|f| f.severity == sev)
                .count()
        };
        let mut addressed = vec!["coordinator".to_owned()];
        addressed.extend(self.live_independent_verifiers()?);
        Ok(format!(
            "{} Council Stage 1 is complete at `{}`: {} P0, {} P1, {} P2. An independent verifier (or @coordinator when none is live) now submits Stage 2 council_submit{{stage:\"trace_audit\", entries:[...]}} triaging every P0/P1 finding.",
            at_list(&addressed),
            state.head_sha,
            count(FindingSeverity::P0),
            count(FindingSeverity::P1),
            count(FindingSeverity::P2),
        ))
    }

    fn gate_outcome_post(&self, what: &str) -> Result<String, BrokerError> {
        let (_, decision) = self.council_gate_view()?;
        let next = match &decision {
            Some(CouncilGateDecision::AllowDone {
                hard_gates_passed: true,
                ..
            }) => "the council gate is passed; [done] may proceed once every other gate passes.",
            Some(CouncilGateDecision::TriggerRemediation { .. }) => {
                "land a fix with a regression test for the surviving P0/P1 findings, then call council_submit{stage:\"start_fix_round\"}."
            }
            Some(CouncilGateDecision::EscalateToOwner { .. }) => {
                "no fix round is left: escalate the surviving P0/P1 findings to the owner, or council_submit{stage:\"downgrade\"} with the owner's approval."
            }
            _ => "pass the hard gates on HEAD (a full run_check and the other completion checks).",
        };
        let tag = decision.as_ref().map_or("none", gate_tag);
        Ok(format!(
            "@coordinator {what}: council gate decision `{tag}`. Next: {next}"
        ))
    }
}

/// The per-judge Stage 3 posts of a trace audit that needs appeals: only the appealed findings'
/// ids and anonymized bullets, never the auditor's rationale.
fn appeal_posts(
    entries: &[crate::core::council::TriageEntry],
    outcome: Option<Value>,
) -> Vec<String> {
    let Some(outcome) = outcome.and_then(|o| serde_json::from_value::<TraceAuditOutcome>(o).ok())
    else {
        return Vec::new();
    };
    if !outcome.needs_stage3_appeal {
        return Vec::new();
    }
    outcome
        .appeal_targets
        .iter()
        .map(|(judge_id, finding_ids)| {
            let mut lines = vec![format!(
                "@{judge_id} Council Stage 3: the trace audit appeals your finding(s) [{}]. Anonymized appeal evidence:",
                finding_ids.join(", ")
            )];
            for entry in entries.iter().filter(|e| {
                &e.judge_id == judge_id
                    && e.disposition == TriageDisposition::AppealDefensible
                    && finding_ids.contains(&e.finding_id)
            }) {
                for b in &entry.appeal_bullets {
                    let at = b
                        .line
                        .map_or_else(|| b.file.clone(), |line| format!("{}:{line}", b.file));
                    lines.push(format!(
                        "- {}: `{at}` - {} - {}",
                        entry.finding_id, b.citation, b.rationale
                    ));
                }
            }
            lines.push(format!(
                "Rule on each with council_submit{{stage:\"appeal\", judge_id:\"{judge_id}\", decisions:[{{finding_id, ruling:\"uphold\"|\"dismiss\", rationale}}]}}."
            ));
            lines.join("\n")
        })
        .collect()
}

fn gate_tag(decision: &CouncilGateDecision) -> &'static str {
    match decision {
        CouncilGateDecision::Pending { .. } => "pending",
        CouncilGateDecision::BlockedHardGates { .. } => "blocked_hard_gates",
        CouncilGateDecision::AllowDone { .. } => "allow_done",
        CouncilGateDecision::TriggerRemediation { .. } => "trigger_remediation",
        CouncilGateDecision::EscalateToOwner { .. } => "escalate_to_owner",
    }
}

fn at_list(names: &[String]) -> String {
    names
        .iter()
        .map(|n| format!("@{n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A ledger summary with host paths, member names, and `.swarm` paths replaced, for blind judges.
fn redact_check_summary(
    summary: &str,
    member_names: &[String],
    host_paths: &[(String, &str)],
) -> String {
    let mut out = summary.replace(['\n', '\r'], " ");
    for (path, label) in host_paths {
        out = replace_ignore_ascii_case(&out, path, label);
    }
    for name in member_names {
        out = replace_ignore_ascii_case(&out, name, "[member]");
    }
    replace_ignore_ascii_case(&out, ".swarm", "[run-dir]")
}

fn replace_ignore_ascii_case(haystack: &str, needle: &str, with: &str) -> String {
    if needle.is_empty() {
        return haystack.to_owned();
    }
    let lower = haystack.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;
    for (idx, _) in lower.match_indices(&needle) {
        out.push_str(&haystack[last..idx]);
        out.push_str(with);
        last = idx + needle.len();
    }
    out.push_str(&haystack[last..]);
    out
}

fn files_with_non_empty_additions(patch: &str) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let mut current: Option<String> = None;
    for line in patch.lines() {
        if line.starts_with("diff --git ") {
            current = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            let trimmed = rest.trim();
            let rel_path = trimmed.strip_prefix("b/").map(str::to_owned).or_else(|| {
                trimmed
                    .strip_prefix("\"b/")
                    .and_then(|s| s.strip_suffix('"'))
                    .map(str::to_owned)
            });
            current = (trimmed != "/dev/null").then_some(rel_path).flatten();
            continue;
        }
        if line.starts_with("--- ") {
            continue;
        }
        if let Some(ref file) = current
            && let Some(added) = line.strip_prefix('+')
            && !added.trim().is_empty()
        {
            out.insert(file.clone());
        }
    }
    out
}

fn launch_refused(reason: &str) -> BrokerError {
    BrokerError::Core(CoreError::PermissionDenied {
        actor: "coordinator".to_owned(),
        action: "council_start",
        reason: format!("council start refused: {reason}"),
    })
}
