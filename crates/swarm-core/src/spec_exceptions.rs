//! Owner-approved locked-test exceptions. Approving a `locked_spec_tests` override on a tree
//! whose locked test files drifted pins the exact files the owner saw (bytes, or absence), so
//! later council repairs and reviews accept that state and nothing else.

use std::collections::BTreeMap;

use core::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::gates::{DecisionCard, DecisionKind, DecisionStatus, ProofKind, gate_for};
use crate::ids::{CommitSha, DecisionCardId, RunId, SpecId, TreeOid};
use crate::scheduler_types::RunSnapshot;
use crate::spec::{SpecRecord, SpecState};

/// One locked test file whose changed state the owner approved. It never outlives its run,
/// card or spec, and the engine re-checks it against git before relying on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecException {
    pub run_id: RunId,
    pub card_id: DecisionCardId,
    pub spec_id: SpecId,
    pub path: String,
    /// The commit the approval was given on.
    pub head_sha: CommitSha,
    pub code_tree_oid: TreeOid,
    /// Approved git blob OID; `None` approves the file being absent.
    pub approved_oid: Option<String>,
}

fn approval_line(spec: &SpecId, head: &CommitSha, path: &str, oid: Option<&str>) -> String {
    let state = oid.map_or_else(|| "removed".into(), |oid| format!("as blob `{oid}`"));
    let path = path.escape_debug();
    format!("- `{path}` {state} (spec `{spec}`, commit `{head}`)")
}

impl SpecException {
    /// Exact text displayed when the owner approved this file state.
    pub fn approval_line(&self) -> String {
        approval_line(
            &self.spec_id,
            &self.head_sha,
            &self.path,
            self.approved_oid.as_deref(),
        )
    }

    /// Whether the saved approval still backs this exception for `run_id` and `spec`.
    fn is_backed(&self, run_id: &RunId, decisions: &[DecisionCard], spec: &SpecRecord) -> bool {
        self.run_id == *run_id
            && self.spec_id == spec.id
            && spec.state == SpecState::Locked
            && spec.locked_hashes.contains_key(&self.path)
            && decisions.iter().any(|card| {
                card.id == self.card_id
                    && card.run_id == *run_id
                    && card.kind == DecisionKind::GateOverride
                    && card.status == DecisionStatus::Approved
                    && card.gate_id == gate_for(&ProofKind::SpecTests)
                    && card.code_tree_oid.as_ref() == Some(&self.code_tree_oid)
                    && card.body.lines().any(|line| line == self.approval_line())
            })
    }
}

/// What each locked path of `spec` must be: the state the owner approved last, else the
/// locked blob. `None` means the file must be absent. Exceptions without a matching approval
/// are ignored, which leaves the original lock in force.
pub fn expected_locks(
    spec: &SpecRecord,
    run_id: &RunId,
    decisions: &[DecisionCard],
    exceptions: &[SpecException],
) -> BTreeMap<String, Option<String>> {
    let mut expected = spec.lock_states();
    for e in exceptions {
        if e.is_backed(run_id, decisions, spec) {
            expected.insert(e.path.clone(), e.approved_oid.clone());
        }
    }
    expected
}

/// The approval behind `spec`'s accepted drift, so a run that relies on it reports the waiver.
pub(crate) fn relied_on_card<'a>(
    spec: &SpecRecord,
    run_id: &RunId,
    decisions: &[DecisionCard],
    exceptions: &'a [SpecException],
) -> Option<&'a DecisionCardId> {
    exceptions
        .iter()
        .rev()
        .find(|e| {
            e.is_backed(run_id, decisions, spec)
                && spec.locked_hashes.get(&e.path) != e.approved_oid.as_ref()
        })
        .map(|e| &e.card_id)
}

/// Locked paths on the current tree that differ from their allowed state, with that new state.
fn drift(snapshot: &RunSnapshot) -> Vec<(SpecId, String, Option<String>)> {
    let mut out = Vec::new();
    for spec in snapshot
        .specs
        .iter()
        .filter(|s| s.state == SpecState::Locked)
    {
        let expected = expected_locks(
            spec,
            &snapshot.run_id,
            &snapshot.decisions,
            &snapshot.spec_exceptions,
        );
        for (path, allowed) in expected {
            let current = snapshot.current_spec_file_hashes.get(&path).cloned();
            if current != allowed {
                out.push((spec.id.clone(), path, current));
            }
        }
    }
    out
}

/// What approving a `locked_spec_tests` card pins, for the card itself (empty for any other
/// gate, or without drift).
pub(crate) fn approval_note(snapshot: &RunSnapshot, gate_id: &str) -> String {
    if gate_for(&ProofKind::SpecTests).as_deref() != Some(gate_id) {
        return String::new();
    }
    let Some(head) = snapshot.run_root_head.as_ref() else {
        return String::new();
    };
    let mut files = String::new();
    for (spec, path, oid) in drift(snapshot) {
        let line = approval_line(&spec, head, &path, oid.as_deref());
        let _ = write!(files, "\n{line}");
    }
    if files.is_empty() {
        return files;
    }
    format!(
        "\n\nApproving accepts exactly these locked test changes for the rest of this run; any \
         further change to them is still rejected:{files}"
    )
}

/// Pins the drift the approved card `card_id` listed. A card for another tree, or one that did
/// not list exactly this drift, pins nothing: the owner did not see it.
pub(crate) fn record_approved(snapshot: &mut RunSnapshot, card_id: &DecisionCardId) {
    let (Some(head_sha), Some(tree)) = (&snapshot.run_root_head, &snapshot.code_tree_oid) else {
        return;
    };
    let note = approval_note(
        snapshot,
        &gate_for(&ProofKind::SpecTests).unwrap_or_default(),
    );
    let approved = snapshot.decisions.iter().any(|card| {
        !note.is_empty()
            && &card.id == card_id
            && card.run_id == snapshot.run_id
            && card.kind == DecisionKind::GateOverride
            && card.status == DecisionStatus::Approved
            && card.gate_id == gate_for(&ProofKind::SpecTests)
            && card.code_tree_oid.as_ref() == Some(tree)
            && card.body.contains(&note)
    });
    if !approved {
        return;
    }
    let pins: Vec<SpecException> = drift(snapshot)
        .into_iter()
        .map(|(spec_id, path, approved_oid)| SpecException {
            run_id: snapshot.run_id.clone(),
            card_id: card_id.clone(),
            spec_id,
            path,
            head_sha: head_sha.clone(),
            code_tree_oid: tree.clone(),
            approved_oid,
        })
        .collect();
    snapshot.spec_exceptions.extend(pins);
}
