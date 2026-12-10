#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration and proptest assertions fail tests explicitly"
)]

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use swarm_runner::core::board::{
    BoardPost, MemberRecord, StallDiagnosis, diagnose_stall, should_wake_member,
};
use swarm_runner::core::checks::{
    BoundaryConfig, FindingKind, LayerSpec, SourceFile, check_layer_boundaries,
    scan_ratchet_and_deferrals,
};
use swarm_runner::core::pdd::{
    InvariantSignOff, PddSpec, SignOffMode, validate_role_separation, verify_locked_spec_unchanged,
};
use swarm_runner::core::policy::{authorize_kill, authorize_model_switch, authorize_set_title};
use swarm_runner::core::types::{
    ChannelName, MemberName, MemberState, ProofTier, RepoPosture, RoleId, Seq, WakeMode,
    WorkspaceMode,
};

fn arb_worker_name() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9]{1,8}".prop_filter("exclude reserved handles", |s| {
        s != "all" && s != "coordinator" && !s.starts_with("coordinator-")
    })
}

fn arb_channel_name() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9]{1,8}".prop_filter("exclude main", |s| s != "main")
}

fn make_member(
    name: &str,
    role: RoleId,
    parent: Option<&str>,
    channels: Vec<&str>,
) -> MemberRecord {
    MemberRecord {
        name: MemberName::parse_any(name).expect("valid member"),
        role,
        parent: parent.map(|p| MemberName::parse_any(p).expect("valid parent")),
        model: "gemini-3-pro".to_owned(),
        workspace_mode: WorkspaceMode::Inherit,
        workspace_path: "/repo".to_owned(),
        channels: channels
            .into_iter()
            .map(|c| ChannelName::parse(c).expect("valid channel"))
            .collect(),
        state: MemberState::Waiting,
        wake_mode: WakeMode::Mentions,
        wait_since: Seq::ZERO,
        last_read_seq: Seq::ZERO,
        last_post_seq: Seq::ZERO,
        last_error: None,
        owned_paths: Vec::new(),
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 200,
        .. ProptestConfig::default()
    })]

    /// INV-01 (Doorbell Wakeup Isolation):
    /// Under `mentions_only = true`, a waiting worker MUST NOT wake for posts that do not
    /// address it by `@name`, `@prefix`, `@all`, or `@#channel` — and MUST wake when addressed
    /// past `since` (unless killed or self-sent).
    #[test]
    fn inv_01_doorbell_wakeup_semantics(
        worker_a in arb_worker_name(),
        worker_b in arb_worker_name(),
        ch in arb_channel_name(),
        since in 0u64..100,
        seq in 1u64..200,
    ) {
        prop_assume!(worker_a != worker_b);
        let member_a = make_member(&worker_a, RoleId::Builder, Some("coordinator"), vec![&ch]);
        let sender_b = MemberName::parse_any(&worker_b).expect("sender");
        let channel = ChannelName::parse(&ch).expect("channel");

        let unmentioned = BoardPost::new(
            Seq(seq),
            "2026-11-28T00:00:00Z".to_owned(),
            channel.clone(),
            sender_b.clone(),
            "status update with no mention".to_owned(),
        );
        prop_assert!(!should_wake_member(&member_a, &unmentioned, Seq(since), true));

        let mentioned = BoardPost::new(
            Seq(seq),
            "2026-11-28T00:00:00Z".to_owned(),
            channel.clone(),
            sender_b.clone(),
            format!("@{worker_a} please check #1"),
        );
        prop_assert_eq!(
            should_wake_member(&member_a, &mentioned, Seq(since), true),
            seq > since
        );

        let chan_ping = BoardPost::new(
            Seq(seq),
            "2026-11-28T00:00:00Z".to_owned(),
            ChannelName::main(),
            sender_b,
            format!("@#{ch} cross-channel ping"),
        );
        prop_assert_eq!(
            should_wake_member(&member_a, &chan_ping, Seq(since), true),
            seq > since
        );
    }

    /// INV-02 (Group Prefix Addressing):
    /// Numbered workers `<prefix>-<k>` MUST wake on `@<prefix>`, while `<prefix>x` MUST NOT.
    #[test]
    fn inv_02_numbered_prefix_matching(prefix in "[a-z]{2,7}", idx in 1u32..64) {
        let numbered = MemberName::parse_worker(&format!("{prefix}-{idx}")).expect("numbered");
        let unrelated = MemberName::parse_worker(&format!("{prefix}x")).expect("unrelated");
        prop_assert!(numbered.matches_mention(&prefix));
        prop_assert!(!unrelated.matches_mention(&prefix));
    }

    /// INV-03 (PDD Lock Soundness):
    /// For any PDD tier != Fast, a spec can lock IF AND ONLY IF invariant sign-off exists.
    #[test]
    fn inv_03_pdd_lock_requires_signoff(has_signoff in any::<bool>()) {
        let mut spec = PddSpec::new(
            "core-spec".to_owned(),
            ProofTier::Standard,
            MemberName::parse_worker("spec-auth").expect("author"),
            vec!["Conservation invariant".to_owned()],
            vec!["tests/pdd_invariants.rs".to_owned()],
        );
        if has_signoff {
            spec.record_sign_off(InvariantSignOff {
                mode: SignOffMode::Interactive,
                approver: "human".to_owned(),
                approved_at_utc: "2026-11-28T00:00:00Z".to_owned(),
            }).expect("signoff");
        }
        prop_assert_eq!(spec.lock("deadbeef".to_owned()).is_ok(), has_signoff);
    }

    /// INV-04 (PDD Strict Separation of Duties):
    /// A Builder can NEVER also act as SpecAuthor, Reviewer, Qa, VisualCritic, or FormalVerifier,
    /// and a SpecAuthor can NEVER autonomously approve their own spec.
    #[test]
    fn inv_04_pdd_role_separation(name in arb_worker_name()) {
        let member = MemberName::parse_worker(&name).expect("member");
        for critic_role in [
            RoleId::SpecAuthor,
            RoleId::Reviewer,
            RoleId::VisualCritic,
            RoleId::Qa,
            RoleId::FormalVerifier,
        ] {
            prop_assert!(validate_role_separation(&member, &[RoleId::Builder], critic_role).is_err());
            prop_assert!(validate_role_separation(&member, &[critic_role], RoleId::Builder).is_err());
        }
        let mut own_spec = PddSpec::new(
            "self-approve".to_owned(),
            ProofTier::Standard,
            member.clone(),
            vec!["no self approval".to_owned()],
            vec!["tests/spec.rs".to_owned()],
        );
        let self_sign = own_spec.record_sign_off(InvariantSignOff {
            mode: SignOffMode::Autonomous,
            approver: member.as_str().to_owned(),
            approved_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        });
        prop_assert!(self_sign.is_err());
    }

    /// INV-05 (Locked Spec Diff Integrity):
    /// Any edit touching a locked file path MUST fail `verify_locked_spec_unchanged`.
    #[test]
    fn inv_05_locked_spec_diff_integrity(stem in "[a-z]{2,10}") {
        let locked_file = format!("tests/{stem}_acceptance.rs");
        let prod_file = format!("src/{stem}.rs");
        let patterns = vec!["tests/*acceptance*.rs".to_owned()];

        prop_assert!(verify_locked_spec_unchanged(&patterns, std::slice::from_ref(&prod_file)).is_ok());
        prop_assert!(verify_locked_spec_unchanged(&patterns, &[prod_file, locked_file]).is_err());
    }

    /// INV-06 (RBAC Ownership Physics):
    /// - Non-coordinator workers can NEVER set title or kill/switch unrelated workers.
    /// - Coordinator AND the spawning parent can kill or model-switch a waiting helper.
    /// - A worker can switch its own model even while working, but nobody else can switch a working worker.
    /// - Killed members can NEVER be killed again or model-switched.
    #[test]
    fn inv_06_rbac_ownership(a in arb_worker_name(), b in arb_worker_name()) {
        prop_assume!(a != b);
        let worker_a = MemberName::parse_worker(&a).expect("a");
        let worker_b = MemberName::parse_worker(&b).expect("b");
        let target_b = make_member(&b, RoleId::Builder, Some("coordinator"), vec!["main"]);

        prop_assert!(authorize_set_title(&worker_a).is_err());
        prop_assert!(authorize_set_title(&MemberName::coordinator()).is_ok());

        prop_assert!(authorize_kill(&worker_a, &target_b).is_err());
        prop_assert!(authorize_kill(&MemberName::coordinator(), &target_b).is_ok());

        let helper_of_a = make_member(&b, RoleId::Helper, Some(&a), vec!["main"]);
        prop_assert!(authorize_kill(&worker_a, &helper_of_a).is_ok());
        prop_assert!(authorize_model_switch(&worker_a, &helper_of_a).is_ok());
        prop_assert!(authorize_model_switch(&MemberName::coordinator(), &helper_of_a).is_ok());
        prop_assert!(authorize_model_switch(&worker_b, &helper_of_a).is_ok());

        prop_assert!(authorize_model_switch(&worker_a, &target_b).is_err());

        let mut working_b = helper_of_a.clone();
        working_b.state = MemberState::Working;
        prop_assert!(authorize_model_switch(&worker_b, &working_b).is_ok());
        prop_assert!(authorize_model_switch(&worker_a, &working_b).is_err());
        prop_assert!(authorize_model_switch(&MemberName::coordinator(), &working_b).is_err());

        let mut killed_b = helper_of_a;
        killed_b.state = MemberState::Killed;
        prop_assert!(authorize_kill(&MemberName::coordinator(), &killed_b).is_err());
        prop_assert!(authorize_model_switch(&MemberName::coordinator(), &killed_b).is_err());
        prop_assert!(authorize_model_switch(&worker_b, &killed_b).is_err());
    }

    /// INV-07 (Ratchet & Anti-Deferral Soundness):
    /// Bare suppressions in Greenfield mode ALWAYS produce a finding; explicit `reason =` waivers pass.
    #[test]
    fn inv_07_greenfield_ratchet_catches_bare_suppressions(lint_name in "[a-z_]{3,12}") {
        let bare = SourceFile {
            path: "src/lib.rs".to_owned(),
            content: format!("#[allow({lint_name})]\npub fn f() {{}}\n"),
        };
        let waived = SourceFile {
            path: "src/lib.rs".to_owned(),
            content: format!("#[allow({lint_name}, reason = \"justified\")]\npub fn f() {{}}\n"),
        };
        let bare_findings = scan_ratchet_and_deferrals(&[bare], RepoPosture::Greenfield, 0);
        let waived_findings = scan_ratchet_and_deferrals(&[waived], RepoPosture::Greenfield, 0);
        prop_assert!(bare_findings.iter().any(|f| f.kind == FindingKind::BareSuppression));
        prop_assert!(waived_findings.is_empty());
    }
}

