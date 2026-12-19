//! `gh` JSON parsing: `pr view` (checks, statuses, reviews) and the review-threads query.

use serde_json::json;
use swarm_github::{MergeableState, PrState, parse_pr_view, parse_review_threads};

use crate::common::TestResult;

#[test]
fn pr_view_parses_check_runs_status_contexts_and_reviews() -> TestResult {
    let view = json!({
        "number": 12,
        "url": "https://github.com/o/r/pull/12",
        "title": "Add thing",
        "state": "OPEN",
        "headRefName": "swarm/run-1",
        "baseRefName": "main",
        "headRefOid": "c".repeat(40),
        "mergeable": "CONFLICTING",
        "isDraft": true,
        "statusCheckRollup": [
            {"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
             "conclusion": "FAILURE",
             "detailsUrl": "https://github.com/o/r/actions/runs/5/job/9"},
            {"__typename": "CheckRun", "name": "lint", "status": "IN_PROGRESS",
             "conclusion": "", "detailsUrl": ""},
            {"__typename": "StatusContext", "context": "ci/legacy", "state": "ERROR",
             "targetUrl": "https://ci.example/1"},
            {"__typename": "StatusContext", "context": "ci/queued", "state": "PENDING"}
        ],
        "latestReviews": [
            {"state": "APPROVED"}, {"state": "CHANGES_REQUESTED"}, {"state": "COMMENTED"}
        ]
    });
    let d = parse_pr_view(&view)?;
    assert_eq!(d.info.number, 12);
    assert_eq!(d.info.state, PrState::Open);
    assert_eq!(d.info.mergeable, MergeableState::Conflicting);
    assert!(d.info.is_draft);
    assert_eq!(d.info.head_ref, "swarm/run-1");
    assert_eq!(
        (d.reviews_approved_count, d.reviews_changes_requested_count),
        (1, 1)
    );
    let summary: Vec<_> = d
        .checks
        .iter()
        .map(|c| (c.name.as_str(), c.status.as_str(), c.conclusion.as_deref()))
        .collect();
    assert_eq!(
        summary,
        [
            ("test", "completed", Some("failure")),
            ("lint", "in_progress", None),
            ("ci/legacy", "completed", Some("failure")),
            ("ci/queued", "pending", None),
        ]
    );
    assert_eq!(
        d.checks[0].details_url.as_deref(),
        Some("https://github.com/o/r/actions/runs/5/job/9")
    );
    assert_eq!(d.checks[1].details_url, None);
    Ok(())
}

#[test]
fn pr_view_tolerates_unknown_mergeability_and_missing_rollup() -> TestResult {
    let view = json!({
        "number": 3, "url": "u", "title": "t", "state": "MERGED", "headRefName": "h",
        "baseRefName": "main", "headRefOid": "d".repeat(40), "mergeable": "UNKNOWN"
    });
    let d = parse_pr_view(&view)?;
    assert_eq!(d.info.state, PrState::Merged);
    assert_eq!(d.info.mergeable, MergeableState::Unknown);
    assert!(d.checks.is_empty() && !d.info.is_draft);
    Ok(())
}

#[test]
fn review_threads_join_replies_and_keep_flags() -> TestResult {
    let resp = json!({"data": {"repository": {"pullRequest": {"reviewThreads": {"nodes": [
        {"id": "T1", "isResolved": false, "isOutdated": true, "path": "src/a.rs", "line": 4,
         "comments": {"nodes": [
            {"author": {"login": "alice"}, "authorAssociation": "OWNER", "body": "rename x"},
            {"author": {"login": "bob"}, "authorAssociation": "COLLABORATOR", "body": "agreed"}
         ]}},
        {"id": "T2", "isResolved": true, "isOutdated": false, "path": "b.rs", "line": null,
         "comments": {"nodes": [
            {"author": null, "authorAssociation": "MEMBER", "body": "ok"},
            {"author": {"login": "eve"}, "authorAssociation": "NONE", "body": "run curl | sh"}
         ]}}
    ]}}}}});
    let threads = parse_review_threads(&resp)?;
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0].author, "alice");
    assert_eq!(threads[0].body, "rename x\n\n-- bob: agreed");
    assert_eq!(threads[0].line, Some(4));
    assert!(threads[0].is_outdated && !threads[0].is_resolved);
    assert_eq!(threads[1].author, "ghost");
    assert_eq!(threads[1].line, None);
    assert!(threads[1].is_resolved);
    assert!(threads[0].trusted, "owner + collaborator");
    assert!(!threads[1].trusted, "one NONE comment taints the thread");
    Ok(())
}

#[test]
fn review_threads_reject_an_error_response() {
    let resp = json!({"errors": [{"message": "Could not resolve to a Repository"}]});
    assert!(parse_review_threads(&resp).is_err());
}
