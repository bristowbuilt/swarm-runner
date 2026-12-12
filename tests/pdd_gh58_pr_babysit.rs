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
//! - INV-GH58-6: Crash recovery state persistence (`STALE_STATE_SECONDS = 6 * 3600` baseline mode
//!   that suppresses historical events while preserving live actionable recommendations,
//!   `AdvisorStore` SQLite round-trip across reopen, per-`head_sha` failure dedup, no replay of
//!   handled events, capture of unseen interim events, no double-counting of `fix_rounds_used`,
//!   and resumable-only active listing).
//! - INV-GH58-7: Post-completion PR hook & Hub lifecycle wiring (`run_post_completion_pr_hook`
//!   honors `Off` vs `UntilReady` with idempotent single-row/single-lease creation, startup
//!   `resume_active_pr_babysitters` re-arms only resumable rows, and `post_babysit_pr_comment`
//!   scrubs vault & embedded secrets before HTTP POST).
//! - INV-GH58-8: Isolated worktree autonomous fix loop & rebase (repair turns execute inside a
//!   dedicated worktree on `swarm/*` leaving user checkout HEAD and `git status` byte-identical,
//!   increment `fix_rounds_used` by 1 per round, write an `AwaitingUser` Decision Card on budget
//!   exhaustion with zero further turns; clean rebase pushes new head & updates watched SHA while
//!   a real conflict escalates with an `AwaitingUser` Decision Card without force-pushing).
//! - INV-GH58-9: Hub HTTP controls (`GET /babysit`, `POST /stop`, `POST /resume`, `POST /merge`):
//!   status exposes persisted status & fix round count; Stop sets `Stopped`, releases lease, and
//!   silences future polls; Resume re-acquires a single idempotent lease; Merge Now freshly
//!   fetches live state and enforces `evaluate_merge_gate` (blocking `BEHIND`/`DIRTY`/overlap with
//!   0 merge calls, permitting explicit user Merge Now even when `babysit_auto_merge == false`,
//!   and issuing exactly 1 merge request using `binding.babysit_merge_method` when clean).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite uses unwrap/expect for clear assertion counterexamples"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Method, Request, StatusCode, Uri, header};
use axum::routing::any as any_route;
use axum::{Json, Router};
use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::lifecycle::github_pr::run_post_completion_pr_hook;
use swarm_runner::adapters::hub::lifecycle::pr_babysit::{
    BabysitRebaseOutcome, dispatch_pr_babysit_fix_round, poll_pr_babysitter_once,
    post_babysit_pr_comment, rebase_pr_babysit_branch, resume_active_pr_babysitters,
    start_pr_babysitter,
};
use swarm_runner::adapters::hub::{AdvisorStore, SwarmHub};
use swarm_runner::adapters::hub_web::{PeerIpOverride, build_hub_router};
use swarm_runner::adapters::integrations::IntegrationEndpoints;
use swarm_runner::adapters::secrets::set_secret;
use swarm_runner::core::escalation::EscalationStatus;
use swarm_runner::core::github::{GitHubCheckRun, GitHubMergeMethod, build_swarm_pr_branch};
use swarm_runner::core::integrations::{
    DEFAULT_BABYSIT_MAX_FIX_ROUNDS, GitHubRepoBinding, MAX_BABYSIT_FIX_ROUNDS, PrBabysitMode,
    RepoIntegrationsConfig, effective_babysit_auto_merge, validate_github_binding,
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
    assert_eq!(step1.events, []);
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
    assert_eq!(step3.pending_gating_bots, Vec::<String>::new());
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
    assert_eq!(step3.pending_gating_bots, Vec::<String>::new());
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
    // Persisted JSON without babysit_* fields defaults to safe watch+fix (`UntilReady`)
    // with `babysit_auto_merge == false`, while explicit `"off"` opts out cleanly.
    let legacy_json = r#"{
        "owner": "bristowbuilt",
        "repo": "swarm-runner",
        "pr_per_swarm": true,
        "draft_pr_default": true,
        "base_branch": "main",
        "auto_detected": false
    }"#;
    let binding: GitHubRepoBinding = serde_json::from_str(legacy_json).expect("legacy json");
    assert_eq!(binding.babysit_pr, PrBabysitMode::UntilReady);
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

// ============================================================================
// B2: Unresolved human & gating-bot threads block Ready until resolved
// ============================================================================

#[test]
fn test_unresolved_human_and_gating_bot_threads_block_ready_until_resolved() {
    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let base = "1111111111111111111111111111111111111111";
    let state0 = mk_base_state(PrBabysitMode::UntilReady, false);

    // Poll 1 (baseline): establish clean snapshot.
    let obs1 = mk_clean_observation(1_700_000_000, head, base);
    let step1 = apply_poll_observation(&state0, &obs1);

    // Poll 2: CI green, 1 unresolved human thread -> count == 1, NOT MarkReady!
    let mut obs2 = obs1.clone();
    obs2.now_epoch_secs = 1_700_000_030;
    obs2.review_threads = vec![PrReviewThread {
        id: "t-human-1".to_owned(),
        is_resolved: false,
        author: "alice-reviewer".to_owned(),
        path: Some("src/core/pr_babysit.rs".to_owned()),
        line: Some(42),
        body: "Handle empty head_sha".to_owned(),
    }];
    let step2 = apply_poll_observation(&step1.next_state, &obs2);
    assert_eq!(step2.check_gate_status, CheckGateStatus::Green);
    assert_eq!(step2.unresolved_blocking_threads, 1);
    assert_ne!(step2.recommended_action, BabysitAction::MarkReady);
    assert!(matches!(
        step2.recommended_action,
        BabysitAction::DispatchFixRound {
            blocker: ActionableBlocker::ReviewFeedback {
                thread_count: 1,
                ..
            },
            ..
        }
    ));

    // Poll 3: Add 1 unresolved Greptile thread too (plus Greptile finished on head) -> count == 2!
    let mut obs3 = obs2.clone();
    obs3.now_epoch_secs = 1_700_000_060;
    obs3.checks.push(mk_check(
        10,
        "Greptile Review",
        "completed",
        Some("success"),
    ));
    obs3.review_threads.push(PrReviewThread {
        id: "t-greptile-1".to_owned(),
        is_resolved: false,
        author: "greptile-apps[bot]".to_owned(),
        path: Some("src/core/pr_babysit.rs".to_owned()),
        line: Some(99),
        body: "Potential integer overflow".to_owned(),
    });
    let step3 = apply_poll_observation(&step2.next_state, &obs3);
    assert_eq!(step3.unresolved_blocking_threads, 2);
    assert_ne!(step3.recommended_action, BabysitAction::MarkReady);

    // Poll 4: Resolve human thread only; Greptile thread still unresolved -> count == 1, NOT MarkReady!
    let mut obs4 = obs3.clone();
    obs4.now_epoch_secs = 1_700_000_090;
    obs4.review_threads[0].is_resolved = true;
    let step4 = apply_poll_observation(&step3.next_state, &obs4);
    assert_eq!(step4.unresolved_blocking_threads, 1);
    assert_ne!(step4.recommended_action, BabysitAction::MarkReady);

    // Poll 5: Resolve Greptile thread too (even with an unresolved CodeRabbit advisory thread) ->
    // count == 0 and MarkReady!
    let mut obs5 = obs4.clone();
    obs5.now_epoch_secs = 1_700_000_120;
    obs5.review_threads[1].is_resolved = true;
    obs5.review_threads.push(PrReviewThread {
        id: "t-cr-advisory".to_owned(),
        is_resolved: false,
        author: "coderabbitai[bot]".to_owned(),
        path: Some("src/core/pr_babysit.rs".to_owned()),
        line: Some(5),
        body: "Style suggestion".to_owned(),
    });
    let step5 = apply_poll_observation(&step4.next_state, &obs5);
    assert_eq!(step5.unresolved_blocking_threads, 0);
    assert_eq!(step5.recommended_action, BabysitAction::MarkReady);
}

