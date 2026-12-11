//! PDD Property & Invariant Specification for T1 (GH #58: Built-in PR babysitting).
//! Spec ID: `campaign-t1-gh-58-add-automatic-built-in`
//!
//! Encodes all GH #58 acceptance criteria:
//! - INV-GH58-1: Single-watcher exclusivity (case-normalized `PrWatcherKey`, in-process
//!   `PrWatcherRegistry` mutual exclusion + owner-checked release, and `AdvisorStore` row uniqueness).
//! - INV-GH58-2: No false greens (`CheckBucket` severity rank `Fail > Cancel > Pending > Pass > Skipping`,
//!   order-independent duplicate check collapse, missing required checks synthesized as `Pending`,
//!   and strict two-poll check stability debounce).
//! - INV-GH58-3: Bot & noise discipline (status/deploy bots and self-authored comments ignored,
//!   regular comment edits suppressed, `coderabbit` advisory-only / never blocks `ready` or merge,
//!   `greptile`/`macroscope` gate `ready` when present + 12-char normalized summary edit detection).
//! - INV-GH58-4: Bounded autonomy, safe config defaults, isolated worktree enforcement, and
//!   secret redaction on all outbound PR text.
//! - INV-GH58-5: Merge-gate safety (opt-in double-lock, `!BEHIND && !DIRTY && Clean|HasHooks`,
//!   `Green` checks on matching `head_sha`, zero blocking threads/pending gating bots, and zero
//!   post-green base-file overlap while allowing disjoint base commits).
//! - INV-GH58-6: Crash recovery state persistence (`STALE_STATE_SECONDS = 6 * 3600` baseline mode,
//!   `AdvisorStore` SQLite round-trip across reopen, no replay of handled events, capture of unseen
//!   interim events, no double-counting of `fix_rounds_used`, and resumable-only active listing).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite uses unwrap/expect for clear assertion counterexamples"
)]

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::hub::AdvisorStore;
use swarm_runner::core::github::{GitHubCheckRun, GitHubMergeMethod};
use swarm_runner::core::integrations::{
    DEFAULT_BABYSIT_MAX_FIX_ROUNDS, GitHubRepoBinding, MAX_BABYSIT_FIX_ROUNDS, PrBabysitMode,
    effective_babysit_auto_merge, validate_github_binding,
};
use swarm_runner::core::pr_babysit::{
    ActionableBlocker, ActorKind, BabysitAction, CheckBucket, CheckGateSnapshot, CheckGateStatus,
    MergeBlockReason, MergeGateDecision, MergeGateInput, MergeStateStatus, PrBabysitState,
    PrBabysitStatus, PrCommentSignal, PrPollObservation, PrReviewSignal, PrReviewThread,
    PrWatcherEvent, PrWatcherKey, PrWatcherRegistry, STALE_STATE_SECONDS, advisory_bot_family,
    apply_poll_observation, build_check_gate_snapshot, classify_actor, classify_check_bucket,
    collapse_checks, decide_fix_or_escalate, detect_base_file_overlap, evaluate_check_gate_status,
    evaluate_merge_gate, gating_bot_family, is_state_stale, normalize_bot_summary_digest,
    record_fix_round_dispatched, sanitize_outbound_pr_text, validate_babysit_worktree_target,
};

fn arb_valid_owner() -> impl Strategy<Value = String> {
    "[A-Za-z0-9]{1,8}(-[A-Za-z0-9]{1,6})?".prop_map(|s| s)
}

fn arb_valid_repo() -> impl Strategy<Value = String> {
    "[A-Za-z0-9][A-Za-z0-9_-]{0,12}".prop_map(|s| s)
}

fn arb_check_status_and_conclusion() -> impl Strategy<Value = (String, Option<String>)> {
    prop_oneof![
        Just(("queued".to_owned(), None)),
        Just(("in_progress".to_owned(), None)),
        Just(("waiting".to_owned(), None)),
        Just(("completed".to_owned(), Some("success".to_owned()))),
        Just(("completed".to_owned(), Some("skipped".to_owned()))),
        Just(("completed".to_owned(), Some("neutral".to_owned()))),
        Just(("completed".to_owned(), Some("cancelled".to_owned()))),
        Just(("completed".to_owned(), Some("failure".to_owned()))),
        Just(("completed".to_owned(), Some("timed_out".to_owned()))),
        Just(("completed".to_owned(), Some("action_required".to_owned()))),
        Just(("completed".to_owned(), None)),
        Just(("mystery_status".to_owned(), Some("mystery".to_owned()))),
    ]
}

fn arb_check_name() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("ci / rust-linux".to_owned()),
        Just("ci / rust-windows".to_owned()),
        Just("ci / clippy".to_owned()),
        Just("ci / fmt".to_owned()),
        Just("ci / desktop".to_owned()),
    ]
}

fn arb_check_run() -> impl Strategy<Value = GitHubCheckRun> {
    (
        1u64..10_000,
        arb_check_name(),
        arb_check_status_and_conclusion(),
    )
        .prop_map(|(id, name, (status, conclusion))| GitHubCheckRun {
            id,
            name,
            status,
            conclusion,
            html_url: Some(format!("https://github.com/acme/demo/runs/{id}")),
        })
}

fn arb_merge_state() -> impl Strategy<Value = MergeStateStatus> {
    prop_oneof![
        Just(MergeStateStatus::Clean),
        Just(MergeStateStatus::Behind),
        Just(MergeStateStatus::Dirty),
        Just(MergeStateStatus::Unstable),
        Just(MergeStateStatus::Blocked),
        Just(MergeStateStatus::HasHooks),
        Just(MergeStateStatus::Draft),
        Just(MergeStateStatus::Unknown),
    ]
}

fn arb_check_gate_status() -> impl Strategy<Value = CheckGateStatus> {
    prop_oneof![
        Just(CheckGateStatus::Failing),
        Just(CheckGateStatus::Pending),
        Just(CheckGateStatus::Debouncing),
        Just(CheckGateStatus::Green),
    ]
}

fn arb_rel_path() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("src/core/pr_babysit.rs".to_owned()),
        Just("src/core/integrations.rs".to_owned()),
        Just("src/adapters/github.rs".to_owned()),
        Just("src/adapters/hub/lifecycle/github_pr.rs".to_owned()),
        Just("ui/hub/js/14_settings_integrations.js".to_owned()),
        Just("README.md".to_owned()),
        Just("Cargo.toml".to_owned()),
    ]
}

fn mk_check(id: u64, name: &str, status: &str, conclusion: Option<&str>) -> GitHubCheckRun {
    GitHubCheckRun {
        id,
        name: name.to_owned(),
        status: status.to_owned(),
        conclusion: conclusion.map(ToOwned::to_owned),
        html_url: Some(format!("https://github.com/acme/demo/runs/{id}")),
    }
}

