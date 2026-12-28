//! Owner decision cards and bounce handling for the blind council: surviving findings,
//! exhausted fix-bounce retries, and the silent single-family auto-pass block.

use crate::controls::DecisionChoice;
use crate::council::{CouncilOutcome, CouncilRound, CouncilStatus};
use crate::council_repair::repair_attempts_note;
use crate::error::CoreError;
use crate::gates::DecisionKind;
use crate::scheduler_council::apply_council_outcome;
use crate::scheduler_messages::SchedulerAction;
use crate::scheduler_pause::open_pause_decision;
use crate::scheduler_types::{PauseReason, RunSnapshot};
use crate::types::{MAX_COUNCIL_FIX_ROUNDS_LIMIT, RoleId};

/// Warning note added to incomplete-coverage `CouncilEscalation` cards that offer
/// `Proceed Without Judge` so owners inspect unparsed output before dropping a judge.
pub(crate) const fn incomplete_judge_drop_warning(can_drop: bool) -> &'static str {
    if can_drop {
        "\n\nNote: Before choosing `Proceed Without Judge`, inspect `turn_usage.final_text` for \
         any incomplete or timed-out judge step(s) (via `swarm-runner steps <run> <step>`) so \
         unparsed or finished review output is not dropped blindly."
    } else {
        ""
    }
}

pub(crate) enum Escalation {
    Exhausted,
    Bounce(String),
    /// Every remaining repair failed the same way twice: another try would fail again.
    Repeated(String),
}

/// What waiving means while confirmed findings stay open.
const WAIVE_KEEPS_DELIVERY_BLOCKED: &str = "Waiving finishes the run, but a result with \
     confirmed P0/P1 findings still cannot be applied or opened as a pull request.";

/// Confirmed findings a card about something else must not hide (empty when there are none).
pub(crate) fn confirmed_findings_note(round: &CouncilRound) -> String {
    let open: Vec<String> = round
        .confirmed_blocking()
        .map(|f| format!("\n- [{:?}] `{}`: {}", f.severity, f.file_path, f.summary))
        .collect();
    if open.is_empty() {
        return String::new();
    }
    format!("\n\nConfirmed findings still open:{}", open.concat())
}

/// Opens the surviving-findings escalation card. `cause` carries bounce context when applicable.
pub(crate) fn open_surviving_findings_card(
    snapshot: &mut RunSnapshot,
    surviving_finding_ids: &[u64],
    cause: Escalation,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let round = snapshot
        .council
        .as_mut()
        .ok_or_else(|| CoreError::CorruptState("missing CouncilRound".to_owned()))?;
    round.status = CouncilStatus::Escalated;
    let round_id = round.id.clone();
    let can_grant_fix = round.fix_round < MAX_COUNCIL_FIX_ROUNDS_LIMIT;
    let intro = if can_grant_fix {
        "Choose `Grant One More Fix Round` to run another fix round, `Re-run Judges`".to_owned()
    } else {
        format!(
            "The council fix-round limit has reached the maximum of \
             {MAX_COUNCIL_FIX_ROUNDS_LIMIT}. Choose `Re-run Judges`"
        )
    };
    let (title, note) = match cause {
        Escalation::Exhausted => (
            "Blind council escalated surviving P0/P1 findings",
            String::new(),
        ),
        Escalation::Bounce(detail) => (
            "Blind council fix could not land: surviving P0/P1 findings",
            format!("Last council fix bounced: {detail}\n\n"),
        ),
        Escalation::Repeated(detail) => (
            "Blind council fix keeps failing for the same reason",
            format!(
                "Automatic repair stopped: the same findings failed the same way twice, so \
                 another attempt would fail again. Remove the cause below, or continue from a \
                 kept commit, before trying again.\n\n\
                 Last council fix bounced: {detail}\n\n"
            ),
        ),
    };
    let attempts = repair_attempts_note(snapshot, &round_id);
    let body = format!(
        "Surviving confirmed P0/P1 council findings: {surviving_finding_ids:?}\n\n\
         {note}{attempts}\
         {intro} to run a fresh blind council on this tree, `Waive Blind Council` to waive the \
         `blind_council_passed` gate on this tree, or reject (`Cancel Run`) to cancel the run. \
         {WAIVE_KEEPS_DELIVERY_BLOCKED}"
    );
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::CouncilEscalation,
        PauseReason::CouncilEscalated,
        Some("blind_council_passed".to_owned()),
        title,
        body,
    )?;
    if let Some(card) = snapshot.decisions.last_mut() {
        let mut options = Vec::new();
        if can_grant_fix {
            options.push("Grant One More Fix Round".to_owned());
        }
        options.push("Re-run Judges".to_owned());
        options.push("Waive Blind Council".to_owned());
        options.push(DecisionChoice::OPTION_CANCEL.to_owned());
        card.options = options;
    }
    Ok(actions)
}