// ============================================================================
// B3: apply_poll_observation uses last_snapshot for debounce & head_sha change
// ============================================================================

#[test]
fn test_poll_observation_uses_last_snapshot_for_debounce_and_head_change() {
    let head1 = "1111aaaa1111aaaa1111aaaa1111aaaa1111aaaa";
    let head2 = "2222bbbb2222bbbb2222bbbb2222bbbb2222bbbb";
    let base = "0000000000000000000000000000000000000000";

    let mut state = mk_base_state(PrBabysitMode::UntilGreen, false);
    state.head_sha = head1.to_owned();
    assert!(state.last_snapshot.is_none());

    // Poll 1 on fresh state with all-green checks MUST be Debouncing (never Green!).
    let obs1 = mk_clean_observation(1_700_000_000, head1, base);
    let expected_snap1 = build_check_gate_snapshot(head1, &obs1.checks, &obs1.required_checks);
    let step1 = apply_poll_observation(&state, &obs1);
    assert_eq!(step1.check_gate_status, CheckGateStatus::Debouncing);
    assert_eq!(
        step1.next_state.last_snapshot.as_ref(),
        Some(&expected_snap1)
    );
    assert_ne!(step1.recommended_action, BabysitAction::MarkReady);

    // Poll 2 with identical snapshot on head1 -> Green!
    let mut obs2 = obs1.clone();
    obs2.now_epoch_secs = 1_700_000_030;
    let step2 = apply_poll_observation(&step1.next_state, &obs2);
    assert_eq!(step2.check_gate_status, CheckGateStatus::Green);
    assert_eq!(step2.recommended_action, BabysitAction::MarkReady);

    // Poll 3 after head_sha changes to head2 (even with all checks passing) MUST drop back to
    // Debouncing and update next_state.last_snapshot to head2's snapshot!
    let obs3 = mk_clean_observation(1_700_000_060, head2, base);
    let expected_snap2 = build_check_gate_snapshot(head2, &obs3.checks, &obs3.required_checks);
    let mut watching_again = step2.next_state;
    watching_again.status = PrBabysitStatus::Watching;
    let step3 = apply_poll_observation(&watching_again, &obs3);
    assert_eq!(step3.check_gate_status, CheckGateStatus::Debouncing);
    assert_eq!(
        step3.next_state.last_snapshot.as_ref(),
        Some(&expected_snap2)
    );
    assert_eq!(step3.next_state.head_sha, head2);
    assert_ne!(step3.recommended_action, BabysitAction::MarkReady);

    // Poll 4 with identical snapshot on head2 -> Green!
    let obs4 = mk_clean_observation(1_700_000_090, head2, base);
    let step4 = apply_poll_observation(&step3.next_state, &obs4);
    assert_eq!(step4.check_gate_status, CheckGateStatus::Green);
    assert_eq!(step4.recommended_action, BabysitAction::MarkReady);
}

// ============================================================================
// B4: Failure dedup is per head_sha and advances to round 2 on new head
// ============================================================================

#[test]
fn test_failure_dedup_is_per_head_sha_and_advances_to_round_2() {
    let head1 = "aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111";
    let head2 = "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222";
    let base = "0000000000000000000000000000000000000000";

    let mut state = mk_base_state(PrBabysitMode::UntilReady, false);
    state.head_sha = head1.to_owned();

    // Baseline clean poll on head1.
    let obs1 = mk_clean_observation(1_700_000_000, head1, base);
    let step1 = apply_poll_observation(&state, &obs1);

    // Poll 2 (head1): `ci / rust-windows` fails -> CheckFailed for head1 + DispatchFixRound(1).
    let mut obs2 = obs1.clone();
    obs2.now_epoch_secs = 1_700_000_030;
    obs2.checks = vec![
        mk_check(1, "ci / rust-linux", "completed", Some("success")),
        mk_check(2, "ci / rust-windows", "completed", Some("failure")),
    ];
    let step2 = apply_poll_observation(&step1.next_state, &obs2);
    assert!(step2.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::CheckFailed {
            head_sha,
            check_name,
            bucket: CheckBucket::Fail,
            ..
        } if head_sha == head1 && check_name == "ci / rust-windows"
    )));
    assert!(matches!(
        step2.recommended_action,
        BabysitAction::DispatchFixRound {
            round: 1,
            max_rounds: 3,
            ..
        }
    ));

    // Record round 1 dispatched (`fix_rounds_used == 1`).
    let after_round1 = record_fix_round_dispatched(&step2.next_state).expect("round 1");
    assert_eq!(after_round1.fix_rounds_used, 1);

    // Poll 3 (same head1, same failure) -> MUST NOT re-emit CheckFailed.
    let mut obs3 = obs2.clone();
    obs3.now_epoch_secs = 1_700_000_060;
    let step3 = apply_poll_observation(&after_round1, &obs3);
    assert!(
        !step3
            .events
            .iter()
            .any(|e| matches!(e, PrWatcherEvent::CheckFailed { .. })),
        "same failure on same head1 must stay deduplicated"
    );

    // Poll 4 (fix pushed -> NEW head2, SAME check name fails again) -> MUST re-emit CheckFailed
    // for head2 AND recommend DispatchFixRound { round: 2 }!
    let mut obs4 = mk_clean_observation(1_700_000_090, head2, base);
    obs4.checks = vec![
        mk_check(3, "ci / rust-linux", "completed", Some("success")),
        mk_check(4, "ci / rust-windows", "completed", Some("failure")),
    ];
    let step4 = apply_poll_observation(&step3.next_state, &obs4);
    assert!(step4.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::CheckFailed {
            head_sha,
            check_name,
            bucket: CheckBucket::Fail,
            ..
        } if head_sha == head2 && check_name == "ci / rust-windows"
    )));
    assert!(matches!(
        step4.recommended_action,
        BabysitAction::DispatchFixRound {
            round: 2,
            max_rounds: 3,
            ..
        }
    ));
}

// ============================================================================
// B5: Baseline & stale (>6h) states suppress events without swallowing actions
// ============================================================================

