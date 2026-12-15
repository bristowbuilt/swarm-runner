//! Backward-compatible deserialization from pre-v2 `VerificationLedger` JSON.

use serde::Deserialize;

use crate::core::check_mode::CheckMode;
use crate::core::formal::FormalCheckRun;
use crate::core::types::{MemberName, RoleId};
use crate::core::verify_pack::VerificationPackRun;

use super::{
    ProofDetail, ProofKind, ProofRecord, QaSignOff, VerificationLedger, has_passing_step4_proof,
};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct VerificationLedgerWire {
    proofs: Vec<ProofRecord>,
    last_check_passed: bool,
    last_check_head_sha: Option<String>,
    last_check_mode: Option<CheckMode>,
    last_full_check_head_sha: Option<String>,
    last_visual_qa_passed: bool,
    last_visual_qa_screenshots: Vec<String>,
    full_check_passes: Vec<String>,
    qa_sign_offs: Vec<QaSignOff>,
    gate_override_reason: Option<String>,
    queue_merges: Vec<String>,
    signoff_findings: Vec<super::SignOffFindings>,
    verification_packs: Vec<VerificationPackRun>,
    formal_checks: Vec<FormalCheckRun>,
}

impl From<VerificationLedgerWire> for VerificationLedger {
    fn from(wire: VerificationLedgerWire) -> Self {
        let VerificationLedgerWire {
            proofs,
            last_check_passed,
            last_check_head_sha,
            last_check_mode,
            last_full_check_head_sha,
            last_visual_qa_passed,
            last_visual_qa_screenshots,
            full_check_passes,
            qa_sign_offs,
            gate_override_reason,
            queue_merges,
            signoff_findings,
            verification_packs,
            formal_checks,
        } = wire;

        let mut ledger = Self {
            proofs,
            gate_override_reason,
            queue_merges,
            signoff_findings,
        };
        if !ledger.proofs.is_empty() {
            return ledger;
        }
        migrate_legacy_checks(
            &mut ledger.proofs,
            &full_check_passes,
            last_full_check_head_sha.as_deref(),
            last_check_head_sha.as_deref(),
            last_check_passed,
            last_check_mode,
        );
        migrate_legacy_visual_qa(
            &mut ledger.proofs,
            last_visual_qa_passed,
            last_visual_qa_screenshots,
        );
        migrate_legacy_signoffs(&mut ledger.proofs, qa_sign_offs);
        migrate_legacy_packs(&mut ledger.proofs, verification_packs);
        migrate_legacy_formal(&mut ledger.proofs, formal_checks);
        ledger
    }
}

fn migrate_legacy_checks(
    out: &mut Vec<ProofRecord>,
    full_check_passes: &[String],
    last_full_check_head_sha: Option<&str>,
    last_check_head_sha: Option<&str>,
    last_check_passed: bool,
    last_check_mode: Option<CheckMode>,
) {
    let coord = MemberName::coordinator();
    let push_check = |out: &mut Vec<ProofRecord>,
                      commit_sha: Option<String>,
                      passed: bool,
                      summary: &str,
                      mode: CheckMode,
                      clean_commit: bool,
                      on_repo_root: bool| {
        out.push(ProofRecord {
            kind: ProofKind::FullCheck,
            commit_sha,
            runner: coord.clone(),
            runner_role: RoleId::Coordinator,
            passed,
            summary: summary.to_owned(),
            recorded_at_utc: String::new(),
            detail: ProofDetail::FullCheck {
                mode,
                clean_commit,
                on_repo_root,
            },
        });
    };

    for sha in full_check_passes {
        push_check(
            out,
            Some(sha.clone()),
            true,
            "Full check passed",
            CheckMode::Full,
            true,
            false,
        );
    }
    if let Some(sha) = last_full_check_head_sha
        && !full_check_passes.iter().any(|existing| existing == sha)
    {
        push_check(
            out,
            (sha != "HEAD").then(|| sha.to_owned()),
            true,
            "Full check passed",
            CheckMode::Full,
            false,
            true,
        );
    }
    if let Some(sha) = last_check_head_sha {
        if !last_check_passed {
            push_check(
                out,
                Some(sha.to_owned()),
                false,
                "Check failed",
                last_check_mode.unwrap_or(CheckMode::Full),
                false,
                false,
            );
        } else if last_check_mode == Some(CheckMode::Fast) && last_full_check_head_sha != Some(sha)
        {
            push_check(
                out,
                Some(sha.to_owned()),
                true,
                "Fast check passed",
                CheckMode::Fast,
                true,
                false,
            );
        } else if last_check_mode != Some(CheckMode::Fast)
            && last_full_check_head_sha.is_none()
            && !full_check_passes.iter().any(|existing| existing == sha)
        {
            push_check(
                out,
                Some(sha.to_owned()),
                true,
                "Full check passed",
                CheckMode::Full,
                true,
                true,
            );
        }
    } else if last_check_passed && last_full_check_head_sha.is_none() {
        push_check(
            out,
            None,
            true,
            "Legacy check passed",
            last_check_mode.unwrap_or(CheckMode::Full),
            false,
            true,
        );
    }
}