/// A non-environment bounce of the council fix: retries what can still be repaired, with the
/// failure as feedback, while fix rounds remain. Stops for the owner as soon as every finding
/// left only repeats an earlier failure; otherwise escalates once the rounds are used up.
pub(crate) fn bounce_without_environment_fault(
    snapshot: &mut RunSnapshot,
    confirmed: &[u64],
    detail: String,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(round_id) = snapshot.council.as_ref().map(|r| r.id.clone()) else {
        return Err(CoreError::CorruptState("missing CouncilRound".to_owned()));
    };
    let retry = snapshot.repairable_findings(&round_id, confirmed);
    let repeated = retry.is_empty() && !confirmed.is_empty();
    let Some(round) = snapshot.council.as_mut() else {
        return Err(CoreError::CorruptState("missing CouncilRound".to_owned()));
    };
    if round.has_fix_round_left() {
        round.fix_round += 1;
        // Kept on the run too, so replacing this round cannot reset the count.
        snapshot.completed_council_fix_rounds = round.fix_round;
    }
    if round.has_fix_round_left() && !repeated {
        return Ok(vec![SchedulerAction::StartCouncilFixRound {
            round_id,
            confirmed_finding_ids: retry,
            head: None,
            bounce_feedback: Some(detail),
        }]);
    }
    let outcome = round.evaluate();
    if repeated && !matches!(outcome, CouncilOutcome::IncompleteCoverage { .. }) {
        return open_surviving_findings_card(snapshot, confirmed, Escalation::Repeated(detail));
    }
    round.sync_status(&outcome);
    let surviving = match outcome {
        CouncilOutcome::EscalateToOwner {
            surviving_finding_ids,
        } => surviving_finding_ids,
        // Out of fix rounds with only P1s left: execution ends here, and the open P1s keep
        // the result from being delivered.
        other => return apply_council_outcome(snapshot, CouncilStatus::Fixing, other),
    };
    open_surviving_findings_card(snapshot, &surviving, Escalation::Bounce(detail))
}