#[test]
fn test_baseline_and_stale_state_preserve_actionable_recommendation() {
    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let base = "1111111111111111111111111111111111111111";

    let mut failing_obs = mk_clean_observation(1_700_000_000, head, base);
    failing_obs.checks = vec![
        mk_check(1, "ci / rust-linux", "completed", Some("success")),
        mk_check(2, "ci / rust-windows", "completed", Some("failure")),
    ];

    // 1. Fresh state (last_poll_epoch_secs = None) with already-failing required check:
    //    baseline suppresses historical events, yet STILL recommends DispatchFixRound(1)!
    let fresh = mk_base_state(PrBabysitMode::UntilReady, false);
    let step_fresh = apply_poll_observation(&fresh, &failing_obs);
    assert!(step_fresh.baseline_suppressed);
    assert_eq!(step_fresh.events, []);
    assert_eq!(step_fresh.check_gate_status, CheckGateStatus::Failing);
    assert!(matches!(
        step_fresh.recommended_action,
        BabysitAction::DispatchFixRound {
            round: 1,
            max_rounds: 3,
            blocker: ActionableBlocker::CiFailure { .. }
        }
    ));

    // 2. Stale state (last_poll_epoch_secs + STALE_STATE_SECONDS) through apply_poll_observation:
    //    baseline_suppressed == true, events empty, yet STILL recommends DispatchFixRound(1)!
    let mut stale = mk_base_state(PrBabysitMode::UntilReady, false);
    stale.last_poll_epoch_secs = Some(1_700_000_000);
    let mut stale_obs = failing_obs.clone();
    stale_obs.now_epoch_secs = 1_700_000_000 + STALE_STATE_SECONDS;
    let step_stale = apply_poll_observation(&stale, &stale_obs);
    assert!(step_stale.baseline_suppressed);
    assert_eq!(step_stale.events, []);
    assert!(matches!(
        step_stale.recommended_action,
        BabysitAction::DispatchFixRound {
            round: 1,
            max_rounds: 3,
            blocker: ActionableBlocker::CiFailure { .. }
        }
    ));

    // 3. Stale state with exhausted budget STILL recommends EscalateToUser!
    stale.fix_rounds_used = stale.max_fix_rounds;
    let step_exhausted = apply_poll_observation(&stale, &stale_obs);
    assert!(step_exhausted.baseline_suppressed);
    assert!(matches!(
        step_exhausted.recommended_action,
        BabysitAction::EscalateToUser {
            blocker: ActionableBlocker::CiFailure { .. },
            ..
        }
    ));
}

// ============================================================================
// B6: Per-mode (UntilGreen / AutoMerge / auto_merge=false) & terminal outcomes
// ============================================================================

#[test]
fn test_poll_observation_per_mode_and_terminal_outcomes() {
    let head = "abcdef1234567890abcdef1234567890abcdef12";
    let base = "1111111111111111111111111111111111111111";

    // 1. UntilGreen: Green checks -> MarkReady even while Greptile is still in_progress!
    let mut obs_greptile_pending = mk_clean_observation(1_700_000_000, head, base);
    obs_greptile_pending
        .checks
        .push(mk_check(10, "Greptile Review", "in_progress", None));
    let ug0 = mk_base_state(PrBabysitMode::UntilGreen, false);
    let ug1 = apply_poll_observation(&ug0, &obs_greptile_pending);
    let mut obs_ug2 = obs_greptile_pending.clone();
    obs_ug2.now_epoch_secs = 1_700_000_030;
    let ug2 = apply_poll_observation(&ug1.next_state, &obs_ug2);
    assert_eq!(ug2.check_gate_status, CheckGateStatus::Green);
    assert_eq!(ug2.recommended_action, BabysitAction::MarkReady);
    assert_eq!(ug2.next_state.status, PrBabysitStatus::Ready);

    // 2. AutoMerge WITH opt-in enabled (`auto_merge_enabled = true`) -> AttemptAutoMerge!
    let clean_obs1 = mk_clean_observation(1_700_000_000, head, base);
    let am_on0 = mk_base_state(PrBabysitMode::AutoMerge, true);
    let am_on1 = apply_poll_observation(&am_on0, &clean_obs1);
    let clean_obs2 = mk_clean_observation(1_700_000_030, head, base);
    let am_on2 = apply_poll_observation(&am_on1.next_state, &clean_obs2);
    assert_eq!(am_on2.check_gate_status, CheckGateStatus::Green);
    assert_eq!(am_on2.recommended_action, BabysitAction::AttemptAutoMerge);

    // 3. AutoMerge WITHOUT opt-in (`auto_merge_enabled = false`) -> MarkReady (never AttemptAutoMerge)!
    let am_off0 = mk_base_state(PrBabysitMode::AutoMerge, false);
    let am_off1 = apply_poll_observation(&am_off0, &clean_obs1);
    let am_off2 = apply_poll_observation(&am_off1.next_state, &clean_obs2);
    assert_eq!(am_off2.recommended_action, BabysitAction::MarkReady);
    assert_eq!(am_off2.next_state.status, PrBabysitStatus::Ready);

    // 4. Terminal merged PR -> MarkMerged + PrMerged event + Merged status!
    let mut merged_obs = clean_obs2.clone();
    merged_obs.merged = true;
    merged_obs.pr_state = "closed".to_owned();
    let step_merged = apply_poll_observation(&am_on1.next_state, &merged_obs);
    assert_eq!(step_merged.recommended_action, BabysitAction::MarkMerged);
    assert_eq!(step_merged.next_state.status, PrBabysitStatus::Merged);
    assert!(step_merged.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::PrMerged { head_sha } if head_sha == head
    )));

    // 5. Terminal closed (unmerged) PR -> EscalateToUser(PrClosed) + PrClosed event + Stopped status!
    let mut closed_obs = clean_obs2;
    closed_obs.merged = false;
    closed_obs.pr_state = "closed".to_owned();
    let step_closed = apply_poll_observation(&am_on1.next_state, &closed_obs);
    assert!(matches!(
        step_closed.recommended_action,
        BabysitAction::EscalateToUser {
            blocker: ActionableBlocker::PrClosed,
            ..
        }
    ));
    assert_eq!(step_closed.next_state.status, PrBabysitStatus::Stopped);
    assert!(step_closed.events.iter().any(|e| matches!(
        e,
        PrWatcherEvent::PrClosed { head_sha } if head_sha == head
    )));
}

// ============================================================================
// Adapter / Lifecycle / Worktree / Rebase / Hub HTTP Test Infrastructure
// ============================================================================

#[derive(Debug, Clone)]
struct RecordedTurn {
    cwd: PathBuf,
    branch: String,
    user_message: String,
}

#[derive(Debug, Default)]
struct RecordingExec {
    turns: Mutex<Vec<RecordedTurn>>,
}

impl RecordingExec {
    fn recorded(&self) -> Vec<RecordedTurn> {
        self.turns.lock().unwrap().clone()
    }
}

impl TurnExecutor for RecordingExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let cwd = req.cwd.clone();
        let branch = Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&cwd)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        self.turns.lock().unwrap().push(RecordedTurn {
            cwd,
            branch,
            user_message: req.user_message,
        });
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: None,
                final_text: "Applied bounded repair".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Initializes a real temporary git repo (`main`) + bare `origin.git` + a `swarm/...` branch