fn mk_base_state(mode: PrBabysitMode, auto_merge_enabled: bool) -> PrBabysitState {
    PrBabysitState {
        key: PrWatcherKey::new("Acme", "Demo", 58).expect("valid watcher key"),
        run_id: "run-gh58-001".to_owned(),
        branch: "swarm/run-gh58-001-pr-babysit".to_owned(),
        mode,
        auto_merge_enabled,
        head_sha: "abcdef1234567890abcdef1234567890abcdef12".to_owned(),
        base_oid: "1111111111111111111111111111111111111111".to_owned(),
        last_snapshot: None,
        reported_keys: BTreeSet::new(),
        bot_summaries: BTreeMap::new(),
        merge_state: MergeStateStatus::Unknown,
        fix_rounds_used: 0,
        max_fix_rounds: DEFAULT_BABYSIT_MAX_FIX_ROUNDS,
        status: PrBabysitStatus::Watching,
        last_poll_epoch_secs: None,
        updated_at_utc: "2026-12-11T04:00:00Z".to_owned(),
    }
}

fn mk_clean_observation(now_epoch_secs: i64, head_sha: &str, base_oid: &str) -> PrPollObservation {
    PrPollObservation {
        now_epoch_secs,
        pr_state: "open".to_owned(),
        is_draft: false,
        merged: false,
        pr_author: "swarm-bot-owner".to_owned(),
        viewer: Some("hub-viewer".to_owned()),
        head_sha: head_sha.to_owned(),
        base_oid: base_oid.to_owned(),
        merge_state: MergeStateStatus::Clean,
        checks: vec![
            mk_check(1, "ci / rust-linux", "completed", Some("success")),
            mk_check(2, "ci / rust-windows", "completed", Some("success")),
        ],
        required_checks: vec!["ci / rust-linux".to_owned(), "ci / rust-windows".to_owned()],
        comments: Vec::new(),
        reviews: Vec::new(),
        review_threads: Vec::new(),
        pr_files: vec!["src/core/pr_babysit.rs".to_owned()],
        base_diff_files: Vec::new(),
    }
}

// ============================================================================
// INV-GH58-1: Single-watcher exclusivity (proptest)
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0058_0001),
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_watcher_key_case_normalization_and_validation(
        owner in arb_valid_owner(),
        repo in arb_valid_repo(),
        pr_number in 1u64..100_000,
    ) {
        let lower_key = PrWatcherKey::new(
            &owner.to_ascii_lowercase(),
            &repo.to_ascii_lowercase(),
            pr_number,
        ).expect("lowercase key must succeed");
        let upper_key = PrWatcherKey::new(
            &owner.to_ascii_uppercase(),
            &repo.to_ascii_uppercase(),
            pr_number,
        ).expect("uppercase key must succeed");

        prop_assert_eq!(&lower_key, &upper_key);
        prop_assert_eq!(lower_key.owner(), owner.to_ascii_lowercase());
        prop_assert_eq!(lower_key.repo(), repo.to_ascii_lowercase());
        prop_assert_eq!(lower_key.pr_number(), pr_number);
        prop_assert_eq!(
            lower_key.canonical_id(),
            format!("{}__{}__{}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase(), pr_number)
        );

        // pr_number == 0 and invalid owner/repo must fail closed.
        prop_assert!(PrWatcherKey::new(&owner, &repo, 0).is_err());
        prop_assert!(PrWatcherKey::new("", &repo, pr_number).is_err());
        prop_assert!(PrWatcherKey::new(&owner, "../escape", pr_number).is_err());
    }

    #[test]
    fn prop_watcher_registry_enforces_single_owner_exclusivity(
        owner in arb_valid_owner(),
        repo in arb_valid_repo(),
        pr_a in 1u64..50_000,
        pr_b_offset in 1u64..50_000,
        owner_one in "[a-z0-9_-]{3,12}",
        owner_two in "[a-z0-9_-]{3,12}",
    ) {
        prop_assume!(owner_one != owner_two);
        let pr_b = pr_a + pr_b_offset;

        let key_a_lower = PrWatcherKey::new(&owner.to_ascii_lowercase(), &repo.to_ascii_lowercase(), pr_a).unwrap();
        let key_a_upper = PrWatcherKey::new(&owner.to_ascii_uppercase(), &repo.to_ascii_uppercase(), pr_a).unwrap();
        let key_b = PrWatcherKey::new(&owner, &repo, pr_b).unwrap();

        let mut reg = PrWatcherRegistry::new();
        prop_assert_eq!(reg.active_count(), 0);

        // Blank owner token must fail closed.
        prop_assert!(reg.try_acquire(key_a_lower.clone(), "   ").is_err());
        prop_assert_eq!(reg.active_count(), 0);

        // First acquisition succeeds.
        prop_assert!(reg.try_acquire(key_a_lower.clone(), &owner_one).is_ok());
        prop_assert!(reg.is_active(&key_a_upper));
        prop_assert_eq!(reg.active_owner(&key_a_upper), Some(owner_one.as_str()));
        prop_assert_eq!(reg.active_count(), 1);

        // Second acquisition for same PR (even with different casing) must fail closed.
        prop_assert!(reg.try_acquire(key_a_upper.clone(), &owner_two).is_err());
        prop_assert!(reg.try_acquire(key_a_lower.clone(), &owner_one).is_err());
        prop_assert_eq!(reg.active_owner(&key_a_lower), Some(owner_one.as_str()));
        prop_assert_eq!(reg.active_count(), 1);

        // Distinct PR can still be acquired independently.
        prop_assert!(reg.try_acquire(key_b.clone(), &owner_two).is_ok());
        prop_assert_eq!(reg.active_count(), 2);

        // Non-owner cannot release key_a.
        prop_assert!(!reg.release(&key_a_upper, &owner_two));
        prop_assert!(reg.is_active(&key_a_lower));
        prop_assert_eq!(reg.active_owner(&key_a_lower), Some(owner_one.as_str()));

        // Rightful owner releases key_a, allowing owner_two to acquire it next.
        prop_assert!(reg.release(&key_a_upper, &owner_one));
        prop_assert!(!reg.is_active(&key_a_lower));
        prop_assert_eq!(reg.active_count(), 1);
        prop_assert!(reg.try_acquire(key_a_lower.clone(), &owner_two).is_ok());
        prop_assert_eq!(reg.active_owner(&key_a_lower), Some(owner_two.as_str()));
    }
}