/// Pauses a blind council that passed with only one model family instead of auto-completing.
pub(crate) fn open_single_family_card(
    snapshot: &mut RunSnapshot,
) -> Result<Vec<SchedulerAction>, CoreError> {
    let Some(round) = snapshot.council.as_mut() else {
        return Err(CoreError::CorruptState("missing CouncilRound".to_owned()));
    };
    round.status = CouncilStatus::Escalated;
    let judge_families: Vec<String> = round
        .expected_judges
        .iter()
        .map(|(m, f)| format!("{m} ({f:?})"))
        .collect();
    let mut open = confirmed_findings_note(round);
    let verdict = if open.is_empty() {
        "found no confirmed P0/P1 findings"
    } else {
        open = format!("{open}\n\n{WAIVE_KEEPS_DELIVERY_BLOCKED}");
        "is out of fix rounds"
    };
    let sole = round.expected_judges.first().map(|(_, f)| f.clone());
    let reduced = round.is_reduced();
    let builder_families: Vec<_> = snapshot
        .ticket_builders
        .values()
        .filter_map(|m| snapshot.active_model_reassignment(m, RoleId::Builder, None))
        .map(|r| r.family.clone())
        .collect();
    let match_note = match sole {
        Some(sole) if !builder_families.is_empty() => {
            if builder_families.iter().all(|f| *f == sole) {
                "The sole judge is the same model family as the builders, so the review is not \
                 independent."
            } else if builder_families.contains(&sole) {
                "The sole judge shares a model family with some of the builders."
            } else {
                "The sole judge is a different model family than the builders."
            }
        }
        Some(sole) if snapshot.healthy_families.iter().all(|f| *f == sole) => {
            "The sole judge is the same model family as the builders (only one family is healthy), \
             so the review is not independent."
        }
        _ => "Builder model families are not recorded; the review may not be independent.",
    };
    let how = if reduced {
        "The council was reduced to a single family"
    } else {
        "Only one healthy model family was available"
    };
    let body = format!(
        "The blind council {verdict} with full coverage, but only one model family reviewed the \
         code: {}. {how}. {match_note}{open}\n\n\
         Choose `Re-run Judges` to run a fresh council (it passes without owner approval only \
         with at least two distinct families), `Waive Blind Council` to accept the \
         single-family review and waive the `blind_council_passed` gate on this tree, or reject \
         (`Cancel Run`) to cancel the run.",
        judge_families.join(", ")
    );
    let actions = open_pause_decision(
        snapshot,
        DecisionKind::CouncilEscalation,
        PauseReason::CouncilEscalated,
        Some("blind_council_passed".to_owned()),
        "Blind council passed with a single model family",
        body,
    )?;
    if let Some(card) = snapshot.decisions.last_mut() {
        card.options = vec![
            "Re-run Judges".to_owned(),
            "Waive Blind Council".to_owned(),
            DecisionChoice::OPTION_CANCEL.to_owned(),
        ];
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use crate::controls::DecisionChoice;
    use crate::council::{CouncilRound, ReviewCoverage};
    use crate::gates::DecisionKind;
    use crate::ids::{CommitSha, MemberName, RepoId, RunId, TreeOid};
    use crate::scheduler_council::handle_council_judge;
    use crate::scheduler_types::RunSnapshot;
    use crate::types::{BudgetConfig, ModelFamily, Rigour};

    #[test]
    fn incomplete_council_card_warns_before_proceed_without_judge()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut snap = RunSnapshot::new(
            RepoId::parse("repo-1")?,
            RunId::parse("run-council-warn")?,
            Rigour::Standard,
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            vec![ModelFamily::Claude, ModelFamily::OpenAi],
            vec![],
            BudgetConfig::default(),
        )?;
        let j1 = MemberName::parse("judge-1-1")?;
        let j2 = MemberName::parse("judge-1-2")?;
        snap.council = Some(CouncilRound::new(
            "council-1".to_owned(),
            CommitSha::parse(&"a".repeat(40))?,
            TreeOid::parse(&"b".repeat(40))?,
            0,
            1,
            vec![
                (j1.clone(), ModelFamily::Claude),
                (j2.clone(), ModelFamily::OpenAi),
            ],
            false,
        )?);
        let full = ReviewCoverage::from_submission(
            vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
            vec![],
            &["src/a.rs".to_owned(), "src/b.rs".to_owned()],
        );
        let partial = ReviewCoverage::from_submission(
            vec!["src/a.rs".to_owned(), "src/b.rs".to_owned()],
            vec![],
            &["src/a.rs".to_owned()],
        );
        let _ = handle_council_judge(
            &mut snap,
            "council-1",
            &j1,
            &ModelFamily::Claude,
            vec![],
            Some(full),
        )?;
        let _ = handle_council_judge(
            &mut snap,
            "council-1",
            &j2,
            &ModelFamily::OpenAi,
            vec![],
            Some(partial),
        )?;
        let card = snap
            .decisions
            .last()
            .ok_or("expected CouncilEscalation card")?;
        assert_eq!(card.kind, DecisionKind::CouncilEscalation);
        assert!(
            card.options
                .iter()
                .any(|o| o == DecisionChoice::OPTION_PROCEED_WITHOUT_JUDGE)
        );
        assert!(card.body.contains("turn_usage.final_text"));
        assert!(card.body.contains("Proceed Without Judge"));
        Ok(())
    }
}