/// pushed to origin while keeping the user's primary checkout strictly on `main`.
fn init_repo_with_swarm_branch(
    tmp: &TempDir,
    branch_name: &str,
    file_name: &str,
    file_content: &str,
) -> (PathBuf, PathBuf, PathBuf, String) {
    let root = tmp.path();
    let hub_home = root.join("hub");
    let repo_dir = root.join("repo");
    let bare_dir = root.join("origin.git");
    fs::create_dir_all(&hub_home).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&bare_dir).unwrap();

    run_git(&bare_dir, &["init", "--bare", "-q", "-b", "main"]);
    run_git(&repo_dir, &["init", "-q", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.email", "gh58@test.local"]);
    run_git(&repo_dir, &["config", "user.name", "GH58 Test"]);
    fs::write(repo_dir.join("base.txt"), "base line\n").unwrap();
    fs::write(repo_dir.join("shared.txt"), "original line\n").unwrap();
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-q", "-m", "initial base"]);
    let bare_str = bare_dir.display().to_string();
    run_git(&repo_dir, &["remote", "add", "origin", &bare_str]);
    run_git(&repo_dir, &["push", "-q", "-u", "origin", "main"]);

    // Create the swarm branch, add one commit, push it to origin, then switch user checkout back to `main`.
    run_git(&repo_dir, &["checkout", "-q", "-b", branch_name]);
    let target_file = repo_dir.join(file_name);
    if let Some(parent) = target_file.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&target_file, file_content).unwrap();
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-q", "-m", "swarm work"]);
    let branch_sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    run_git(&repo_dir, &["push", "-q", "-u", "origin", branch_name]);
    run_git(&repo_dir, &["checkout", "-q", "main"]);

    (hub_home, repo_dir, bare_dir, branch_sha)
}

struct MockGitHubState {
    pr_created_count: AtomicUsize,
    head_ref: Mutex<String>,
    head_sha: Mutex<String>,
    base_sha: Mutex<String>,
    mergeable_state: Mutex<String>,
    pr_files: Mutex<Vec<String>>,
    compare_files: Mutex<Vec<String>>,
    check_runs: Mutex<Value>,
    required_checks: Mutex<Vec<String>>,
    posted_comments: Mutex<Vec<String>>,
    merge_requests: Mutex<Vec<Value>>,
    poll_get_hits: AtomicUsize,
}

impl Default for MockGitHubState {
    fn default() -> Self {
        Self {
            pr_created_count: AtomicUsize::new(0),
            head_ref: Mutex::new("swarm/run-gh58-001-pr-babysit".to_owned()),
            head_sha: Mutex::new("abcdef1234567890abcdef1234567890abcdef12".to_owned()),
            base_sha: Mutex::new("1111111111111111111111111111111111111111".to_owned()),
            mergeable_state: Mutex::new("clean".to_owned()),
            pr_files: Mutex::new(vec!["src/core/pr_babysit.rs".to_owned()]),
            compare_files: Mutex::new(Vec::new()),
            check_runs: Mutex::new(json!([
                {
                    "id": 1,
                    "name": "ci / rust-linux",
                    "status": "completed",
                    "conclusion": "success",
                    "html_url": "https://github.com/acme/demo/runs/1"
                }
            ])),
            required_checks: Mutex::new(vec!["ci / rust-linux".to_owned()]),
            posted_comments: Mutex::new(Vec::new()),
            merge_requests: Mutex::new(Vec::new()),
            poll_get_hits: AtomicUsize::new(0),
        }
    }
}

fn mock_pr_json(st: &MockGitHubState) -> Value {
    let head_ref = st.head_ref.lock().unwrap().clone();
    let head_sha = st.head_sha.lock().unwrap().clone();
    let base_sha = st.base_sha.lock().unwrap().clone();
    let mergeable_state = st.mergeable_state.lock().unwrap().clone();
    json!({
        "number": 58,
        "title": "GH #58 PR Babysit",
        "body": "Automated PR",
        "state": "open",
        "draft": false,
        "merged": false,
        "mergeable_state": mergeable_state,
        "head": { "ref": head_ref, "sha": head_sha },
        "base": { "ref": "main", "sha": base_sha },
        "html_url": "https://github.com/acme/demo/pull/58",
        "user": { "login": "swarm-bot" },
        "additions": 10,
        "deletions": 2,
        "changed_files": 1,
        "created_at": "2026-12-11T00:00:00Z",
        "updated_at": "2026-12-11T00:00:00Z"
    })
}

async fn mock_github_handler(
    State(st): State<Arc<MockGitHubState>>,
    method: Method,
    uri: Uri,
    raw: String,
) -> (StatusCode, Json<Value>) {
    let path = uri.path();

    if method == Method::POST && path == "/repos/acme/demo/pulls" {
        let prev = st.pr_created_count.fetch_add(1, Ordering::SeqCst);
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if let Some(h) = parsed["head"].as_str() {
            *st.head_ref.lock().unwrap() = h.to_owned();
        }
        if prev == 0 {
            return (StatusCode::CREATED, Json(mock_pr_json(&st)));
        }
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "message": "A pull request already exists" })),
        );
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls" {
        return (StatusCode::OK, Json(json!([mock_pr_json(&st)])));
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls/58" {
        st.poll_get_hits.fetch_add(1, Ordering::SeqCst);
        return (StatusCode::OK, Json(mock_pr_json(&st)));
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls/58/files" {
        let files: Vec<Value> = st
            .pr_files
            .lock()
            .unwrap()
            .iter()
            .map(|f| {
                json!({
                    "filename": f,
                    "status": "modified",
                    "additions": 5,
                    "deletions": 1
                })
            })
            .collect();
        return (StatusCode::OK, Json(Value::Array(files)));
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls/58/reviews" {
        return (StatusCode::OK, Json(json!([])));
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls/58/comments" {
        return (StatusCode::OK, Json(json!([])));
    }

    if method == Method::GET && path == "/repos/acme/demo/issues/58/comments" {
        return (StatusCode::OK, Json(json!([])));
    }

    if method == Method::POST && path == "/repos/acme/demo/issues/58/comments" {
        st.posted_comments.lock().unwrap().push(raw.clone());
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let body = parsed["body"].as_str().unwrap_or("").to_owned();
        return (
            StatusCode::CREATED,
            Json(json!({
                "id": 9001,
                "user": { "login": "swarm-bot" },
                "body": body,
                "html_url": "https://github.com/acme/demo/pull/58#issuecomment-9001",
                "created_at": "2026-12-11T00:05:00Z"
            })),
        );
    }

    if method == Method::GET
        && path.starts_with("/repos/acme/demo/commits/")
        && path.ends_with("/check-runs")
    {
        let runs = st.check_runs.lock().unwrap().clone();
        return (StatusCode::OK, Json(json!({ "check_runs": runs })));
    }

    if method == Method::GET && path.starts_with("/repos/acme/demo/compare/") {
        let files: Vec<Value> = st
            .compare_files
            .lock()
            .unwrap()
            .iter()
            .map(|f| json!({ "filename": f, "status": "modified" }))
            .collect();
        return (
            StatusCode::OK,
            Json(json!({ "status": "ahead", "ahead_by": 1, "files": files })),
        );
    }

    if method == Method::GET
        && path == "/repos/acme/demo/branches/main/protection/required_status_checks"
    {
        let reqs = st.required_checks.lock().unwrap().clone();
        return (StatusCode::OK, Json(json!({ "contexts": reqs })));
    }

    if method == Method::GET && path == "/repos/acme/demo/rules/branches/main" {
        return (StatusCode::OK, Json(json!([])));
    }

    if method == Method::PUT && path == "/repos/acme/demo/pulls/58/merge" {
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        st.merge_requests.lock().unwrap().push(parsed);
        return (
            StatusCode::OK,
            Json(json!({
                "merged": true,
                "sha": "merged_commit_sha_585858",
                "message": "Pull Request successfully merged"
            })),
        );
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "message": format!("unmocked route {method} {path}") })),
    )
}