#[test]
fn stall_detector_never_interrupts_active_worker_and_detects_unanswered_mention() {
    let mut coord = make_member("coordinator", RoleId::Coordinator, None, vec!["main"]);
    let mut builder = make_member(
        "builder",
        RoleId::Builder,
        Some("coordinator"),
        vec!["main"],
    );
    builder.state = MemberState::Working;

    let post = BoardPost::new(
        Seq(1),
        "2026-11-28T00:00:00Z".to_owned(),
        ChannelName::main(),
        MemberName::coordinator(),
        "@builder implement parser".to_owned(),
    );
    assert_eq!(
        diagnose_stall(
            &[coord.clone(), builder.clone()],
            std::slice::from_ref(&post)
        ),
        StallDiagnosis::HealthyActive
    );

    builder.state = MemberState::Waiting;
    coord.state = MemberState::Waiting;
    coord.last_read_seq = Seq(1);
    assert_eq!(
        diagnose_stall(&[coord, builder], &[post]),
        StallDiagnosis::UnansweredMention {
            target: MemberName::parse_worker("builder").expect("builder"),
            mention_seq: Seq(1),
            channel: ChannelName::main(),
            had_error: false,
        }
    );
}

#[test]
fn layer_boundary_checker_catches_impure_core_and_forbidden_edges() {
    let config = BoundaryConfig {
        layers: vec![
            LayerSpec {
                name: "core".to_owned(),
                paths: vec!["src/core/**".to_owned()],
                pure: true,
            },
            LayerSpec {
                name: "adapters".to_owned(),
                paths: vec!["src/adapters/**".to_owned()],
                pure: false,
            },
        ],
        allowed_edges: vec![["adapters".to_owned(), "core".to_owned()]],
        forbidden_edges: vec![["core".to_owned(), "adapters".to_owned()]],
        forbidden_core_imports: vec!["std::fs".to_owned()],
        ..BoundaryConfig::default()
    };
    let bad = SourceFile {
        path: "src/core/bad.rs".to_owned(),
        content: "use std::fs;\nuse crate::adapters::store;\n".to_owned(),
    };
    let findings = check_layer_boundaries(&config, &[bad]);
    assert!(
        findings
            .iter()
            .any(|f| f.kind == FindingKind::ImpureCoreImport)
    );
    assert!(
        findings
            .iter()
            .any(|f| f.kind == FindingKind::ForbiddenLayerEdge)
    );

    let mut cycle_edges = BTreeMap::new();
    cycle_edges.insert("a".to_owned(), BTreeSet::from(["b".to_owned()]));
    cycle_edges.insert("b".to_owned(), BTreeSet::from(["a".to_owned()]));
    assert!(swarm_runner::core::checks::find_layer_cycle(&cycle_edges).is_some());
}