// ============================================================================
// INV-GH58-2: No false greens — worst-bucket collapse, required checks & 2-poll debounce
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0058_0002),
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_duplicate_checks_collapse_to_worst_bucket_order_independently(
        checks in prop::collection::vec(arb_check_run(), 1..16),
    ) {
        let collapsed_fwd = collapse_checks(&checks);
        let mut reversed = checks.clone();
        reversed.reverse();
        let collapsed_rev = collapse_checks(&reversed);

        // Exact bucket per name must be order-independent and equal to maximum severity RANK.
        let fwd_buckets: BTreeMap<String, CheckBucket> = collapsed_fwd
            .iter()
            .map(|(k, v)| (k.clone(), v.bucket))
            .collect();
        let rev_buckets: BTreeMap<String, CheckBucket> = collapsed_rev
            .iter()
            .map(|(k, v)| (k.clone(), v.bucket))
            .collect();
        prop_assert_eq!(&fwd_buckets, &rev_buckets);

        let mut expected: BTreeMap<String, CheckBucket> = BTreeMap::new();
        for c in &checks {
            let b = classify_check_bucket(&c.status, c.conclusion.as_deref());
            expected
                .entry(c.name.clone())
                .and_modify(|cur| {
                    if b > *cur {
                        *cur = b;
                    }
                })
                .or_insert(b);
        }
        prop_assert_eq!(&fwd_buckets, &expected);

        // Adding a passing duplicate of a failing check must NEVER downgrade Fail.
        for (name, bucket) in &fwd_buckets {
            if *bucket == CheckBucket::Fail {
                let mut augmented = checks.clone();
                augmented.push(mk_check(999_999, name, "completed", Some("success")));
                let after = collapse_checks(&augmented);
                prop_assert_eq!(after.get(name).map(|c| c.bucket), Some(CheckBucket::Fail));
            }
        }
    }

    #[test]
    fn prop_missing_required_checks_stay_pending_and_two_poll_debounce(
        present_checks in prop::collection::vec(arb_check_run(), 0..10),
        required_checks in prop::collection::vec(arb_check_name(), 1..5),
        head_a in "[0-9a-f]{40}",
        head_b in "[0-9a-f]{40}",
    ) {
        prop_assume!(head_a != head_b);

        let snap = build_check_gate_snapshot(&head_a, &present_checks, &required_checks);
        let collapsed = collapse_checks(&present_checks);

        // Every required check must exist in gating_checks; any missing one must be Pending.
        for req in &required_checks {
            let bucket = snap.gating_checks.get(req).copied();
            prop_assert!(bucket.is_some(), "required check {req} omitted from snapshot");
            if !collapsed.contains_key(req) {
                prop_assert_eq!(bucket, Some(CheckBucket::Pending));
            }
        }

        let has_fail_or_cancel = snap
            .gating_checks
            .values()
            .any(|b| matches!(b, CheckBucket::Fail | CheckBucket::Cancel));
        let has_pending = snap
            .gating_checks
            .values()
            .any(|b| *b == CheckBucket::Pending);

        // Poll 1 (no previous snapshot) must NEVER be Green.
        let poll1 = evaluate_check_gate_status(&snap, None);
        prop_assert_ne!(poll1, CheckGateStatus::Green);

        if has_fail_or_cancel {
            prop_assert_eq!(poll1, CheckGateStatus::Failing);
            prop_assert_eq!(evaluate_check_gate_status(&snap, Some(&snap)), CheckGateStatus::Failing);
        } else if has_pending {
            prop_assert_eq!(poll1, CheckGateStatus::Pending);
            prop_assert_eq!(evaluate_check_gate_status(&snap, Some(&snap)), CheckGateStatus::Pending);
        } else {
            prop_assert_eq!(poll1, CheckGateStatus::Debouncing);
            // Poll 2 with a different head_sha must NOT become Green.
            let other_head = CheckGateSnapshot {
                head_sha: head_b,
                gating_checks: snap.gating_checks.clone(),
            };
            prop_assert_eq!(evaluate_check_gate_status(&snap, Some(&other_head)), CheckGateStatus::Debouncing);
            // Poll 2 with an identical snapshot on the same head_sha becomes Green.
            prop_assert_eq!(evaluate_check_gate_status(&snap, Some(&snap)), CheckGateStatus::Green);
        }
    }
}

#[test]
fn test_check_bucket_rank_ordering_and_fail_closed_unknowns() {
    assert!(CheckBucket::Fail > CheckBucket::Cancel);
    assert!(CheckBucket::Cancel > CheckBucket::Pending);
    assert!(CheckBucket::Pending > CheckBucket::Pass);
    assert!(CheckBucket::Pass > CheckBucket::Skipping);

    assert_eq!(
        classify_check_bucket("completed", Some("failure")),
        CheckBucket::Fail
    );
    assert_eq!(
        classify_check_bucket("completed", Some("timed_out")),
        CheckBucket::Fail
    );
    assert_eq!(
        classify_check_bucket("completed", Some("action_required")),
        CheckBucket::Fail
    );
    assert_eq!(
        classify_check_bucket("completed", Some("cancelled")),
        CheckBucket::Cancel
    );
    assert_eq!(classify_check_bucket("queued", None), CheckBucket::Pending);
    assert_eq!(
        classify_check_bucket("in_progress", None),
        CheckBucket::Pending
    );
    assert_eq!(
        classify_check_bucket("completed", Some("success")),
        CheckBucket::Pass
    );
    assert_eq!(
        classify_check_bucket("completed", Some("skipped")),
        CheckBucket::Skipping
    );
    assert_eq!(
        classify_check_bucket("completed", Some("neutral")),
        CheckBucket::Skipping
    );
    // Unknown status or missing conclusion on completed fails closed to Pending.
    assert_eq!(
        classify_check_bucket("completed", None),
        CheckBucket::Pending
    );
    assert_eq!(
        classify_check_bucket("unknown_state", Some("weird")),
        CheckBucket::Pending
    );
}

#[test]
fn test_empty_required_checks_gates_non_bot_ci_and_blocks_half_registered_matrix() {
    let head = "aaaa1111bbbb2222cccc3333dddd4444eeee5555";
    // Poll 1: only 1 CI check registered so far + Greptile review check.
    let poll1_checks = vec![
        mk_check(1, "ci / rust-linux", "completed", Some("success")),
        mk_check(2, "Greptile Review", "in_progress", None),
    ];
    let snap1 = build_check_gate_snapshot(head, &poll1_checks, &[]);
    // Review bot check is excluded from CI check gating (handled by bot review gating).
    assert!(snap1.gating_checks.contains_key("ci / rust-linux"));
    assert!(!snap1.gating_checks.contains_key("Greptile Review"));
    assert_eq!(
        evaluate_check_gate_status(&snap1, None),
        CheckGateStatus::Debouncing
    );

    // Poll 2: second matrix job registers as passing -> snapshot changed, so STILL Debouncing!
    let poll2_checks = vec![
        mk_check(1, "ci / rust-linux", "completed", Some("success")),
        mk_check(3, "ci / rust-windows", "completed", Some("success")),
    ];
    let snap2 = build_check_gate_snapshot(head, &poll2_checks, &[]);
    assert_eq!(
        evaluate_check_gate_status(&snap2, Some(&snap1)),
        CheckGateStatus::Debouncing
    );

    // Poll 3: identical snapshot -> now Green!
    assert_eq!(
        evaluate_check_gate_status(&snap2, Some(&snap2)),
        CheckGateStatus::Green
    );
}