async fn spawn_mock_github() -> (
    Arc<MockGitHubState>,
    SocketAddr,
    tokio::task::JoinHandle<()>,
) {
    let mock = Arc::new(MockGitHubState::default());
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind mock github");
    let addr = listener.local_addr().expect("local addr");
    let app = Router::new()
        .fallback(any_route(mock_github_handler))
        .with_state(Arc::clone(&mock));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (mock, addr, handle)
}

async fn hub_http_req(
    router: &Router,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, Value, String) {
    let payload = if body.is_empty() {
        Body::empty()
    } else {
        Body::from(body.to_owned())
    };
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "127.0.0.1:7742")
        .header(header::CONTENT_TYPE, "application/json")
        .body(payload)
        .expect("build request");
    req.extensions_mut()
        .insert(PeerIpOverride(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    let resp = router.clone().oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1 << 20).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let parsed = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, parsed, text)
}

// ============================================================================
// INV-GH58-7 / B1(a–d, f): Post-completion PR hook, startup resume & redaction
// ============================================================================

#[tokio::test]
async fn test_hook_babysit_off_opens_pr_without_watcher_state() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let run_id = "run-hook-off";
    let title = "Babysit Off Test";
    let branch = build_swarm_pr_branch(run_id, title);
    let (home, repo_dir, _bare, branch_sha) =
        init_repo_with_swarm_branch(&tmp, &branch, "feat.txt", "change\n");
    *mock.head_sha.lock().unwrap() = branch_sha;

    set_secret(&home, "GITHUB_TOKEN", "ghp_HookOffToken1234567890").unwrap();
    let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingExec::default())).unwrap());
    hub.set_integration_endpoints(IntegrationEndpoints::new(
        format!("http://{addr}"),
        format!("http://{addr}/graphql"),
    ));
    let reg = hub.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                draft_pr_default: false,
                base_branch: Some("main".into()),
                auto_detected: false,
                babysit_pr: PrBabysitMode::Off,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let out = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
    assert_eq!(out.pr_number, Some(58), "notice: {:?}", out.notice);

    // B1(a): When babysit_pr == Off, ZERO pr_babysit_state rows and ZERO active leases exist!
    let rows = store.list_pr_babysit_states().expect("list states");
    assert!(
        rows.is_empty(),
        "expected no babysit rows when Off, got: {rows:?}"
    );
    assert_eq!(hub.pr_babysit_active_count(), 0);

    server.abort();
}

#[tokio::test]
async fn test_hook_babysit_until_ready_registers_single_watcher_and_is_idempotent() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let run_id = "run-hook-on";
    let title = "Babysit Until Ready";
    let branch = build_swarm_pr_branch(run_id, title);
    let (home, repo_dir, _bare, branch_sha) =
        init_repo_with_swarm_branch(&tmp, &branch, "feat.txt", "change\n");
    *mock.head_sha.lock().unwrap() = branch_sha.clone();

    set_secret(&home, "GITHUB_TOKEN", "ghp_HookReadyToken1234567890").unwrap();
    let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingExec::default())).unwrap());
    hub.set_integration_endpoints(IntegrationEndpoints::new(
        format!("http://{addr}"),
        format!("http://{addr}/graphql"),
    ));
    let reg = hub.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                draft_pr_default: false,
                base_branch: Some("main".into()),
                auto_detected: false,
                babysit_pr: PrBabysitMode::UntilReady,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    // B1(b): First hook run opens PR #58 and registers 1 Watching row + 1 active lease.
    let out1 = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
    assert_eq!(out1.pr_number, Some(58), "notice: {:?}", out1.notice);

    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
    let rows1 = store.list_pr_babysit_states().expect("list states");
    assert_eq!(rows1.len(), 1);
    assert_eq!(rows1[0].key, key);
    assert_eq!(rows1[0].run_id, run_id);
    assert_eq!(rows1[0].branch, branch);
    assert_eq!(rows1[0].head_sha, branch_sha);
    assert_eq!(rows1[0].status, PrBabysitStatus::Watching);
    assert!(hub.is_pr_babysit_active(&key));
    assert_eq!(hub.pr_babysit_active_count(), 1);

    // B1(c): Re-running the hook (reused PR #58) AND calling start_pr_babysitter again MUST still
    // leave exactly 1 DB row and 1 active registry lease!
    let out2 = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
    assert_eq!(out2.pr_number, Some(58));
    let started_again = start_pr_babysitter(&hub, &reg.id, run_id, &branch, 58, &branch_sha)
        .await
        .expect("idempotent start");
    assert!(!started_again, "duplicate start must return Ok(false)");

    assert_eq!(store.list_pr_babysit_states().unwrap().len(), 1);
    assert_eq!(hub.pr_babysit_active_count(), 1);

    server.abort();
}

#[tokio::test]
async fn test_resume_active_babysitters_rearms_only_resumable_rows() {
    let tmp = TempDir::new().unwrap();
    let (home, repo_dir, _bare, _sha) =
        init_repo_with_swarm_branch(&tmp, "swarm/run-resume-1", "a.txt", "a\n");

    let hub1 = Arc::new(SwarmHub::open(home.clone(), Arc::new(RecordingExec::default())).unwrap());
    let _reg = hub1.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                babysit_pr: PrBabysitMode::UntilReady,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    for (num, status) in [
        (58, PrBabysitStatus::Watching),
        (59, PrBabysitStatus::Fixing),
        (60, PrBabysitStatus::Merged),
        (61, PrBabysitStatus::Stopped),
    ] {
        let mut st = mk_base_state(PrBabysitMode::UntilReady, false);
        st.key = PrWatcherKey::new("acme", "demo", num).unwrap();
        st.status = status;
        store.upsert_pr_babysit_state(&st).unwrap();
    }
    drop(hub1);

    // B1(d): Simulate fresh Hub startup pointed at local mock endpoint (never real api.github.com).
    let (_mock, addr, server) = spawn_mock_github().await;
    let hub2 = Arc::new(SwarmHub::open(home, Arc::new(RecordingExec::default())).unwrap());
    hub2.set_integration_endpoints(IntegrationEndpoints::new(
        format!("http://{addr}"),
        format!("http://{addr}/graphql"),
    ));
    assert_eq!(hub2.pr_babysit_active_count(), 0);

    let resumed = resume_active_pr_babysitters(&hub2)
        .await
        .expect("resume active babysitters");
    let k58 = PrWatcherKey::new("acme", "demo", 58).unwrap();
    let k59 = PrWatcherKey::new("acme", "demo", 59).unwrap();
    let k60 = PrWatcherKey::new("acme", "demo", 60).unwrap();
    let k61 = PrWatcherKey::new("acme", "demo", 61).unwrap();

    assert_eq!(resumed.len(), 2);
    assert!(resumed.contains(&k58));
    assert!(resumed.contains(&k59));
    assert!(hub2.is_pr_babysit_active(&k58));
    assert!(hub2.is_pr_babysit_active(&k59));
    assert!(!hub2.is_pr_babysit_active(&k60));
    assert!(!hub2.is_pr_babysit_active(&k61));
    assert_eq!(hub2.pr_babysit_active_count(), 2);

    server.abort();
}