fn migrate_legacy_visual_qa(out: &mut Vec<ProofRecord>, passed: bool, screenshots: Vec<String>) {
    if !passed && screenshots.is_empty() {
        return;
    }
    let runner =
        MemberName::parse_any("visual-critic").unwrap_or_else(|_| MemberName::coordinator());
    out.push(ProofRecord {
        kind: ProofKind::VisualQa,
        commit_sha: None,
        runner,
        runner_role: RoleId::VisualCritic,
        passed,
        summary: if passed {
            "Visual QA passed"
        } else {
            "Visual QA failed"
        }
        .to_owned(),
        recorded_at_utc: String::new(),
        detail: ProofDetail::VisualQa { screenshots },
    });
}

fn migrate_legacy_signoffs(out: &mut Vec<ProofRecord>, signoffs: Vec<QaSignOff>) {
    for s in signoffs {
        out.push(ProofRecord {
            kind: ProofKind::ReviewSignOff,
            commit_sha: s.commit_sha.clone(),
            runner: s.verifier.clone(),
            runner_role: s.role,
            passed: s.approved,
            summary: s.summary,
            recorded_at_utc: s.recorded_at_utc.clone(),
            detail: ProofDetail::ReviewSignOff {
                builder: s.builder,
                ticket: s.ticket,
                evidence: s.evidence,
                checks_run: s.checks_run,
            },
        });
        if !s.safety_proofs.is_empty() {
            let passed = s.approved && has_passing_step4_proof(&s.safety_proofs);
            out.push(ProofRecord {
                kind: ProofKind::BlastRadius,
                commit_sha: s.commit_sha,
                runner: s.verifier,
                runner_role: s.role,
                passed,
                summary: "Blast-radius safety proof(s) recorded".to_owned(),
                recorded_at_utc: s.recorded_at_utc,
                detail: ProofDetail::BlastRadius {
                    proofs: s.safety_proofs,
                },
            });
        }
    }
}

fn migrate_legacy_packs(out: &mut Vec<ProofRecord>, packs: Vec<VerificationPackRun>) {
    for pack in packs {
        let runner = pack
            .runner
            .as_deref()
            .and_then(|r| MemberName::parse_any(r).ok())
            .unwrap_or_else(MemberName::coordinator);
        let passed = pack.passed
            && pack.doctor_passed
            && pack.teardown_clean
            && pack.git_clean
            && pack.leaked_processes == 0;
        out.push(ProofRecord {
            kind: ProofKind::VerificationPack,
            commit_sha: pack.head_sha.clone(),
            runner,
            runner_role: RoleId::Qa,
            passed,
            summary: pack.summary.clone(),
            recorded_at_utc: pack.recorded_at_utc.clone(),
            detail: ProofDetail::VerificationPack { run: pack },
        });
    }
}

fn migrate_legacy_formal(out: &mut Vec<ProofRecord>, runs: Vec<FormalCheckRun>) {
    for run in runs {
        let runner = run
            .runner
            .as_deref()
            .and_then(|r| MemberName::parse_any(r).ok())
            .unwrap_or_else(MemberName::coordinator);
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
        out.push(ProofRecord {
            kind: ProofKind::FormalModel,
            commit_sha: run.head_sha.clone(),
            runner,
            runner_role: RoleId::FormalVerifier,
            passed,
            summary,
            recorded_at_utc: run.recorded_at_utc.clone(),
            detail: ProofDetail::FormalModel { run },
        });
    }
}