// ============================================================================
// INV-GH58-3: Bot & noise discipline
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0058_0003),
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_actor_classification_disciplines_self_deploy_advisory_and_gating_bots(
        pr_author in "[a-z][a-z0-9-]{2,12}",
        viewer in "[a-z][a-z0-9-]{2,12}",
        human in "[a-z][a-z0-9-]{2,12}",
    ) {
        prop_assume!(
            human != pr_author
                && human != viewer
                && !human.starts_with("greptile")
                && !human.starts_with("macroscope")
                && !human.starts_with("coderabbit")
                && !human.starts_with("github-actions")
                && !human.starts_with("vercel")
                && !human.starts_with("netlify")
                && !human.starts_with("railway")
                && !human.starts_with("cloudflare")
        );

        prop_assert_eq!(
            classify_actor(&pr_author.to_ascii_uppercase(), &pr_author, Some(&viewer)),
            ActorKind::SelfActor
        );
        prop_assert_eq!(
            classify_actor(&viewer.to_ascii_uppercase(), &pr_author, Some(&viewer)),
            ActorKind::SelfActor
        );
        for deploy in [
            "github-actions[bot]",
            "github-actions",
            "vercel[bot]",
            "netlify[bot]",
            "railway[bot]",
            "cloudflare-workers-and-pages[bot]",
        ] {
            prop_assert_eq!(
                classify_actor(deploy, &pr_author, Some(&viewer)),
                ActorKind::StatusDeployBot
            );
        }
        for advisory in ["coderabbitai[bot]", "coderabbit", "CodeRabbitAI[bot]"] {
            prop_assert_eq!(
                classify_actor(advisory, &pr_author, Some(&viewer)),
                ActorKind::AdvisoryReviewBot
            );
            prop_assert_eq!(advisory_bot_family(advisory), Some("coderabbit"));
        }
        for gating in [
            "greptile-apps[bot]",
            "greptile",
            "macroscopeapp[bot]",
            "macroscope[bot]",
        ] {
            prop_assert_eq!(
                classify_actor(gating, &pr_author, Some(&viewer)),
                ActorKind::GatingReviewBot
            );
            prop_assert!(gating_bot_family(gating).is_some());
        }
        prop_assert_eq!(
            classify_actor(&human, &pr_author, Some(&viewer)),
            ActorKind::Human
        );
    }
}

#[test]
fn test_bot_noise_suppression_advisory_non_blocking_and_gating_bot_summary_edits() {
    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let base = "1111111111111111111111111111111111111111";
    let mut state = mk_base_state(PrBabysitMode::UntilReady, false);

    // Poll 1 (fresh -> baseline mode): establishes clean snapshot + records pre-existing state.
    let mut obs1 = mk_clean_observation(1_700_000_000, head, base);
    obs1.checks
        .push(mk_check(10, "Greptile Review", "in_progress", None));
    obs1.checks
        .push(mk_check(11, "CodeRabbit", "in_progress", None));
    let step1 = apply_poll_observation(&state, &obs1);
    assert!(step1.baseline_suppressed);
    assert!(step1.events.is_empty());
    assert_eq!(step1.recommended_action, BabysitAction::ContinueWatching);
    state = step1.next_state;

    // Poll 2: CI is now Green (2nd identical snapshot), deploy bots + self comment + coderabbit
    // unresolved thread appear, Greptile is STILL in_progress -> NOT ready yet, deploy/self ignored!
    let mut obs2 = obs1.clone();
    obs2.now_epoch_secs = 1_700_000_030;
    obs2.comments = vec![
        PrCommentSignal {
            id: 100,
            author: "github-actions[bot]".to_owned(),
            body: "Preview deployed".to_owned(),
            commit_sha: None,
        },
        PrCommentSignal {
            id: 101,
            author: "vercel[bot]".to_owned(),
            body: "Vercel preview ready".to_owned(),
            commit_sha: None,
        },
        PrCommentSignal {
            id: 102,
            author: "swarm-bot-owner".to_owned(),
            body: "Self note".to_owned(),
            commit_sha: None,
        },
        PrCommentSignal {
            id: 103,
            author: "hub-viewer".to_owned(),
            body: "Viewer note".to_owned(),
            commit_sha: None,
        },
    ];
    // CodeRabbit unresolved thread MUST NOT block ready!
    obs2.review_threads = vec![PrReviewThread {
        id: "thread-cr-1".to_owned(),
        is_resolved: false,
        author: "coderabbitai[bot]".to_owned(),
        path: Some("src/core/pr_babysit.rs".to_owned()),
        line: Some(10),
        body: "Advisory nit".to_owned(),
    }];
    let step2 = apply_poll_observation(&state, &obs2);
    assert!(!step2.baseline_suppressed);
    assert_eq!(step2.check_gate_status, CheckGateStatus::Green);
    assert_eq!(step2.unresolved_blocking_threads, 0);
    assert_eq!(step2.pending_gating_bots, vec!["greptile".to_owned()]);
    assert_eq!(step2.recommended_action, BabysitAction::ContinueWatching);
    // Zero CommentReceived events for deploy bots or self/viewer!
    assert!(
        !step2
            .events
            .iter()
            .any(|e| matches!(e, PrWatcherEvent::CommentReceived { .. })),
        "deploy bots and self/viewer comments must never emit CommentReceived: {:?}",
        step2.events
    );
    state = step2.next_state;

    // Poll 3: Greptile posts summary naming head[:7] ("abcdef1") and finishes; CodeRabbit is still
    // pending with its unresolved thread -> PR MUST become Ready!
    let mut obs3 = obs2.clone();
    obs3.now_epoch_secs = 1_700_000_060;
    obs3.checks = vec![
        mk_check(1, "ci / rust-linux", "completed", Some("success")),
        mk_check(2, "ci / rust-windows", "completed", Some("success")),
        mk_check(10, "Greptile Review", "completed", Some("success")),
        mk_check(11, "CodeRabbit", "in_progress", None),
    ];
    obs3.comments.push(PrCommentSignal {
        id: 200,
        author: "greptile-apps[bot]".to_owned(),
        body: "Reviewed commit abcdef1 — Confidence Score: 5/5 — Verdict: LGTM".to_owned(),
        commit_sha: Some(head.to_owned()),
    });
    let step3 = apply_poll_observation(&state, &obs3);
    assert!(step3.pending_gating_bots.is_empty());
    assert_eq!(step3.unresolved_blocking_threads, 0);
    assert_eq!(step3.recommended_action, BabysitAction::MarkReady);
    assert!(step3.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::GatingBotFinished { bot, head_sha }
            if bot == "greptile" && head_sha == head
    )));
    state = step3.next_state;

    // Poll 4: Whitespace-only edit to Greptile summary -> identical digest, NO summary edit event.
    let d_orig = normalize_bot_summary_digest(
        "Reviewed commit abcdef1 — Confidence Score: 5/5 — Verdict: LGTM",
    );
    let d_ws = normalize_bot_summary_digest(
        "  Reviewed   commit abcdef1 —\nConfidence Score: 5/5 — Verdict: LGTM  ",
    );
    let d_changed = normalize_bot_summary_digest(
        "Reviewed commit abcdef1 — Confidence Score: 2/5 — Verdict: Changes Requested",
    );
    assert_eq!(d_orig.len(), 12);
    assert!(
        d_orig
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(d_orig, d_ws);
    assert_ne!(d_orig, d_changed);

    let mut obs4 = obs3.clone();
    obs4.now_epoch_secs = 1_700_000_090;
    obs4.comments.last_mut().unwrap().body =
        "  Reviewed   commit abcdef1 —\nConfidence Score: 5/5 — Verdict: LGTM  ".to_owned();
    let step4 = apply_poll_observation(&state, &obs4);
    assert!(
        !step4
            .events
            .iter()
            .any(|e| matches!(e, PrWatcherEvent::GatingBotSummaryEdited { .. }))
    );
    state = step4.next_state;

    // Poll 5: Semantic verdict edit to Greptile summary -> MUST emit GatingBotSummaryEdited!
    let mut obs5 = obs4.clone();
    obs5.now_epoch_secs = 1_700_000_120;
    obs5.comments.last_mut().unwrap().body =
        "Reviewed commit abcdef1 — Confidence Score: 2/5 — Verdict: Changes Requested".to_owned();
    let step5 = apply_poll_observation(&state, &obs5);
    assert!(step5.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::GatingBotSummaryEdited { comment_id: 200, bot, digest }
            if bot == "greptile" && digest == &d_changed
    )));
}