#[tokio::test]
async fn test_outbound_pr_comment_redacts_vault_and_embedded_secrets() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let (home, repo_dir, _bare, _sha) =
        init_repo_with_swarm_branch(&tmp, "swarm/run-redact-1", "a.txt", "a\n");

    let vault_gh = "ghp_VaultTokenSecret1234567890abcdef";
    let vault_custom = "vault_super_secret_value_998877";
    let inline_pat = "github_pat_InlineLeakedSecret0011223344";
    set_secret(&home, "GITHUB_TOKEN", vault_gh).unwrap();
    set_secret(&home, "CUSTOM_API_SECRET", vault_custom).unwrap();

    let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingExec::default())).unwrap());
    hub.set_integration_endpoints(IntegrationEndpoints::new(
        format!("http://{addr}"),
        format!("http://{addr}/graphql"),
    ));
    let reg = hub.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                babysit_pr: PrBabysitMode::UntilReady,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    // B1(f): Outbound comment carries vault secret + GitHub token + inline PAT -> ALL scrubbed!
    let raw_comment = format!(
        "Rebuttal: verified line 42; debug vault={vault_custom} tok={vault_gh} auth=Bearer {inline_pat}"
    );
    let sent = post_babysit_pr_comment(&hub, &reg.id, 58, &raw_comment)
        .await
        .expect("post redacted comment");
    assert!(!sent.contains(vault_custom));
    assert!(!sent.contains(vault_gh));
    assert!(!sent.contains(inline_pat));
    assert!(sent.contains("[REDACTED]"));

    let captured = mock.posted_comments.lock().unwrap().clone();
    assert_eq!(captured.len(), 1, "mock GitHub must receive 1 comment POST");
    assert!(
        !captured[0].contains(vault_custom),
        "vault secret leaked over HTTP: {}",
        captured[0]
    );
    assert!(
        !captured[0].contains(vault_gh),
        "GITHUB_TOKEN leaked over HTTP: {}",
        captured[0]
    );
    assert!(
        !captured[0].contains(inline_pat),
        "inline PAT leaked over HTTP: {}",
        captured[0]
    );
    assert!(captured[0].contains("[REDACTED]"));

    server.abort();
}

// ============================================================================
// INV-GH58-8 / B1(e) + #10: Isolated worktree fix-loop dispatch & rebase
// ============================================================================

#[tokio::test]
async fn test_fix_loop_dispatch_isolated_worktree_budget_and_exhaustion_card() {
    let tmp = TempDir::new().unwrap();
    let run_id = "run-fix-loop-1";
    let branch = build_swarm_pr_branch(run_id, "fix-loop");
    let (home, repo_dir, _bare, branch_sha) =
        init_repo_with_swarm_branch(&tmp, &branch, "feat.txt", "v1\n");

    let exec = Arc::new(RecordingExec::default());
    let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
    let reg = hub.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                base_branch: Some("main".into()),
                babysit_pr: PrBabysitMode::UntilReady,
                babysit_max_fix_rounds: 2,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
    let mut st = mk_base_state(PrBabysitMode::UntilReady, false);
    st.key = key.clone();
    st.run_id = run_id.to_owned();
    st.branch = branch.clone();
    st.head_sha = branch_sha;
    st.fix_rounds_used = 0;
    st.max_fix_rounds = 2;
    store.upsert_pr_babysit_state(&st).unwrap();

    let user_head_before = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    let user_branch_before = run_git(&repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"]);
    let user_status_before = run_git(&repo_dir, &["status", "--porcelain"]);
    let canon_repo = fs::canonicalize(&repo_dir).unwrap();

    let blocker = ActionableBlocker::CiFailure {
        check_names: vec!["ci / rust-windows".to_owned()],
        is_infra_flake: false,
    };

    // Round 1: repair turn runs in an isolated worktree != repo_dir on `swarm/...`.
    let after1 = dispatch_pr_babysit_fix_round(&hub, &reg.id, &key, &blocker, "E0433 windows")
        .await
        .expect("round 1");
    assert_eq!(after1.fix_rounds_used, 1);
    let turns1 = exec.recorded();
    assert_eq!(turns1.len(), 1);
    let turn1_cwd = fs::canonicalize(&turns1[0].cwd).unwrap_or_else(|_| turns1[0].cwd.clone());
    assert_ne!(
        turn1_cwd, canon_repo,
        "fix turn MUST NOT execute in user's primary repo checkout"
    );
    assert_eq!(
        turns1[0].branch, branch,
        "fix turn MUST execute on the swarm PR branch"
    );
    assert!(
        turns1[0].user_message.contains("E0433 windows"),
        "fix turn prompt must include diagnostic context: {}",
        turns1[0].user_message
    );
    assert_eq!(run_git(&repo_dir, &["rev-parse", "HEAD"]), user_head_before);
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        user_branch_before
    );
    assert_eq!(
        run_git(&repo_dir, &["status", "--porcelain"]),
        user_status_before
    );

    // Round 2: fix_rounds_used advances to 2.
    let after2 = dispatch_pr_babysit_fix_round(&hub, &reg.id, &key, &blocker, "still failing")
        .await
        .expect("round 2");
    assert_eq!(after2.fix_rounds_used, 2);
    assert_eq!(exec.recorded().len(), 2);

    // Round 3 (budget exhausted: 2 == 2): ZERO turn dispatched, status == Blocked, and an
    // AwaitingUser Decision Card is written to AdvisorStore!
    let after3 = dispatch_pr_babysit_fix_round(&hub, &reg.id, &key, &blocker, "budget exceeded")
        .await
        .expect("budget exhaustion escalation");
    assert_eq!(after3.fix_rounds_used, 2);
    assert_eq!(after3.status, PrBabysitStatus::Blocked);
    assert_eq!(
        exec.recorded().len(),
        2,
        "no repair turn may be dispatched once fix_rounds_used == max_fix_rounds"
    );

    let cards = store.list_escalations().expect("list escalations");
    assert!(
        cards
            .iter()
            .any(|c| c.run_id == run_id && c.status == EscalationStatus::AwaitingUser),
        "exhausted fix budget must write an AwaitingUser Decision Card, got: {cards:?}"
    );
    // User checkout remains byte-identical throughout.
    assert_eq!(run_git(&repo_dir, &["rev-parse", "HEAD"]), user_head_before);
    assert_eq!(
        run_git(&repo_dir, &["status", "--porcelain"]),
        user_status_before
    );
}