#[test]
fn ratchet_and_deferral_scanner_avoids_string_literal_false_positives() {
    let clean = SourceFile {
        path: "src/parser.rs".to_owned(),
        content: "let doc = \"#[allow(dead_code)] and todo!(x)\";\n\
                  #[allow(\n    clippy::too_many_arguments,\n    reason = \"justified\"\n)]\nfn ok() {}\n"
            .to_owned(),
    };
    assert_eq!(
        scan_ratchet_and_deferrals(&[clean], RepoPosture::Greenfield, 0),
        Vec::new()
    );

    let dirty = SourceFile {
        path: "src/handler.rs".to_owned(),
        content: "// eslint-disable-next-line\nfn f() { todo!(\"later\"); }\n".to_owned(),
    };
    let findings = scan_ratchet_and_deferrals(&[dirty], RepoPosture::Greenfield, 0);
    assert!(
        findings
            .iter()
            .any(|f| f.kind == FindingKind::BareSuppression)
    );
    assert!(
        findings
            .iter()
            .any(|f| f.kind == FindingKind::SilentDeferral)
    );
}

#[test]
fn stall_detector_ignores_done_and_ack_posts_and_escalates_to_coordinator() {
    let mut coord = make_member("coordinator", RoleId::Coordinator, None, vec!["main"]);
    let mut builder = make_member(
        "builder",
        RoleId::Builder,
        Some("coordinator"),
        vec!["main"],
    );
    let mut reviewer = make_member(
        "reviewer",
        RoleId::Reviewer,
        Some("coordinator"),
        vec!["main"],
    );
    coord.state = MemberState::Waiting;
    builder.state = MemberState::Waiting;
    reviewer.state = MemberState::Waiting;
    coord.last_read_seq = Seq(1);
    builder.last_post_seq = Seq(1);
    reviewer.last_post_seq = Seq(2);

    let posts = vec![
        BoardPost::new(
            Seq(1),
            "2026-11-29T00:00:00Z".to_owned(),
            ChannelName::main(),
            MemberName::parse_worker("builder").expect("builder"),
            "@reviewer [done] ready for review".to_owned(),
        ),
        BoardPost::new(
            Seq(2),
            "2026-11-29T00:01:00Z".to_owned(),
            ChannelName::main(),
            MemberName::parse_worker("reviewer").expect("reviewer"),
            "@builder [done] approved, nothing else needed".to_owned(),
        ),
    ];

    assert_eq!(
        diagnose_stall(&[coord, builder, reviewer], &posts),
        StallDiagnosis::CoordinatorUnread {
            unread_seqs: vec![Seq(2)],
        }
    );

    // If all previously-added workers were killed and coordinator parked without `[done]`,
    // report GlobalIdle so the watchdog wakes coordinator to close the swarm cleanly.
    let mut coord_parked = make_member("coordinator", RoleId::Coordinator, None, vec!["main"]);
    coord_parked.state = MemberState::Waiting;
    let mut killed_worker = make_member(
        "builder",
        RoleId::Builder,
        Some("coordinator"),
        vec!["main"],
    );
    killed_worker.state = MemberState::Killed;
    assert_eq!(
        diagnose_stall(&[coord_parked, killed_worker], &posts),
        StallDiagnosis::GlobalIdle { head_seq: Seq(2) }
    );
}