#[test]
fn test_macroscope_gating_review_coderabbit_advisory_and_regular_comment_edit_suppression() {
    let old_head = "0000111122223333444455556666777788889999";
    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let base = "1111111111111111111111111111111111111111";
    let state0 = mk_base_state(PrBabysitMode::UntilReady, false);

    // Poll 1 (baseline): Macroscope reviewed an older commit; human left comment #301.
    let mut obs1 = mk_clean_observation(1_700_000_000, head, base);
    obs1.reviews = vec![PrReviewSignal {
        id: 1,
        author: "macroscopeapp[bot]".to_owned(),
        state: "COMMENTED".to_owned(),
        commit_sha: Some(old_head.to_owned()),
        body: Some("Reviewed old commit".to_owned()),
    }];
    obs1.comments = vec![PrCommentSignal {
        id: 301,
        author: "human-dev".to_owned(),
        body: "Initial comment".to_owned(),
        commit_sha: None,
    }];
    let step1 = apply_poll_observation(&state0, &obs1);
    assert!(step1.baseline_suppressed);

    // Poll 2: CI green, human EDITS comment #301 (must NOT re-emit), CodeRabbit finishes
    // (emits AdvisoryBotFinished once), Macroscope still hasn't reviewed `head` -> NOT ready yet!
    let mut obs2 = obs1.clone();
    obs2.now_epoch_secs = 1_700_000_030;
    obs2.comments[0].body = "Edited comment text".to_owned();
    obs2.reviews.push(PrReviewSignal {
        id: 2,
        author: "coderabbitai[bot]".to_owned(),
        state: "COMMENTED".to_owned(),
        commit_sha: Some(head.to_owned()),
        body: Some("Advisory summary".to_owned()),
    });
    let step2 = apply_poll_observation(&step1.next_state, &obs2);
    assert_eq!(step2.pending_gating_bots, vec!["macroscope".to_owned()]);
    assert_eq!(step2.recommended_action, BabysitAction::ContinueWatching);
    assert!(
        !step2.events.iter().any(|e| matches!(
            e,
            PrWatcherEvent::CommentReceived {
                comment_id: 301,
                ..
            }
        )),
        "editing a regular human comment must never re-emit CommentReceived"
    );
    assert!(step2.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::AdvisoryBotFinished { bot, head_sha }
            if bot == "coderabbit" && head_sha == head
    )));

    // Poll 3: Macroscope submits review on `head` -> pending_gating_bots clears & PR becomes Ready!
    let mut obs3 = obs2.clone();
    obs3.now_epoch_secs = 1_700_000_060;
    obs3.reviews.push(PrReviewSignal {
        id: 3,
        author: "macroscopeapp[bot]".to_owned(),
        state: "COMMENTED".to_owned(),
        commit_sha: Some(head.to_owned()),
        body: Some("Clean on latest head".to_owned()),
    });
    let step3 = apply_poll_observation(&step2.next_state, &obs3);
    assert!(step3.pending_gating_bots.is_empty());
    assert_eq!(step3.recommended_action, BabysitAction::MarkReady);
    assert!(step3.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::GatingBotFinished { bot, head_sha }
            if bot == "macroscope" && head_sha == head
    )));
    // CodeRabbit AdvisoryBotFinished must NOT replay on poll 3.
    assert!(
        !step3
            .events
            .iter()
            .any(|e| matches!(e, PrWatcherEvent::AdvisoryBotFinished { .. }))
    );
}

// ============================================================================
// INV-GH58-4: Bounded autonomy, config defaults, isolated worktree & secret redaction
// ============================================================================