#[tokio::test]
async fn test_rebase_clean_pushes_new_head_and_conflict_escalates_without_force_push() {
    let tmp = TempDir::new().unwrap();
    let clean_run = "run-rebase-clean";
    let clean_branch = build_swarm_pr_branch(clean_run, "clean-rebase");
    let (home, repo_dir, bare_dir, old_clean_sha) =
        init_repo_with_swarm_branch(&tmp, &clean_branch, "feature_only.txt", "swarm feature\n");

    // Create a second swarm branch that modifies `shared.txt` so advancing `main` will conflict.
    let conflict_run = "run-rebase-conflict";
    let conflict_branch = build_swarm_pr_branch(conflict_run, "conflict-rebase");
    run_git(&repo_dir, &["checkout", "-q", "-b", &conflict_branch]);
    fs::write(repo_dir.join("shared.txt"), "swarm conflicting line\n").unwrap();
    run_git(&repo_dir, &["add", "shared.txt"]);
    run_git(&repo_dir, &["commit", "-q", "-m", "swarm edits shared.txt"]);
    let old_conflict_sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    run_git(&repo_dir, &["push", "-q", "-u", "origin", &conflict_branch]);
    run_git(&repo_dir, &["checkout", "-q", "main"]);

    // Advance `origin/main` from a separate clone so user's local `main` checkout is untouched!
    let adv_dir = tmp.path().join("advancer");
    run_git(
        tmp.path(),
        &[
            "clone",
            "-q",
            "-b",
            "main",
            &bare_dir.display().to_string(),
            &adv_dir.display().to_string(),
        ],
    );
    run_git(&adv_dir, &["config", "user.email", "base@test.local"]);
    run_git(&adv_dir, &["config", "user.name", "Base Advancer"]);
    fs::write(adv_dir.join("other_base.txt"), "disjoint base commit\n").unwrap();
    fs::write(adv_dir.join("shared.txt"), "main conflicting line\n").unwrap();
    run_git(&adv_dir, &["add", "."]);
    run_git(&adv_dir, &["commit", "-q", "-m", "advance main"]);
    let new_origin_main_sha = run_git(&adv_dir, &["rev-parse", "HEAD"]);
    run_git(&adv_dir, &["push", "-q", "origin", "main"]);

    let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingExec::default())).unwrap());
    let reg = hub.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                base_branch: Some("main".into()),
                babysit_pr: PrBabysitMode::UntilReady,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    // Seed both PR babysit rows.
    let clean_key = PrWatcherKey::new("acme", "demo", 70).unwrap();
    let mut clean_st = mk_base_state(PrBabysitMode::UntilReady, false);
    clean_st.key = clean_key.clone();
    clean_st.run_id = clean_run.to_owned();
    clean_st.branch = clean_branch.clone();
    clean_st.head_sha = old_clean_sha.clone();
    store.upsert_pr_babysit_state(&clean_st).unwrap();

    let conflict_key = PrWatcherKey::new("acme", "demo", 71).unwrap();
    let mut conflict_st = mk_base_state(PrBabysitMode::UntilReady, false);
    conflict_st.key = conflict_key.clone();
    conflict_st.run_id = conflict_run.to_owned();
    conflict_st.branch = conflict_branch.clone();
    conflict_st.head_sha = old_conflict_sha.clone();
    store.upsert_pr_babysit_state(&conflict_st).unwrap();

    // Capture user checkout baseline after Hub registration and AdvisorStore setup.
    let user_head_before = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    let user_status_before = run_git(&repo_dir, &["status", "--porcelain"]);

    // Subcase A: Clean rebase -> rebased onto origin/main, pushed to origin, persisted head_sha updated!
    let clean_out = rebase_pr_babysit_branch(&hub, &reg.id, &clean_key)
        .await
        .expect("clean rebase");
    assert!(
        matches!(clean_out, BabysitRebaseOutcome::RebasedAndPushed { .. }),
        "expected RebasedAndPushed, got {clean_out:?}"
    );
    if let BabysitRebaseOutcome::RebasedAndPushed { new_head_sha } = clean_out {
        assert_ne!(new_head_sha, old_clean_sha);
        let remote_sha = run_git(
            &bare_dir,
            &["rev-parse", &format!("refs/heads/{clean_branch}")],
        );
        assert_eq!(remote_sha, new_head_sha);
        // Verify origin/main is now an ancestor of the rebased branch.
        let is_ancestor = Command::new("git")
            .args([
                "merge-base",
                "--is-ancestor",
                &new_origin_main_sha,
                &new_head_sha,
            ])
            .current_dir(&bare_dir)
            .status()
            .unwrap()
            .success();
        assert!(
            is_ancestor,
            "rebased branch must include new origin/main commit"
        );

        let reloaded = store.get_pr_babysit_state(&clean_key).unwrap().unwrap();
        assert_eq!(reloaded.head_sha, new_head_sha);
    }

    // Subcase B: Real merge conflict -> escalates with AwaitingUser Decision Card, remote branch
    // SHA untouched (no force-push), status Blocked!
    let conflict_out = rebase_pr_babysit_branch(&hub, &reg.id, &conflict_key)
        .await
        .expect("conflict escalation");
    assert!(
        matches!(conflict_out, BabysitRebaseOutcome::ConflictEscalated { .. }),
        "expected ConflictEscalated, got {conflict_out:?}"
    );
    if let BabysitRebaseOutcome::ConflictEscalated { escalation_id } = conflict_out {
        let esc = store
            .get_escalation(&escalation_id)
            .expect("escalation card must exist");
        assert_eq!(esc.status, EscalationStatus::AwaitingUser);
        let remote_sha = run_git(
            &bare_dir,
            &["rev-parse", &format!("refs/heads/{conflict_branch}")],
        );
        assert_eq!(
            remote_sha, old_conflict_sha,
            "conflict must NEVER force-push or alter remote branch"
        );
        let reloaded = store.get_pr_babysit_state(&conflict_key).unwrap().unwrap();
        assert_eq!(reloaded.status, PrBabysitStatus::Blocked);
        assert_eq!(reloaded.head_sha, old_conflict_sha);
    }

    // User's primary checkout MUST remain byte-identical!
    assert_eq!(run_git(&repo_dir, &["rev-parse", "HEAD"]), user_head_before);
    assert_eq!(
        run_git(&repo_dir, &["status", "--porcelain"]),
        user_status_before
    );
}

// ============================================================================
// INV-GH58-9 / #10: Hub HTTP controls (status, Stop, Resume/Retry, Merge Now)
// ============================================================================

