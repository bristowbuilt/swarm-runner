//! The pure decision table and the details -> snapshot reduction.

use swarm_github::policy::is_actionable;
use swarm_github::{MergeableState, PrAction, PrState, PrWatchSnapshot, evaluate_pr_state};

use crate::common::{TestResult, check, green, pr, thread};

fn snap() -> PrWatchSnapshot {
    PrWatchSnapshot {
        pr_number: 7,
        head_sha: "a".repeat(40),
        state: PrState::Open,
        merge_conflict: false,
        failing_checks: Vec::new(),
        pending_checks: Vec::new(),
        unresolved_threads: Vec::new(),
        changes_requested: false,
        fix_rounds_used: 0,
        max_fix_rounds: 3,
    }
}

#[test]
fn merged_and_closed_stop_before_anything_else() {
    let mut s = snap();
    s.failing_checks = vec!["ci".to_owned()];
    s.merge_conflict = true;
    s.state = PrState::Merged;
    assert_eq!(evaluate_pr_state(&s), PrAction::StopMerged);
    s.state = PrState::Closed;
    assert_eq!(evaluate_pr_state(&s), PrAction::StopClosed);
}

#[test]
fn clean_green_pr_is_ready_to_merge() {
    assert_eq!(evaluate_pr_state(&snap()), PrAction::ReadyToMerge);
    assert!(PrAction::ReadyToMerge.is_settled());
    assert!(!PrAction::ReadyToMerge.is_fix());
}

#[test]
fn pending_checks_wait() {
    let mut s = snap();
    s.pending_checks = vec!["ci".to_owned()];
    assert_eq!(evaluate_pr_state(&s), PrAction::Wait);
    assert!(!PrAction::Wait.is_settled());
}

#[test]
fn failing_checks_are_fixed_even_while_others_are_pending() {
    let mut s = snap();
    s.pending_checks = vec!["slow".to_owned()];
    s.failing_checks = vec!["lint".to_owned(), "test".to_owned()];
    let checks = vec!["lint".to_owned(), "test".to_owned()];
    assert_eq!(evaluate_pr_state(&s), PrAction::FixCi { checks });
}

#[test]
fn only_open_current_threads_are_actionable() {
    let mut s = snap();
    s.unresolved_threads = vec![thread("resolved", true, false), thread("old", false, true)];
    assert_eq!(evaluate_pr_state(&s), PrAction::ReadyToMerge);
    s.unresolved_threads.push(thread("live", false, false));
    let threads = vec![thread("live", false, false)];
    assert_eq!(evaluate_pr_state(&s), PrAction::AddressReview { threads });
}

#[test]
fn untrusted_commenters_are_never_actionable() {
    let mut s = snap();
    let mut stranger = thread("drive-by", false, false);
    stranger.trusted = false;
    assert!(!is_actionable(&stranger));
    s.unresolved_threads = vec![stranger];
    assert_eq!(evaluate_pr_state(&s), PrAction::ReadyToMerge);
}

#[test]
fn conflict_comes_before_failing_checks_and_threads() {
    let mut s = snap();
    s.merge_conflict = true;
    s.failing_checks = vec!["ci".to_owned()];
    s.unresolved_threads = vec![thread("live", false, false)];
    assert_eq!(evaluate_pr_state(&s), PrAction::RebaseConflict);
    s.merge_conflict = false;
    let checks = vec!["ci".to_owned()];
    assert_eq!(evaluate_pr_state(&s), PrAction::FixCi { checks });
}

#[test]
fn spent_budget_escalates_only_when_work_remains() -> TestResult {
    let mut s = snap();
    s.fix_rounds_used = 3;
    assert_eq!(evaluate_pr_state(&s), PrAction::ReadyToMerge);
    s.pending_checks = vec!["ci".to_owned()];
    assert_eq!(evaluate_pr_state(&s), PrAction::Wait);
    s.failing_checks = vec!["ci".to_owned()];
    let PrAction::Escalate(why) = evaluate_pr_state(&s) else {
        return Err("expected escalate".into());
    };
    assert!(why.contains("3/3"), "{why}");
    assert!(why.contains("failing checks: ci"), "{why}");
    Ok(())
}

#[test]
fn changes_requested_without_threads_waits_for_the_reviewer() {
    let mut s = snap();
    s.changes_requested = true;
    assert_eq!(evaluate_pr_state(&s), PrAction::Wait);
}

#[test]
fn snapshot_buckets_checks_and_keeps_the_worst_duplicate() {
    let mut d = green(7, "feature", &"b".repeat(40));
    d.checks.extend([
        check("lint", "completed", Some("failure")),
        check("lint", "completed", Some("success")),
        check("build", "in_progress", None),
        check("docs", "completed", Some("skipped")),
        check("deploy", "completed", Some("cancelled")),
        check("odd", "completed", Some("something_new")),
    ]);
    d.info.mergeable = MergeableState::Conflicting;
    d.review_threads = vec![thread("done", true, false), thread("open", false, true)];
    d.reviews_changes_requested_count = 1;
    let s = PrWatchSnapshot::from_details(&d, 1, 2);
    assert_eq!(s.failing_checks, ["deploy", "lint"]);
    assert_eq!(s.pending_checks, ["build", "odd"]);
    assert!(s.merge_conflict && s.changes_requested);
    assert_eq!(s.unresolved_threads, [thread("open", false, true)]);
    assert_eq!((s.fix_rounds_used, s.max_fix_rounds), (1, 2));
    assert_eq!(s.state, PrState::Open);
}

#[test]
fn snapshot_of_a_bare_open_pr_is_ready() {
    let s = PrWatchSnapshot::from_details(&pr(1, "f", ""), 0, 1);
    assert_eq!(evaluate_pr_state(&s), PrAction::ReadyToMerge);
}