#[test]
fn test_github_binding_babysit_safe_defaults_double_lock_and_validation() {
    // Legacy persisted JSON without babysit_* fields must deserialize with safe opt-in defaults.
    let legacy_json = r#"{
        "owner": "bristowbuilt",
        "repo": "swarm-runner",
        "pr_per_swarm": true,
        "draft_pr_default": true,
        "base_branch": "main",
        "auto_detected": false
    }"#;
    let binding: GitHubRepoBinding = serde_json::from_str(legacy_json).expect("legacy json");
    assert_eq!(binding.babysit_pr, PrBabysitMode::Off);
    assert_eq!(
        binding.babysit_max_fix_rounds,
        DEFAULT_BABYSIT_MAX_FIX_ROUNDS
    );
    assert_eq!(DEFAULT_BABYSIT_MAX_FIX_ROUNDS, 3);
    assert!(!binding.babysit_auto_merge);
    assert_eq!(binding.babysit_merge_method, GitHubMergeMethod::Squash);
    assert!(!effective_babysit_auto_merge(&binding));
    assert!(validate_github_binding(&binding).is_ok());

    // Double-lock opt-in: AutoMerge requires BOTH mode == AutoMerge AND babysit_auto_merge == true.
    let mut mode_only = binding.clone();
    mode_only.babysit_pr = PrBabysitMode::AutoMerge;
    mode_only.babysit_auto_merge = false;
    assert!(!effective_babysit_auto_merge(&mode_only));

    let mut flag_only = binding.clone();
    flag_only.babysit_pr = PrBabysitMode::UntilReady;
    flag_only.babysit_auto_merge = true;
    assert!(!effective_babysit_auto_merge(&flag_only));

    let mut both = binding.clone();
    both.babysit_pr = PrBabysitMode::AutoMerge;
    both.babysit_auto_merge = true;
    assert!(effective_babysit_auto_merge(&both));

    // Bounded budget validation: 0..=MAX_BABYSIT_FIX_ROUNDS accepted, > MAX rejected.
    let mut zero_budget = binding.clone();
    zero_budget.babysit_max_fix_rounds = 0;
    assert!(validate_github_binding(&zero_budget).is_ok());

    let mut max_budget = binding.clone();
    max_budget.babysit_max_fix_rounds = MAX_BABYSIT_FIX_ROUNDS;
    assert!(validate_github_binding(&max_budget).is_ok());

    let mut excessive = binding;
    excessive.babysit_max_fix_rounds = MAX_BABYSIT_FIX_ROUNDS + 1;
    assert!(validate_github_binding(&excessive).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0058_0004),
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_bounded_autonomy_fix_budget_never_exceeds_max(
        used in 0u32..12,
        max_rounds in 0u32..8,
    ) {
        let ci_blocker = ActionableBlocker::CiFailure {
            check_names: vec!["ci / rust-windows".to_owned()],
            is_infra_flake: false,
        };
        let decision = decide_fix_or_escalate(used, max_rounds, ci_blocker.clone());
        if used >= max_rounds {
            let escalated = matches!(decision, BabysitAction::EscalateToUser { .. });
            prop_assert!(escalated, "expected EscalateToUser, got {decision:?}");
        } else {
            match decision {
                BabysitAction::DispatchFixRound { round, max_rounds: mr, .. } => {
                    prop_assert_eq!(round, used + 1);
                    prop_assert_eq!(mr, max_rounds);
                    prop_assert!(round <= max_rounds);
                }
                other => prop_assert!(false, "expected DispatchFixRound, got {other:?}"),
            }
        }

        // Closed PR and ProductAmbiguity ALWAYS escalate regardless of remaining budget.
        let closed_decision =
            decide_fix_or_escalate(used, max_rounds.max(3), ActionableBlocker::PrClosed);
        let closed_escalated = matches!(closed_decision, BabysitAction::EscalateToUser { .. });
        prop_assert!(closed_escalated, "PrClosed must escalate: {closed_decision:?}");

        let ambig_decision = decide_fix_or_escalate(
            used,
            max_rounds.max(3),
            ActionableBlocker::ProductAmbiguity {
                summary: "pick API shape".to_owned(),
            },
        );
        let ambig_escalated = matches!(ambig_decision, BabysitAction::EscalateToUser { .. });
        prop_assert!(ambig_escalated, "ProductAmbiguity must escalate: {ambig_decision:?}");

        // record_fix_round_dispatched strictly enforces budget cap.
        let mut st = mk_base_state(PrBabysitMode::UntilReady, false);
        st.fix_rounds_used = used;
        st.max_fix_rounds = max_rounds;
        let next = record_fix_round_dispatched(&st);
        if used >= max_rounds {
            prop_assert!(next.is_err());
        } else {
            let next = next.unwrap();
            prop_assert_eq!(next.fix_rounds_used, used + 1);
            prop_assert_eq!(next.status, PrBabysitStatus::Fixing);
        }
    }

    #[test]
    fn prop_outbound_pr_text_redacts_known_secrets_and_embedded_tokens(
        known_secret in "[A-Za-z0-9_]{12,28}",
        ghp_tail in "[A-Za-z0-9]{20,36}",
        pat_tail in "[A-Za-z0-9_]{22,40}",
        prefix_msg in "[A-Za-z0-9 .:-]{1,32}",
    ) {
        let ghp_token = format!("ghp_{ghp_tail}");
        let pat_token = format!("github_pat_{pat_tail}");
        let raw = format!(
            "{prefix_msg} vault={known_secret} url=https://x-access-token:{ghp_token}@github.com/a/b.git auth=Bearer {pat_token}"
        );
        let safe = sanitize_outbound_pr_text(&raw, &[known_secret.as_str()]);
        prop_assert!(!safe.contains(&known_secret), "leaked vault secret in: {safe}");
        prop_assert!(!safe.contains(&ghp_token), "leaked ghp token in: {safe}");
        prop_assert!(!safe.contains(&pat_token), "leaked github_pat token in: {safe}");
        prop_assert!(safe.contains("[REDACTED]"));
        prop_assert!(safe.contains(&prefix_msg));
    }

    #[test]
    fn prop_isolated_worktree_target_forbids_user_checkout_and_base_branch(
        slug in "[a-z0-9-]{3,16}",
        base in prop_oneof![Just("main"), Just("master"), Just("develop")],
    ) {
        let swarm_branch = format!("swarm/run-1-{slug}");
        let user_root = "/Users/dev/project";
        let worktree = format!("/Users/dev/project/.swarm/worktrees/babysit-{slug}");

        // Valid isolated swarm worktree succeeds.
        prop_assert!(validate_babysit_worktree_target(&swarm_branch, base, &worktree, user_root).is_ok());

        // Same path as user checkout (with or without trailing slash) MUST fail closed.
        let user_root_slash = format!("{user_root}/");
        prop_assert!(validate_babysit_worktree_target(&swarm_branch, base, user_root, user_root).is_err());
        prop_assert!(
            validate_babysit_worktree_target(&swarm_branch, base, &user_root_slash, user_root).is_err()
        );

        // Base branch or non-swarm branch MUST fail closed.
        let feature_branch = format!("feature/{slug}");
        prop_assert!(validate_babysit_worktree_target(base, base, &worktree, user_root).is_err());
        prop_assert!(
            validate_babysit_worktree_target(&feature_branch, base, &worktree, user_root).is_err()
        );
    }
}