#[tokio::test]
async fn test_hub_http_babysit_controls_status_stop_resume_and_merge_now() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let run_id = "run-http-ctrl";
    let branch = build_swarm_pr_branch(run_id, "http-controls");
    let (home, repo_dir, _bare, branch_sha) =
        init_repo_with_swarm_branch(&tmp, &branch, "src/core/pr_babysit.rs", "// edit\n");

    let old_base_sha = "1111111111111111111111111111111111111111";
    let new_base_sha = "2222222222222222222222222222222222222222";
    *mock.head_ref.lock().unwrap() = branch.clone();
    *mock.head_sha.lock().unwrap() = branch_sha.clone();
    *mock.base_sha.lock().unwrap() = new_base_sha.to_owned();

    set_secret(&home, "GITHUB_TOKEN", "ghp_HttpControlsToken12345678").unwrap();
    let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingExec::default())).unwrap());
    hub.set_integration_endpoints(IntegrationEndpoints::new(
        format!("http://{addr}"),
        format!("http://{addr}/graphql"),
    ));
    let reg = hub.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    // Explicitly test babysit_auto_merge == false AND custom merge method Rebase!
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                base_branch: Some("main".into()),
                babysit_pr: PrBabysitMode::UntilReady,
                babysit_max_fix_rounds: 3,
                babysit_auto_merge: false,
                babysit_merge_method: GitHubMergeMethod::Rebase,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
    let mut seeded = mk_base_state(PrBabysitMode::UntilReady, false);
    seeded.key = key.clone();
    seeded.run_id = run_id.to_owned();
    seeded.branch = branch.clone();
    seeded.head_sha = branch_sha.clone();
    seeded.base_oid = old_base_sha.to_owned();
    seeded.fix_rounds_used = 1;
    seeded.status = PrBabysitStatus::Watching;
    // Populate last_snapshot matching mock's passing check so live re-fetch evaluates Green.
    let mut gating = BTreeMap::new();
    gating.insert("ci / rust-linux".to_owned(), CheckBucket::Pass);
    seeded.last_snapshot = Some(CheckGateSnapshot {
        head_sha: branch_sha.clone(),
        gating_checks: gating,
    });
    seeded.last_poll_epoch_secs = Some(1_700_000_000);
    store.upsert_pr_babysit_state(&seeded).unwrap();
    hub.pr_babysit_registry()
        .lock()
        .unwrap()
        .try_acquire(key.clone(), "initial-watcher")
        .unwrap();

    let router = build_hub_router(Arc::clone(&hub));
    let base_url = format!("/api/repos/{}/github/pulls/58/babysit", reg.id);

    // 1. GET status returns persisted PrBabysitStatus and fix_rounds_used.
    let (st_code, st_body, st_raw) = hub_http_req(&router, "GET", &base_url, "").await;
    assert_eq!(st_code, StatusCode::OK, "status body: {st_raw}");
    assert_eq!(st_body["status"].as_str(), Some("watching"));
    assert_eq!(st_body["fix_rounds_used"].as_u64(), Some(1));

    // 2. POST stop sets Stopped, releases lease, and a later poll does nothing.
    let (stop_code, stop_body, stop_raw) =
        hub_http_req(&router, "POST", &format!("{base_url}/stop"), "").await;
    assert_eq!(stop_code, StatusCode::OK, "stop body: {stop_raw}");
    assert_eq!(stop_body["status"].as_str(), Some("stopped"));
    assert!(!hub.is_pr_babysit_active(&key));
    assert_eq!(
        store.get_pr_babysit_state(&key).unwrap().unwrap().status,
        PrBabysitStatus::Stopped
    );
    let hits_before = mock.poll_get_hits.load(Ordering::SeqCst);
    let polled_stopped = poll_pr_babysitter_once(&hub, &reg.id, &key)
        .await
        .expect("poll on stopped must no-op");
    assert_eq!(polled_stopped.status, PrBabysitStatus::Stopped);
    assert_eq!(
        mock.poll_get_hits.load(Ordering::SeqCst),
        hits_before,
        "polling a Stopped babysitter must do nothing"
    );

    // 3. POST resume re-acquires lease; calling twice still leaves exactly 1 lease!
    let (res1_code, res1_body, res1_raw) =
        hub_http_req(&router, "POST", &format!("{base_url}/resume"), "").await;
    assert_eq!(res1_code, StatusCode::OK, "resume1 body: {res1_raw}");
    assert_eq!(res1_body["status"].as_str(), Some("watching"));
    assert!(hub.is_pr_babysit_active(&key));
    assert_eq!(hub.pr_babysit_active_count(), 1);

    let (res2_code, _, res2_raw) =
        hub_http_req(&router, "POST", &format!("{base_url}/resume"), "").await;
    assert_eq!(res2_code, StatusCode::OK, "resume2 body: {res2_raw}");
    assert_eq!(
        hub.pr_babysit_active_count(),
        1,
        "calling resume twice must still leave exactly one lease"
    );

    // 4. POST merge (Merge Now) calls evaluate_merge_gate on freshly fetched state:
    //    4a. BEHIND -> refused (409), 0 merge requests to mock GitHub!
    *mock.mergeable_state.lock().unwrap() = "behind".to_owned();
    let (m_behind, _, _) = hub_http_req(&router, "POST", &format!("{base_url}/merge"), "").await;
    assert_eq!(m_behind, StatusCode::CONFLICT);
    assert!(mock.merge_requests.lock().unwrap().is_empty());

    //    4b. DIRTY -> refused (409), 0 merge requests to mock GitHub!
    *mock.mergeable_state.lock().unwrap() = "dirty".to_owned();
    let (m_dirty, _, _) = hub_http_req(&router, "POST", &format!("{base_url}/merge"), "").await;
    assert_eq!(m_dirty, StatusCode::CONFLICT);
    assert!(mock.merge_requests.lock().unwrap().is_empty());

    //    4c. CLEAN but overlapping base diff (`src/core/pr_babysit.rs`) -> refused (409), 0 merge requests!
    *mock.mergeable_state.lock().unwrap() = "clean".to_owned();
    *mock.compare_files.lock().unwrap() = vec!["src/core/pr_babysit.rs".to_owned()];
    let (m_overlap, _, _) = hub_http_req(&router, "POST", &format!("{base_url}/merge"), "").await;
    assert_eq!(m_overlap, StatusCode::CONFLICT);
    assert!(mock.merge_requests.lock().unwrap().is_empty());

    //    4c'. CLEAN + disjoint base diff, but live CI check failing -> refused (409), 0 merge requests!
    *mock.compare_files.lock().unwrap() = vec!["README.md".to_owned()];
    *mock.check_runs.lock().unwrap() = json!([
        {
            "id": 1,
            "name": "ci / rust-linux",
            "status": "completed",
            "conclusion": "failure",
            "html_url": "https://github.com/acme/demo/runs/1"
        }
    ]);
    let (m_red_ci, _, _) = hub_http_req(&router, "POST", &format!("{base_url}/merge"), "").await;
    assert_eq!(m_red_ci, StatusCode::CONFLICT);
    assert!(mock.merge_requests.lock().unwrap().is_empty());

    //    4c''. CLEAN + green CI, but live head_sha moved to an unverified SHA -> refused (409), 0 merge requests!
    *mock.check_runs.lock().unwrap() = json!([
        {
            "id": 1,
            "name": "ci / rust-linux",
            "status": "completed",
            "conclusion": "success",
            "html_url": "https://github.com/acme/demo/runs/1"
        }
    ]);
    *mock.head_sha.lock().unwrap() = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_owned();
    let (m_stale_head, _, _) =
        hub_http_req(&router, "POST", &format!("{base_url}/merge"), "").await;
    assert_eq!(m_stale_head, StatusCode::CONFLICT);
    assert!(mock.merge_requests.lock().unwrap().is_empty());

    //    4d. Restore verified head_sha + CLEAN + green CI + disjoint base diff (`README.md`)
    //        with babysit_auto_merge == false: explicit manual Merge Now succeeds (200 OK),
    //        sends EXACTLY 1 merge request using configured `babysit_merge_method` ("rebase"),
    //        marks Merged, and releases lease!
    *mock.head_sha.lock().unwrap() = branch_sha.clone();
    let (m_ok, m_ok_body, m_ok_raw) =
        hub_http_req(&router, "POST", &format!("{base_url}/merge"), "").await;
    assert_eq!(m_ok, StatusCode::OK, "merge ok body: {m_ok_raw}");
    assert_eq!(m_ok_body["merged"].as_bool(), Some(true));

    let merges = mock.merge_requests.lock().unwrap().clone();
    assert_eq!(merges.len(), 1, "mock must receive exactly 1 merge request");
    assert_eq!(
        merges[0]["merge_method"].as_str(),
        Some("rebase"),
        "Merge Now must use configured binding.babysit_merge_method"
    );
    assert_eq!(
        store.get_pr_babysit_state(&key).unwrap().unwrap().status,
        PrBabysitStatus::Merged
    );
    assert!(!hub.is_pr_babysit_active(&key));

    server.abort();
}
