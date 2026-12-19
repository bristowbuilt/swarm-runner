//! `RunSnapshot` helper methods extracted from `scheduler_types.rs`: bounded `step_reruns`
//! pruning, runtime model-pin resolution (`Member > Lens > Role`), and waived-check reporting.

use std::collections::BTreeMap;

use crate::controls::{ModelReassignment, ModelTarget, WaivedCheckSummary};
use crate::gates::{DecisionKind, DecisionStatus};
use crate::ids::MemberName;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_rerun_guard::{step_rerun_relevant, step_rerun_slot};
use crate::scheduler_types::RunSnapshot;
use crate::types::{RoleId, VerifierLens};

/// Soft cap on duplicate older entries kept in `RunSnapshot::step_reruns`: finished subjects
/// are pruned first, and older duplicates within the same live slot are trimmed down to this
/// bound, while the latest step of every live subject is never evicted.
const MAX_STEP_RERUNS: usize = 64;

impl RunSnapshot {
    pub(crate) fn record_step_rerun(&mut self, step: String, action: SchedulerAction) {
        self.step_reruns.insert(step, action);
        self.prune_step_reruns();
    }

    pub(crate) fn record_latest_proof_rerun(&mut self, action: SchedulerAction) {
        if !self.proofs.is_empty() {
            let step = format!("proof-{}", self.proofs.len());
            self.step_reruns.insert(step, action);
            self.prune_step_reruns();
        }
    }

    /// Drops `step_reruns` entries whose subject is finished (e.g. kickoff drafts once past
    /// `Planning`, merged/cancelled tickets, stale trees, old council rounds, terminal runs).
    /// When still over `MAX_STEP_RERUNS`, trims only older duplicate steps within the same
    /// live subject/phase slot — never evicting the sole/latest step of any live subject.
    pub(crate) fn prune_step_reruns(&mut self) {
        if self.state.is_terminal() {
            self.step_reruns.clear();
            return;
        }
        let stale: Vec<String> = self
            .step_reruns
            .iter()
            .filter(|(_, action)| !step_rerun_relevant(self, action))
            .map(|(k, _)| k.clone())
            .collect();
        for key in stale {
            self.step_reruns.remove(&key);
        }
        if self.step_reruns.len() <= MAX_STEP_RERUNS {
            return;
        }
        let mut slot_counts: BTreeMap<String, usize> = BTreeMap::new();
        for action in self.step_reruns.values() {
            *slot_counts.entry(step_rerun_slot(action)).or_insert(0) += 1;
        }
        while self.step_reruns.len() > MAX_STEP_RERUNS {
            let Some((oldest, slot)) = self
                .step_reruns
                .iter()
                .filter_map(|(k, action)| {
                    let slot = step_rerun_slot(action);
                    (slot_counts.get(&slot).copied().unwrap_or(0) > 1).then_some((k, slot))
                })
                .min_by_key(|(k, _)| step_sort_key(k))
                .map(|(k, slot)| (k.clone(), slot))
            else {
                break;
            };
            self.step_reruns.remove(&oldest);
            if let Some(count) = slot_counts.get_mut(&slot) {
                *count = count.saturating_sub(1);
            }
        }
    }

    /// Latest runtime reassignment matching `member` first, then `lens`, else `role`.
    pub fn active_model_reassignment(
        &self,
        member: &MemberName,
        role: RoleId,
        lens: Option<VerifierLens>,
    ) -> Option<&ModelReassignment> {
        self.active_member_reassignment(member)
            .or_else(|| lens.and_then(|l| self.active_lens_reassignment(l)))
            .or_else(|| self.active_role_reassignment(role))
    }

    pub fn active_member_reassignment(&self, member: &MemberName) -> Option<&ModelReassignment> {
        self.model_reassignments
            .iter()
            .rev()
            .find(|r| matches!(&r.target, ModelTarget::Member(m) if m == member))
    }

    pub fn active_lens_reassignment(&self, lens: VerifierLens) -> Option<&ModelReassignment> {
        self.model_reassignments
            .iter()
            .rev()
            .find(|r| matches!(r.target, ModelTarget::Lens(l) if l == lens))
    }

    pub fn active_role_reassignment(&self, role: RoleId) -> Option<&ModelReassignment> {
        self.model_reassignments
            .iter()
            .rev()
            .find(|r| matches!(r.target, ModelTarget::Role(r_id) if r_id == role))
    }

    /// Approved gate overrides (checks waived by owner decision) on this run.
    pub fn waived_checks(&self) -> Vec<WaivedCheckSummary> {
        let mut out = Vec::new();
        for card in &self.decisions {
            if card.kind == DecisionKind::GateOverride
                && card.status == DecisionStatus::Approved
                && let Some(gate_id) = card.gate_id.clone()
            {
                out.push(WaivedCheckSummary {
                    gate_id,
                    card_id: Some(card.id.clone()),
                    code_tree_oid: card.code_tree_oid.clone(),
                    note: card.resolution_note.clone(),
                });
            }
        }
        if let Some(reason) = self
            .cli_override_reason
            .as_deref()
            .filter(|r| !r.trim().is_empty())
        {
            out.push(WaivedCheckSummary {
                gate_id: "cli_override".to_owned(),
                card_id: None,
                code_tree_oid: self.code_tree_oid.clone(),
                note: Some(reason.to_owned()),
            });
        }
        out
    }
}

fn step_sort_key(step: &str) -> (u64, &str) {
    let seq = step
        .rsplit_once('-')
        .and_then(|(_, n)| n.parse::<u64>().ok())
        .unwrap_or(0);
    (seq, step)
}