// ============================================================================
// INV-GH58-5: Merge-gate safety
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0058_0005),
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_base_file_overlap_is_normalized_sorted_intersection(
        pr_files in prop::collection::vec(arb_rel_path(), 0..6),
        base_files in prop::collection::vec(arb_rel_path(), 0..6),
    ) {
        // Inject leading `./` and Windows `\` variants into base_files to verify normalization.
        let noisy_base: Vec<String> = base_files
            .iter()
            .enumerate()
            .map(|(i, p)| {
                if i % 2 == 0 {
                    format!("./{p}")
                } else {
                    p.replace('/', "\\")
                }
            })
            .collect();

        let overlap = detect_base_file_overlap(&pr_files, &noisy_base);
        let pr_set: BTreeSet<String> = pr_files.into_iter().collect();
        let base_set: BTreeSet<String> = base_files.into_iter().collect();
        let expected: Vec<String> = pr_set.intersection(&base_set).cloned().collect();
        prop_assert_eq!(overlap, expected);
    }

    #[test]
    fn prop_merge_gate_strictly_requires_every_safety_precondition(
        auto_merge_enabled in any::<bool>(),
        is_open in any::<bool>(),
        is_draft in any::<bool>(),
        head_matches in any::<bool>(),
        merge_state in arb_merge_state(),
        check_gate_status in arb_check_gate_status(),
        unresolved_blocking_threads in 0usize..3,
        has_pending_gating_bot in any::<bool>(),
        has_base_overlap in any::<bool>(),
    ) {
        let pr_files = vec!["src/core/pr_babysit.rs".to_owned(), "src/core/integrations.rs".to_owned()];
        let post_green_base_changed_files = if has_base_overlap {
            vec!["src/core/pr_babysit.rs".to_owned()]
        } else {
            vec!["README.md".to_owned()]
        };
        let input = MergeGateInput {
            pr_state: if is_open { "open".to_owned() } else { "closed".to_owned() },
            is_draft,
            merge_state,
            check_gate_status,
            expected_head_sha: "abcdef1234567890abcdef1234567890abcdef12".to_owned(),
            live_head_sha: if head_matches {
                "abcdef1234567890abcdef1234567890abcdef12".to_owned()
            } else {
                "9999999999999999999999999999999999999999".to_owned()
            },
            unresolved_blocking_threads,
            pending_gating_bots: if has_pending_gating_bot {
                vec!["greptile".to_owned()]
            } else {
                Vec::new()
            },
            pr_files,
            post_green_base_changed_files,
            auto_merge_enabled,
        };

        let expected_allow = auto_merge_enabled
            && is_open
            && !is_draft
            && head_matches
            && matches!(merge_state, MergeStateStatus::Clean | MergeStateStatus::HasHooks)
            && check_gate_status == CheckGateStatus::Green
            && unresolved_blocking_threads == 0
            && !has_pending_gating_bot
            && !has_base_overlap;

        let decision = evaluate_merge_gate(&input);
        if expected_allow {
            prop_assert_eq!(decision, MergeGateDecision::AllowMerge);
        } else {
            match decision {
                MergeGateDecision::Refuse { reasons } => {
                    prop_assert!(!reasons.is_empty());
                    if !auto_merge_enabled {
                        prop_assert!(reasons.contains(&MergeBlockReason::AutoMergeDisabled));
                    }
                    if merge_state == MergeStateStatus::Dirty {
                        prop_assert!(reasons.contains(&MergeBlockReason::MergeStateDirty));
                    }
                    if merge_state == MergeStateStatus::Behind {
                        prop_assert!(reasons.contains(&MergeBlockReason::MergeStateBehind));
                    }
                    if check_gate_status != CheckGateStatus::Green {
                        prop_assert!(reasons.contains(&MergeBlockReason::ChecksNotGreen));
                    }
                    if has_base_overlap {
                        let has_overlap_reason = reasons.iter().any(|r| {
                            matches!(
                                r,
                                MergeBlockReason::PostGreenBaseFileOverlap { files }
                                    if files == &vec!["src/core/pr_babysit.rs".to_owned()]
                            )
                        });
                        prop_assert!(
                            has_overlap_reason,
                            "expected PostGreenBaseFileOverlap in {reasons:?}"
                        );
                    }
                }
                MergeGateDecision::AllowMerge => {
                    prop_assert!(false, "merge gate allowed unsafe input: {input:?}");
                }
            }
        }
    }
}

#[test]
fn test_merge_state_parser_handles_github_variants() {
    assert_eq!(MergeStateStatus::parse("CLEAN"), MergeStateStatus::Clean);
    assert_eq!(MergeStateStatus::parse("clean"), MergeStateStatus::Clean);
    assert_eq!(MergeStateStatus::parse("BEHIND"), MergeStateStatus::Behind);
    assert_eq!(MergeStateStatus::parse("DIRTY"), MergeStateStatus::Dirty);
    assert_eq!(
        MergeStateStatus::parse("UNSTABLE"),
        MergeStateStatus::Unstable
    );
    assert_eq!(
        MergeStateStatus::parse("BLOCKED"),
        MergeStateStatus::Blocked
    );
    assert_eq!(
        MergeStateStatus::parse("HAS_HOOKS"),
        MergeStateStatus::HasHooks
    );
    assert_eq!(MergeStateStatus::parse("DRAFT"), MergeStateStatus::Draft);
    assert_eq!(
        MergeStateStatus::parse("something_else"),
        MergeStateStatus::Unknown
    );
}

// ============================================================================
// INV-GH58-6: Crash recovery state persistence & 6-hour baseline staleness
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0058_0006),
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_staleness_threshold_matches_6_hour_boundary(
        last_poll in 1_000_000i64..2_000_000_000,
        delta in 0i64..(STALE_STATE_SECONDS * 2),
    ) {
        let mut st = mk_base_state(PrBabysitMode::UntilReady, false);
        prop_assert!(is_state_stale(&st, last_poll));

        st.last_poll_epoch_secs = Some(last_poll);
        let now = last_poll + delta;
        prop_assert_eq!(is_state_stale(&st, now), delta >= STALE_STATE_SECONDS);
    }
}

#[test]
fn test_crash_recovery_sqlite_persistence_no_replay_no_double_count() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).expect("mkdir");

    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let base = "1111111111111111111111111111111111111111";
    let key = PrWatcherKey::new("Acme", "Demo", 58).expect("key");

    // 1. Poll 1 (fresh state -> baseline mode records initial clean state).
    let state0 = mk_base_state(PrBabysitMode::UntilReady, false);
    let obs1 = mk_clean_observation(1_700_000_000, head, base);
    let step1 = apply_poll_observation(&state0, &obs1);
    assert!(step1.baseline_suppressed);

    // 2. Poll 2: CI check fails + human reviewer leaves comment -> emits events & dispatches round 1.
    let mut obs2 = obs1.clone();
    obs2.now_epoch_secs = 1_700_000_030;
    obs2.checks = vec![
        mk_check(1, "ci / rust-linux", "completed", Some("success")),
        mk_check(2, "ci / rust-windows", "completed", Some("failure")),
    ];
    obs2.comments = vec![PrCommentSignal {
        id: 501,
        author: "alice-reviewer".to_owned(),
        body: "Please gate Unix-only import behind cfg(unix)".to_owned(),
        commit_sha: None,
    }];
    let step2 = apply_poll_observation(&step1.next_state, &obs2);
    assert!(!step2.baseline_suppressed);
    assert_eq!(step2.check_gate_status, CheckGateStatus::Failing);
    assert!(step2.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::CheckFailed { check_name, bucket: CheckBucket::Fail, .. }
            if check_name == "ci / rust-windows"
    )));
    assert!(step2.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::CommentReceived {
            comment_id: 501,
            actor_kind: ActorKind::Human,
            ..
        }
    )));
    assert!(matches!(
        step2.recommended_action,
        BabysitAction::DispatchFixRound {
            round: 1,
            max_rounds: 3,
            ..
        }
    ));

    // Record fix round 1 dispatched (fix_rounds_used -> 1, status -> Fixing).
    let fixing_state = record_fix_round_dispatched(&step2.next_state).expect("round 1");
    assert_eq!(fixing_state.fix_rounds_used, 1);
    assert_eq!(fixing_state.status, PrBabysitStatus::Fixing);

    // 3. Persist to AdvisorStore SQLite, including a case-variant duplicate upsert + terminal PRs.
    {
        let store = AdvisorStore::open(&repo_dir).expect("open store");
        store
            .upsert_pr_babysit_state(&fixing_state)
            .expect("upsert");

        // Upserting same PR with uppercase owner/repo must overwrite the same row (no duplicate!).
        let mut same_pr_diff_case = fixing_state.clone();
        same_pr_diff_case.key = PrWatcherKey::new("ACME", "DEMO", 58).expect("key");
        store
            .upsert_pr_babysit_state(&same_pr_diff_case)
            .expect("upsert dedup");

        // Also persist terminal Merged and Stopped PRs.
        let mut merged_state = mk_base_state(PrBabysitMode::AutoMerge, true);
        merged_state.key = PrWatcherKey::new("acme", "demo", 59).expect("key 59");
        merged_state.status = PrBabysitStatus::Merged;
        store
            .upsert_pr_babysit_state(&merged_state)
            .expect("upsert merged");

        let mut stopped_state = mk_base_state(PrBabysitMode::UntilGreen, false);
        stopped_state.key = PrWatcherKey::new("acme", "demo", 60).expect("key 60");
        stopped_state.status = PrBabysitStatus::Stopped;
        store
            .upsert_pr_babysit_state(&stopped_state)
            .expect("upsert stopped");

        assert_eq!(store.list_pr_babysit_states().expect("list all").len(), 3);
        let active = store.list_active_pr_babysit_states().expect("list active");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].key, key);
    }

    // 4. Simulate Hub crash & restart (< 6 hours later): reopen fresh AdvisorStore.
    let reopened = AdvisorStore::open(&repo_dir).expect("reopen store");
    let loaded = reopened
        .get_pr_babysit_state(&PrWatcherKey::new("acme", "demo", 58).unwrap())
        .expect("get state")
        .expect("persisted state must exist");
    assert_eq!(loaded, fixing_state);

    // 5. Re-poll after short restart with the ALREADY-HANDLED failure & comment PLUS 1 new interim comment.
    let mut obs3 = obs2.clone();
    obs3.now_epoch_secs = 1_700_000_600; // 10 minutes later (< 6h STALE_STATE_SECONDS)
    obs3.comments.push(PrCommentSignal {
        id: 502,
        author: "bob-reviewer".to_owned(),
        body: "Also add a Windows unit test".to_owned(),
        commit_sha: None,
    });
    let step3 = apply_poll_observation(&loaded, &obs3);
    assert!(!step3.baseline_suppressed);
    // Already-handled failure and comment #501 MUST NOT replay!
    assert!(
        !step3
            .events
            .iter()
            .any(|e| matches!(e, PrWatcherEvent::CheckFailed { .. })),
        "already-reported CI failure replayed after restart: {:?}",
        step3.events
    );
    assert!(
        !step3.events.iter().any(|e| matches!(
            e,
            PrWatcherEvent::CommentReceived {
                comment_id: 501,
                ..
            }
        )),
        "already-reported comment #501 replayed after restart: {:?}",
        step3.events
    );
    // New interim comment #502 MUST be caught once!
    assert!(step3.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::CommentReceived {
            comment_id: 502,
            actor_kind: ActorKind::Human,
            ..
        }
    )));
    // fix_rounds_used MUST NOT reset or double-count across restart!
    assert_eq!(step3.next_state.fix_rounds_used, 1);
}

#[test]
fn test_base_branch_drift_alerts_only_when_base_commits_overlap_pr_files() {
    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let base1 = "1111111111111111111111111111111111111111";
    let base2 = "2222222222222222222222222222222222222222";
    let base3 = "3333333333333333333333333333333333333333";

    let state0 = mk_base_state(PrBabysitMode::UntilReady, false);
    let obs1 = mk_clean_observation(1_700_000_000, head, base1);
    let step1 = apply_poll_observation(&state0, &obs1);

    // Base moves to base2 touching only disjoint file `README.md` -> NO BaseOverlapDetected!
    let mut obs2 = mk_clean_observation(1_700_000_030, head, base2);
    obs2.base_diff_files = vec!["README.md".to_owned()];
    let step2 = apply_poll_observation(&step1.next_state, &obs2);
    assert!(
        !step2
            .events
            .iter()
            .any(|e| matches!(e, PrWatcherEvent::BaseOverlapDetected { .. }))
    );

    // Base moves to base3 touching `src/core/pr_babysit.rs` (in pr_files) -> MUST emit BaseOverlapDetected!
    let mut obs3 = mk_clean_observation(1_700_000_060, head, base3);
    obs3.merge_state = MergeStateStatus::Behind;
    obs3.base_diff_files = vec!["./src/core/pr_babysit.rs".to_owned()];
    let step3 = apply_poll_observation(&step2.next_state, &obs3);
    assert!(step3.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::BaseOverlapDetected { base_oid, overlapping_files }
            if base_oid == base3 && overlapping_files == &vec!["src/core/pr_babysit.rs".to_owned()]
    )));
    assert!(step3.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::MergeStateTransition {
            merge_state: MergeStateStatus::Behind,
            ..
        }
    )));
}
