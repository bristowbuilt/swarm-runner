//! PDD Phase 1 executable specification for Ticket T1
//! (`campaign-t1-4-tier-advisor-triaged-escala`).
//!
//! Universal Laws & Proof Obligations:
//! - INV-ESC-1 (Code-Span & Fence Mention Suppression): Seeded property proofs over
//!   `parse_post_signals` proving `@mentions`, `@#channel`, `@all`, and `#seq` inside inline
//!   single/multi-backtick code spans and fenced code blocks (`` ``` `` / `~~~`) NEVER trigger
//!   mentions or seq refs, while prose outside code spans preserves all mentions, `Screenshot:`,
//!   `[done]`, `[stall]`, and `[quota]` identically.
//! - INV-ESC-2 (Pure Escalation State Machine & Coordinator Gate): Exhaustive + seeded property
//!   proofs over `src/core/escalation.rs` covering coordinator-only validation, user Decision Card
//!   presentation validation (0 or 2..=4 non-blank options), exact 5x5 monotonic state-transition
//!   truth table with terminal immutability, Advisor triage prompt formatting, and guaranteed
//!   `@coordinator ` resolution post formatting.
//! - INV-ESC-3 (Board MCP Coordinator-Only `escalate` Tool & `@owner` Wakeup): Non-coordinators
//!   calling `escalate` fail closed with guidance to tag `@coordinator`; Coordinator calling
//!   `escalate` succeeds, broadcasts `BrokerEvent::EscalationRequested`, and posts a concise board
//!   note with zero `@human`/`@owner` mentions; `POST /api/human/post` auto-prefixes
//!   `"@coordinator "` when zero real `@mentions` exist and preserves explicit `@mentions`.
//! - INV-ESC-4 (End-to-End Hub Advisor-First Triage, Silent Auto-Resolve, User Escalation &
//!   Fail-Safe): Full `SwarmHub` + `build_hub_router` + mock `TurnExecutor` verification of
//!   Path A (silent Advisor resolution, never alerts user), Path B (Advisor escalates to user
//!   Decision Card -> Kanban `needs_you` with badge `Decision` -> `/resolve` & `/dismiss`), and
//!   Path C (Advisor no-op or error auto-promotes `PendingAdvisor` -> `AwaitingUser` fail-safe).
//! - INV-ESC-5 (Zero Raw `@human`/`@owner` Alert Scraping): Raw `@human` or `@owner` board posts
//!   by workers or coordinator produce `0` `pending_escalations`, `0` `triaging_escalations`,
//!   `0` `needs_you` board cards, and `0` desktop notification triggers.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite assertions use expect/unwrap for direct failure diagnostics"
)]

use crate::isolated;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub_web::build_hub_router;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::provider::ProviderError;
use swarm_runner::core::desktop::{NotificationTracker, RepoStatusSnapshot};
use swarm_runner::core::escalation::{
    EscalationCategory, EscalationOption, EscalationStatus, SwarmEscalation,
    can_transition_escalation, format_advisor_triage_prompt, format_coordinator_resolution_post,
    validate_coordinator_escalation, validate_user_escalation_presentation,
};
use swarm_runner::core::mentions::parse_post_signals;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    ChannelName, CoreError, MemberName, MemberState, ProofTier, RoleId, Seq, WorkspaceMode,
};

// =========================================================================
// INV-ESC-1: Code-Span & Fence Mention Suppression
// =========================================================================

fn arb_handle() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_-]{2,11}".prop_filter("exclude reserved handle", |s| {
        s != "all" && s != "human" && s != "owner" && !s.starts_with("coordinator")
    })
}

fn arb_channel_slug() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_-]{2,12}".prop_filter("exclude main", |s| s != "main")
}

fn arb_optional_tag() -> impl Strategy<Value = Option<&'static str>> {
    prop_oneof![
        Just(None),
        Just(Some("[done]")),
        Just(Some("[stall]")),
        Just(Some("[quota]")),
    ]
}

fn arb_fence_info() -> impl Strategy<Value = &'static str> {
    prop_oneof![Just(""), Just("rust"), Just("js"), Just("markdown")]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(0x4553_4331_434F_4445),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_esc_1_proptest_code_spans_and_fences_suppress_mentions_and_preserve_prose(
        prose_member in arb_handle(),
        code_member in arb_handle(),
        prose_ch in arb_channel_slug(),
        code_ch in arb_channel_slug(),
        prose_seq in 1u64..=500,
        code_seq in 501u64..=1000,
        backtick_width in 1usize..=3,
        use_tilde_fence in any::<bool>(),
        fence_width in 3usize..=5,
        fence_info in arb_fence_info(),
        prose_tag in arb_optional_tag(),
        include_prose_all in any::<bool>(),
        include_screenshot in any::<bool>(),
    ) {
        prop_assume!(prose_member != code_member);
        prop_assume!(prose_ch != code_ch);

        let ticks = "`".repeat(backtick_width);
        let fence_ch = if use_tilde_fence { "~" } else { "`" };
        let fence = fence_ch.repeat(fence_width);
        let tag_prefix = prose_tag.map_or_else(String::new, |t| format!("{t} "));
        let all_tok = if include_prose_all { " @all" } else { "" };

        let mut post = format!(
            "@{prose_member} {tag_prefix}check @#{prose_ch} and #{prose_seq}{all_tok} \
             while ignoring {ticks}@{code_member} @#{code_ch} @all #{code_seq} @human @owner{ticks}.\n\
             {fence}{fence_info}\n\
             @{code_member} @#{code_ch} @all #{code_seq}\n\
             @human @owner\n\
             {fence}"
        );
        if include_screenshot {
            post.push_str("\nScreenshot: /tmp/esc-check.png | Decision card view");
        }

        let sig = parse_post_signals(&post);

        // Prose mentions & seq refs are preserved.
        prop_assert!(
            sig.member_mentions.iter().any(|m| m == &prose_member),
            "prose member '@{prose_member}' must be preserved in {sig:?}"
        );
        let expected_ch = ChannelName::parse(&prose_ch).expect("valid prose channel");
        prop_assert!(
            sig.channel_mentions.contains(&expected_ch),
            "prose channel '@#{prose_ch}' must be preserved in {sig:?}"
        );
        prop_assert!(
            sig.seq_refs.contains(&Seq(prose_seq)),
            "prose seq '#{prose_seq}' must be preserved in {sig:?}"
        );
        prop_assert_eq!(
            sig.mentions_all,
            include_prose_all,
            "@all inside code spans/fences must not set mentions_all; got {:?}",
            sig
        );

        // Code-span & fenced tokens NEVER trigger mentions or seq refs.
        prop_assert!(
            !sig.member_mentions.iter().any(|m| m == &code_member),
            "code/fenced member '@{code_member}' leaked into member_mentions: {sig:?}"
        );
        prop_assert!(
            !sig.member_mentions.iter().any(|m| m == "human" || m == "owner"),
            "code/fenced @human/@owner leaked into member_mentions: {sig:?}"
        );
        let forbidden_ch = ChannelName::parse(&code_ch).expect("valid code channel");
        prop_assert!(
            !sig.channel_mentions.contains(&forbidden_ch),
            "code/fenced channel '@#{code_ch}' leaked into channel_mentions: {sig:?}"
        );
        prop_assert!(
            !sig.seq_refs.contains(&Seq(code_seq)),
            "code/fenced seq '#{code_seq}' leaked into seq_refs: {sig:?}"
        );

        // Prose tags and screenshots remain intact.
        prop_assert_eq!(sig.is_done(), prose_tag == Some("[done]"));
        prop_assert_eq!(sig.is_stall(), prose_tag == Some("[stall]"));
        prop_assert_eq!(sig.is_quota(), prose_tag == Some("[quota]"));
        if include_screenshot {
            prop_assert_eq!(sig.screenshots.len(), 1);
            prop_assert_eq!(&sig.screenshots[0].path, "/tmp/esc-check.png");
            prop_assert_eq!(&sig.screenshots[0].caption, "Decision card view");
        } else {
            prop_assert!(sig.screenshots.is_empty());
        }
    }
}

#[test]
fn inv_esc_1_regression_backtick_human_and_fenced_owner_zero_mentions() {
    let inline_human = parse_post_signals("Updated label `'Reply to @human'` in template.");
    assert!(
        inline_human.member_mentions.is_empty(),
        "`'Reply to @human'` must produce 0 mentions, got {:?}",
        inline_human.member_mentions
    );

    let fenced_backtick =
        parse_post_signals("Example:\n```markdown\n@owner please check #77\n```\n");
    assert!(
        fenced_backtick.member_mentions.is_empty(),
        "fenced ``` @owner must produce 0 mentions, got {:?}",
        fenced_backtick.member_mentions
    );
    assert!(
        fenced_backtick.seq_refs.is_empty(),
        "fenced ``` #77 must produce 0 seq_refs, got {:?}",
        fenced_backtick.seq_refs
    );

    let fenced_tilde = parse_post_signals("Example:\n~~~\n@owner @human @all @#ops #88\n~~~\n");
    assert!(
        fenced_tilde.member_mentions.is_empty(),
        "tilde-fenced mentions must be empty, got {:?}",
        fenced_tilde.member_mentions
    );
    assert!(
        fenced_tilde.channel_mentions.is_empty(),
        "tilde-fenced channels must be empty, got {:?}",
        fenced_tilde.channel_mentions
    );
    assert!(!fenced_tilde.mentions_all);
    assert!(
        fenced_tilde.seq_refs.is_empty(),
        "tilde-fenced seq_refs must be empty, got {:?}",
        fenced_tilde.seq_refs
    );

    let double_tick = parse_post_signals(
        "Use ``nested ` tick with @human @owner @all @#dev #19`` then ping @coordinator on #5.",
    );
    assert_eq!(double_tick.member_mentions, vec!["coordinator"]);
    assert!(
        double_tick.channel_mentions.is_empty(),
        "double-backtick channel mentions must be empty, got {:?}",
        double_tick.channel_mentions
    );
    assert!(!double_tick.mentions_all);
    assert_eq!(double_tick.seq_refs, vec![Seq(5)]);

    let prose_done_with_code = parse_post_signals(
        "@coordinator [done] removed `@human` scraping; see #12\n\
         Screenshot: /tmp/clean.png | Calm banner",
    );
    assert_eq!(prose_done_with_code.member_mentions, vec!["coordinator"]);
    assert_eq!(prose_done_with_code.seq_refs, vec![Seq(12)]);
    assert!(prose_done_with_code.is_done());
    assert_eq!(prose_done_with_code.screenshots.len(), 1);
}

// =========================================================================
// INV-ESC-2: Pure Escalation State Machine & Coordinator Gate
// =========================================================================

fn arb_category() -> impl Strategy<Value = EscalationCategory> {
    prop_oneof![
        Just(EscalationCategory::ProductAmbiguity),
        Just(EscalationCategory::ExternalActionRequired),
        Just(EscalationCategory::UnrecoverableFailure),
        Just(EscalationCategory::InteractiveSignOff),
    ]
}

fn arb_status() -> impl Strategy<Value = EscalationStatus> {
    prop_oneof![
        Just(EscalationStatus::PendingAdvisor),
        Just(EscalationStatus::ResolvedByAdvisor),
        Just(EscalationStatus::AwaitingUser),
        Just(EscalationStatus::ResolvedByUser),
        Just(EscalationStatus::Dismissed),
    ]
}

fn arb_non_blank_text() -> impl Strategy<Value = String> {
    "[A-Za-z0-9][A-Za-z0-9 _.,:;!?/-]{1,48}"
}

fn arb_blank_text() -> impl Strategy<Value = String> {
    "[ \t\r\n]{0,8}"
}

fn sample_escalation(
    id: String,
    category: EscalationCategory,
    summary: String,
    details: Option<String>,
    status: EscalationStatus,
) -> SwarmEscalation {
    SwarmEscalation {
        id,
        run_id: "run-20261203-test".to_owned(),
        channel: "main".to_owned(),
        category,
        coordinator_summary: summary,
        coordinator_details: details,
        status,
        user_title: None,
        user_summary: None,
        options: Vec::new(),
        resolution: None,
        resolved_by: None,
        created_at_utc: "2026-12-03T00:00:00Z".to_owned(),
        updated_at_utc: "2026-12-03T00:00:00Z".to_owned(),
        design_check: None,
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        rng_seed: RngSeed::Fixed(0x4553_4332_4741_5445),
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_esc_2_proptest_validate_coordinator_escalation_gate(
        worker_raw in arb_handle(),
        category in arb_category(),
        valid_summary in arb_non_blank_text(),
        blank_summary in arb_blank_text(),
        details in prop::option::of("[A-Za-z0-9 _.-]{0,40}"),
    ) {
        let worker = MemberName::parse_worker(&worker_raw).expect("valid worker name");
        let coord = MemberName::coordinator();

        // 1. Every non-coordinator actor is ALWAYS rejected with CoreError::Unauthorized.
        let non_coord_res =
            validate_coordinator_escalation(&worker, category, &valid_summary, details.as_deref());
        prop_assert!(
            matches!(non_coord_res, Err(CoreError::Unauthorized(_))),
            "non-coordinator '{worker}' must fail with CoreError::Unauthorized, got {non_coord_res:?}"
        );

        // 2. Coordinator with blank/whitespace summary is rejected with CoreError::InvalidConfig.
        let blank_res =
            validate_coordinator_escalation(&coord, category, &blank_summary, details.as_deref());
        prop_assert!(
            matches!(blank_res, Err(CoreError::InvalidConfig(_))),
            "blank summary '{blank_summary:?}' must fail with CoreError::InvalidConfig, got {blank_res:?}"
        );

        // 3. Coordinator with non-empty summary succeeds for all 4 categories.
        let ok_res =
            validate_coordinator_escalation(&coord, category, &valid_summary, details.as_deref());
        prop_assert!(
            ok_res.is_ok(),
            "coordinator with valid summary must succeed for {category:?}, got {ok_res:?}"
        );
    }

    #[test]
    fn inv_esc_2_proptest_validate_user_escalation_presentation(
        title in arb_non_blank_text(),
        summary in arb_non_blank_text(),
        blank in arb_blank_text(),
        opt_labels in prop::collection::vec((arb_non_blank_text(), any::<bool>()), 0..=8),
        bad_idx in 0usize..4,
    ) {
        // 1. Blank title or blank summary always fails.
        prop_assert!(matches!(
            validate_user_escalation_presentation(&blank, &summary, &[]),
            Err(CoreError::InvalidConfig(_))
        ));
        prop_assert!(matches!(
            validate_user_escalation_presentation(&title, &blank, &[]),
            Err(CoreError::InvalidConfig(_))
        ));

        // 2. Option count rule: 0 or 2..=4 non-blank options pass; 1 or >=5 fail.
        let options: Vec<EscalationOption> = opt_labels
            .iter()
            .map(|(label, recommended)| EscalationOption {
                label: label.clone(),
                recommended: *recommended,
            })
            .collect();
        let res = validate_user_escalation_presentation(&title, &summary, &options);
        if options.is_empty() || (2..=4).contains(&options.len()) {
            prop_assert!(
                res.is_ok(),
                "expected Ok for {} valid options, got {res:?}",
                options.len()
            );
        } else {
            prop_assert!(
                matches!(res, Err(CoreError::InvalidConfig(_))),
                "expected Err(InvalidConfig) for {} options, got {res:?}",
                options.len()
            );
        }

        // 3. Any blank option label inside a 2..=4 option list fails.
        if (2..=4).contains(&options.len()) {
            let mut corrupted = options.clone();
            let target = bad_idx % corrupted.len();
            corrupted[target].label.clone_from(&blank);
            prop_assert!(
                matches!(
                    validate_user_escalation_presentation(&title, &summary, &corrupted),
                    Err(CoreError::InvalidConfig(_))
                ),
                "blank option label at index {target} must be rejected"
            );
        }
    }

    #[test]
    fn inv_esc_2_proptest_triage_prompt_and_resolution_post_formatting(
        esc_id in "esc-[a-z0-9]{4,12}",
        run_title in arb_non_blank_text(),
        category in arb_category(),
        summary in arb_non_blank_text(),
        details in prop::option::of(arb_non_blank_text()),
        resolution in arb_non_blank_text(),
        resolved_by in prop_oneof![Just("advisor".to_owned()), Just("owner".to_owned()), arb_non_blank_text()],
        status in arb_status(),
    ) {
        let esc = sample_escalation(esc_id.clone(), category, summary.clone(), details.clone(), status);

        let prompt = format_advisor_triage_prompt(&esc, &run_title);
        prop_assert!(
            prompt.contains(&run_title),
            "triage prompt must include run_title '{run_title}', got: {prompt}"
        );
        prop_assert!(
            prompt.contains(&esc_id),
            "triage prompt must include escalation id '{esc_id}', got: {prompt}"
        );
        prop_assert!(
            prompt.contains(&summary),
            "triage prompt must include coordinator summary '{summary}', got: {prompt}"
        );
        let cat_snake = serde_json::to_value(category)
            .expect("serialize category")
            .as_str()
            .expect("category string")
            .to_owned();
        let cat_spaced = cat_snake.replace('_', " ");
        let prompt_lower = prompt.to_ascii_lowercase();
        prop_assert!(
            prompt_lower.contains(&cat_snake) || prompt_lower.contains(&cat_spaced),
            "triage prompt must include category '{cat_snake}' (or '{cat_spaced}'), got: {prompt}"
        );
        if let Some(ref d) = details {
            prop_assert!(
                prompt.contains(d.trim()),
                "triage prompt must include coordinator details '{d}', got: {prompt}"
            );
        }

        let post = format_coordinator_resolution_post(&esc, &resolution, &resolved_by);
        prop_assert!(
            post.starts_with("@coordinator "),
            "resolution post MUST start with '@coordinator ', got: {post:?}"
        );
        prop_assert!(
            post.contains(resolution.trim()),
            "resolution post must contain resolution text '{resolution}', got: {post:?}"
        );
        let parsed = parse_post_signals(&post);
        prop_assert!(
            parsed.member_mentions.iter().any(|m| m == "coordinator"),
            "resolution post must parse a live @coordinator mention: {parsed:?}"
        );
    }
}

#[test]
fn inv_esc_2_exhaustive_5x5_state_transitions_and_serde_contract() {
    use EscalationStatus::{
        AwaitingUser, Dismissed, PendingAdvisor, ResolvedByAdvisor, ResolvedByUser,
    };

    let all = [
        PendingAdvisor,
        ResolvedByAdvisor,
        AwaitingUser,
        ResolvedByUser,
        Dismissed,
    ];
    let terminals = [ResolvedByAdvisor, ResolvedByUser, Dismissed];

    for from in all {
        for to in all {
            let expected = matches!(
                (from, to),
                (PendingAdvisor, ResolvedByAdvisor | AwaitingUser | Dismissed)
                    | (AwaitingUser, ResolvedByUser | Dismissed)
            );
            let actual = can_transition_escalation(from, to);
            assert_eq!(
                actual, expected,
                "transition {from:?} -> {to:?} expected {expected}, got {actual}"
            );
            // Irreflexivity: self-transitions are always illegal.
            if from == to {
                assert!(!actual, "self-transition {from:?} -> {to:?} must be false");
            }
            // Strict monotonicity / asymmetry: no bidirectional transitions.
            if actual {
                assert!(
                    !can_transition_escalation(to, from),
                    "reverse transition {to:?} -> {from:?} must be false"
                );
            }
        }
    }

    // Terminal immutability: 0 outgoing edges from terminal states.
    for term in terminals {
        assert!(
            all.iter().all(|&to| !can_transition_escalation(term, to)),
            "terminal state {term:?} must have 0 outgoing transitions"
        );
    }

    // Exact snake_case serde representation.
    for (cat, expected_json) in [
        (
            EscalationCategory::ProductAmbiguity,
            "\"product_ambiguity\"",
        ),
        (
            EscalationCategory::ExternalActionRequired,
            "\"external_action_required\"",
        ),
        (
            EscalationCategory::UnrecoverableFailure,
            "\"unrecoverable_failure\"",
        ),
        (
            EscalationCategory::InteractiveSignOff,
            "\"interactive_sign_off\"",
        ),
    ] {
        let encoded = serde_json::to_string(&cat).expect("encode category");
        assert_eq!(encoded, expected_json);
        let decoded: EscalationCategory = serde_json::from_str(&encoded).expect("decode category");
        assert_eq!(decoded, cat);
    }
    for (st, expected_json) in [
        (PendingAdvisor, "\"pending_advisor\""),
        (ResolvedByAdvisor, "\"resolved_by_advisor\""),
        (AwaitingUser, "\"awaiting_user\""),
        (ResolvedByUser, "\"resolved_by_user\""),
        (Dismissed, "\"dismissed\""),
    ] {
        let encoded = serde_json::to_string(&st).expect("encode status");
        assert_eq!(encoded, expected_json);
        let decoded: EscalationStatus = serde_json::from_str(&encoded).expect("decode status");
        assert_eq!(decoded, st);
    }
}

// =========================================================================
// Shared MCP & E2E Hub Test Helpers
// =========================================================================

async fn mcp_call(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    tool_name: &str,
    arguments: Value,
) -> Value {
    let resp = client
        .post(url)
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        }))
        .send()
        .await
        .expect("MCP HTTP call");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    resp.json::<Value>().await.expect("valid MCP JSON")
}

async fn mcp_tools_list(client: &reqwest::Client, url: &str, token: &str) -> Vec<String> {
    let resp = client
        .post(url)
        .bearer_auth(token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .expect("MCP tools/list");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: Value = resp.json().await.expect("tools/list json");
    body["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|t| t["name"].as_str().map(ToOwned::to_owned))
        .collect()
}

fn init_temp_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd-esc@test.local"][..],
        &["config", "user.name", "PDD Esc Test"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git init");
        assert!(status.success());
    }
    fs::write(dir.join("README.md"), "# escalation hierarchy test repo\n").expect("write readme");
    for args in [&["add", "."][..], &["commit", "-q", "-m", "initial"][..]] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git commit");
        assert!(status.success());
    }
}

async fn wait_until<F, Fut>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for expected escalation state"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// =========================================================================
// INV-ESC-3: Board MCP Coordinator-Only `escalate` Tool & `@owner` Wakeup
// =========================================================================

#[tokio::test]
async fn inv_esc_3_mcp_escalate_coordinator_gate_and_owner_wakeup() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    init_temp_git_repo(&repo_dir);

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir, run_dir, ModelsConfig::default())
            .expect("open broker");
    // The builder here works in the repo root, which a git repo allows only with owner consent.
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mcp_url = format!("http://{addr}/mcp");
    let human_post_url = format!("http://{addr}/api/human/post");
    let client = reqwest::Client::new();

    // 1. tools/list advertises `escalate`.
    let tools = mcp_tools_list(&client, &mcp_url, &coord_token).await;
    assert!(
        tools.iter().any(|t| t == "escalate"),
        "board MCP tools/list must expose 'escalate', got {tools:?}"
    );

    // 2. Spawn a non-coordinator worker and verify it CANNOT call `escalate`.
    let add_worker = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "swarm",
        json!({
            "action": "add",
            "name": "builder-1",
            "role": "builder",
            "brief": "Implement feature"
        }),
    )
    .await;
    assert_eq!(add_worker["result"]["isError"], false);
    let worker_token = member_token(&broker, "builder-1");

    let mut ev_rx = broker.subscribe_events();
    let worker_esc = mcp_call(
        &client,
        &mcp_url,
        &worker_token,
        "escalate",
        json!({
            "category": "product_ambiguity",
            "summary": "Worker trying to escalate directly",
            "channel": "main"
        }),
    )
    .await;
    assert_eq!(
        worker_esc["result"]["isError"], true,
        "non-coordinator calling escalate must fail closed, got {worker_esc}"
    );
    let err_text = worker_esc
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        err_text.to_ascii_lowercase().contains("@coordinator"),
        "non-coordinator escalate error must direct worker to tag @coordinator, got '{err_text}'"
    );
    while let Ok(ev) = ev_rx.try_recv() {
        assert!(
            !format!("{ev:?}").contains("EscalationRequested"),
            "rejected non-coordinator escalate must NOT emit EscalationRequested: {ev:?}"
        );
    }

    // 3. Coordinator calling `escalate` with blank summary fails closed.
    let blank_esc = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "escalate",
        json!({
            "category": "product_ambiguity",
            "summary": "   \t  ",
            "channel": "main"
        }),
    )
    .await;
    assert_eq!(
        blank_esc["result"]["isError"], true,
        "coordinator escalate with blank summary must fail closed, got {blank_esc}"
    );

    // 4. Coordinator calling `escalate` with valid inputs succeeds, emits EscalationRequested,
    //    and posts a concise board note WITHOUT @human or @owner.
    let summary_text = "Should OAuth refresh tokens rotate on every use?";
    let coord_esc = mcp_call(
        &client,
        &mcp_url,
        &coord_token,
        "escalate",
        json!({
            "category": "product_ambiguity",
            "summary": summary_text,
            "details": "Option A rotates immediately; Option B keeps a 5m grace window.",
            "channel": "main"
        }),
    )
    .await;
    assert_eq!(
        coord_esc["result"]["isError"], false,
        "coordinator calling escalate must succeed, got {coord_esc}"
    );

    let mut saw_escalation_event = false;
    while let Ok(ev) = ev_rx.try_recv() {
        let dbg = format!("{ev:?}");
        if dbg.contains("EscalationRequested") && dbg.contains(summary_text) {
            saw_escalation_event = true;
        }
    }
    assert!(
        saw_escalation_event,
        "coordinator escalate must broadcast BrokerEvent::EscalationRequested containing summary"
    );

    let posts = broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 100)
        .expect("read_board");
    let esc_post = posts
        .iter()
        .find(|p| p.sender.is_coordinator() && p.text.contains(summary_text))
        .expect("coordinator escalate must post a concise board note referencing the escalation");
    assert!(
        !esc_post.text.contains("@human") && !esc_post.text.contains("@owner"),
        "coordinator escalate board note must NOT contain @human or @owner, got '{}'",
        esc_post.text
    );
    assert!(
        !esc_post
            .signals
            .member_mentions
            .iter()
            .any(|m| m == "human" || m == "owner"),
        "coordinator escalate board note must NOT trigger human/owner mentions: {:?}",
        esc_post.signals
    );

    // 5. POST /api/human/post with zero @mentions auto-prefixes "@coordinator ".
    let resp_no_mention = client
        .post(&human_post_url)
        .json(&json!({ "text": "Use 300s TTL for session cache" }))
        .send()
        .await
        .expect("POST /api/human/post without mention");
    assert_eq!(resp_no_mention.status(), reqwest::StatusCode::OK);
    let post_no_mention: Value = resp_no_mention.json().await.expect("human post json");
    let posted_text = post_no_mention["text"].as_str().expect("post text");
    assert!(
        posted_text.starts_with("@coordinator ")
            && posted_text.contains("Use 300s TTL for session cache"),
        "human post without @mentions must auto-prefix '@coordinator ', got '{posted_text}'"
    );
    let mentions_no_mention = post_no_mention["signals"]["member_mentions"]
        .as_array()
        .expect("member_mentions");
    assert!(
        mentions_no_mention
            .iter()
            .any(|m| m.as_str() == Some("coordinator")),
        "auto-prefixed human post must mention coordinator: {post_no_mention}"
    );

    // 6. POST /api/human/post already containing an @mention is preserved verbatim.
    let resp_with_mention = client
        .post(&human_post_url)
        .json(&json!({ "text": "@builder-1 Keep strict mode enabled" }))
        .send()
        .await
        .expect("POST /api/human/post with mention");
    assert_eq!(resp_with_mention.status(), reqwest::StatusCode::OK);
    let post_with_mention: Value = resp_with_mention.json().await.expect("human post json");
    assert_eq!(
        post_with_mention["text"].as_str(),
        Some("@builder-1 Keep strict mode enabled"),
        "human post with explicit @mention must be preserved verbatim"
    );

    // 7. POST /api/human/post where @human only appears inside inline backticks has zero
    //    real mentions (INV-ESC-1) and therefore still auto-prefixes "@coordinator ".
    let resp_code_only = client
        .post(&human_post_url)
        .json(&json!({ "text": "Remove literal `@human` wording from UI" }))
        .send()
        .await
        .expect("POST /api/human/post with code-only mention");
    assert_eq!(resp_code_only.status(), reqwest::StatusCode::OK);
    let post_code_only: Value = resp_code_only.json().await.expect("human post json");
    let code_only_text = post_code_only["text"].as_str().expect("post text");
    assert!(
        code_only_text.starts_with("@coordinator "),
        "human post with only code-span @mention must auto-prefix '@coordinator ', got '{code_only_text}'"
    );

    server.abort();
}

// =========================================================================
// Shared E2E Hub Harness with Scripted Advisor Triage Executor
// =========================================================================

#[derive(Debug, Clone)]
enum AdvisorBehavior {
    HoldThenResolve {
        resolution: String,
    },
    EscalateToUser {
        title: String,
        summary: String,
        options: Vec<EscalationOption>,
    },
    FinishWithoutTool,
    FailWithError,
}

#[derive(Debug)]
struct ScriptedEscalationExecutor {
    behavior: Mutex<AdvisorBehavior>,
    advisor_turns_started: Arc<AtomicUsize>,
    advisor_gate_tx: Mutex<watch::Sender<bool>>,
    advisor_tool_results: Mutex<Vec<Value>>,
    advisor_prompts: Mutex<Vec<String>>,
    advisor_read_only_ok: Mutex<bool>,
}

impl Default for ScriptedEscalationExecutor {
    fn default() -> Self {
        let (tx, _rx) = watch::channel(true);
        Self {
            behavior: Mutex::new(AdvisorBehavior::FinishWithoutTool),
            advisor_turns_started: Arc::new(AtomicUsize::new(0)),
            advisor_gate_tx: Mutex::new(tx),
            advisor_tool_results: Mutex::new(Vec::new()),
            advisor_prompts: Mutex::new(Vec::new()),
            advisor_read_only_ok: Mutex::new(true),
        }
    }
}

impl ScriptedEscalationExecutor {
    fn set_behavior(&self, behavior: AdvisorBehavior) {
        *self.behavior.lock().expect("lock behavior") = behavior;
    }

    fn advisor_turns_started(&self) -> usize {
        self.advisor_turns_started.load(Ordering::SeqCst)
    }

    fn hold_advisor(&self) {
        let (tx, _rx) = watch::channel(false);
        *self.advisor_gate_tx.lock().expect("lock gate") = tx;
    }

    fn release_advisor(&self) {
        let _ = self.advisor_gate_tx.lock().expect("lock gate").send(true);
    }

    fn take_tool_results(&self) -> Vec<Value> {
        std::mem::take(&mut *self.advisor_tool_results.lock().expect("lock results"))
    }

    fn take_prompts(&self) -> Vec<String> {
        std::mem::take(&mut *self.advisor_prompts.lock().expect("lock prompts"))
    }

    fn all_advisor_turns_read_only(&self) -> bool {
        *self.advisor_read_only_ok.lock().expect("lock ro")
    }
}

async fn find_pending_advisor_escalation_id(
    client: &reqwest::Client,
    mcp_url: &str,
) -> Option<String> {
    let (base_url, repo_id) = mcp_url.split_once("/advisor-mcp/")?;
    let state_url = format!("{base_url}/api/repos/{repo_id}/state");
    let snap: Value = client
        .get(&state_url)
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    snap["escalations"]
        .as_array()?
        .iter()
        .find(|e| e["status"].as_str() == Some("pending_advisor"))
        .and_then(|e| e["id"].as_str())
        .map(ToOwned::to_owned)
}

impl TurnExecutor for ScriptedEscalationExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let is_advisor = req.member.as_str() == "advisor" || req.mcp_url.contains("/advisor-mcp/");
        if !is_advisor {
            return Box::pin(async move {
                Ok(TurnOutcome {
                    session_id: Some(format!("sess-{}", req.member)),
                    final_text: "end_turn".to_owned(),
                    quota_exhausted: false,
                })
            });
        }

        if !req.read_only {
            *self.advisor_read_only_ok.lock().expect("lock ro") = false;
        }
        self.advisor_prompts
            .lock()
            .expect("lock prompts")
            .push(req.user_message.clone());

        let behavior = self.behavior.lock().expect("lock behavior").clone();
        let mut gate_rx = self.advisor_gate_tx.lock().expect("lock gate").subscribe();
        let started = Arc::clone(&self.advisor_turns_started);

        Box::pin(async move {
            started.fetch_add(1, Ordering::SeqCst);
            while !*gate_rx.borrow() {
                if gate_rx.changed().await.is_err() {
                    break;
                }
            }

            let client = reqwest::Client::new();
            match behavior {
                AdvisorBehavior::HoldThenResolve { resolution } => {
                    let esc_id = find_pending_advisor_escalation_id(&client, &req.mcp_url)
                        .await
                        .expect("pending_advisor escalation must exist in repo state");
                    assert!(
                        req.user_message.contains(&esc_id),
                        "advisor triage prompt must contain escalation id '{esc_id}', got: {}",
                        req.user_message
                    );
                    let res = mcp_call(
                        &client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "resolve_escalation",
                        json!({
                            "escalation_id": esc_id,
                            "resolution": resolution,
                        }),
                    )
                    .await;
                    self.advisor_tool_results
                        .lock()
                        .expect("lock results")
                        .push(res);
                    Ok(TurnOutcome {
                        session_id: Some("adv-triage-resolve".to_owned()),
                        final_text: "Resolved escalation directly for coordinator.".to_owned(),
                        quota_exhausted: false,
                    })
                }
                AdvisorBehavior::EscalateToUser {
                    title,
                    summary,
                    options,
                } => {
                    let esc_id = find_pending_advisor_escalation_id(&client, &req.mcp_url)
                        .await
                        .expect("pending_advisor escalation must exist in repo state");
                    assert!(
                        req.user_message.contains(&esc_id),
                        "advisor triage prompt must contain escalation id '{esc_id}', got: {}",
                        req.user_message
                    );
                    let res = mcp_call(
                        &client,
                        &req.mcp_url,
                        &req.mcp_token,
                        "escalate_to_user",
                        json!({
                            "escalation_id": esc_id,
                            "title": title,
                            "summary": summary,
                            "options": options,
                        }),
                    )
                    .await;
                    self.advisor_tool_results
                        .lock()
                        .expect("lock results")
                        .push(res);
                    Ok(TurnOutcome {
                        session_id: Some("adv-triage-user".to_owned()),
                        final_text: "Escalated curated decision card to user.".to_owned(),
                        quota_exhausted: false,
                    })
                }
                AdvisorBehavior::FinishWithoutTool => Ok(TurnOutcome {
                    session_id: Some("adv-triage-noop".to_owned()),
                    final_text: "Finished without calling any triage tool.".to_owned(),
                    quota_exhausted: false,
                }),
                AdvisorBehavior::FailWithError => Err(ProviderError::Transport {
                    member: "advisor".to_owned(),
                    reason: "simulated advisor triage crash".to_owned(),
                }),
            }
        })
    }
}

struct EscHubHarness {
    _tmp: TempDir,
    repo_dir: PathBuf,
    hub: Arc<SwarmHub<ScriptedEscalationExecutor>>,
    executor: Arc<ScriptedEscalationExecutor>,
    base_url: String,
    client: reqwest::Client,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for EscHubHarness {
    fn drop(&mut self) {
        self.executor.release_advisor();
        self.server.abort();
    }
}

impl EscHubHarness {
    async fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let hub_home = tmp.path().join("hub-home");
        let repo_dir = tmp.path().join("repo-esc");
        fs::create_dir_all(&repo_dir).expect("mkdir repo_dir");
        init_temp_git_repo(&repo_dir);

        let executor = Arc::new(ScriptedEscalationExecutor::default());
        let hub = Arc::new(
            SwarmHub::open(crate::with_saved_models(hub_home), Arc::clone(&executor))
                .expect("open SwarmHub"),
        );
        let app = build_hub_router(Arc::clone(&hub));
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind loopback");
        let bound = listener.local_addr().expect("local addr");
        let base_url = format!("http://{bound}");
        hub.set_base_url(base_url.clone());

        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            _tmp: tmp,
            repo_dir,
            hub,
            executor,
            base_url,
            client: reqwest::Client::new(),
            server,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    async fn register_and_launch(&self, title: &str) -> (String, String, String) {
        let resp = self
            .client
            .post(self.url("/api/repos"))
            .json(&json!({ "path": self.repo_dir }))
            .send()
            .await
            .expect("POST /api/repos");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let repo_val: Value = resp.json().await.expect("repo json");
        let repo_id = repo_val["id"].as_str().expect("repo id").to_owned();

        let brief = self
            .hub
            .create_brief_proposal(
                &repo_id,
                title,
                "Verify 4-tier Advisor-triaged escalation hierarchy",
                &[],
                ProofTier::Standard,
            )
            .expect("create brief");
        let rec = self
            .hub
            .launch_brief(&repo_id, &brief.id, None, None, None)
            .expect("launch_brief");

        wait_until(Duration::from_secs(5), || async {
            let Some(active) = self.hub.active_swarm(&repo_id) else {
                return false;
            };
            active
                .broker
                .list_members()
                .unwrap_or_default()
                .iter()
                .any(|m| m.name.is_coordinator() && m.state == MemberState::Waiting)
        })
        .await;

        let active = self.hub.active_swarm(&repo_id).expect("active swarm");
        let coord_token = active
            .broker
            .list_members_with_tokens()
            .expect("list_members_with_tokens")
            .into_iter()
            .find(|(m, _)| m.name.is_coordinator())
            .map(|(_, tok)| tok)
            .expect("coordinator bearer token");

        (repo_id, rec.run_id, coord_token)
    }

    async fn coordinator_escalate(
        &self,
        repo_id: &str,
        run_id: &str,
        coord_token: &str,
        category: &str,
        summary: &str,
        details: Option<&str>,
    ) -> Value {
        let mcp_url = self.url(&format!("/runs/{repo_id}/{run_id}/mcp"));
        let mut args = json!({
            "category": category,
            "summary": summary,
            "channel": "main",
        });
        if let Some(d) = details {
            args["details"] = json!(d);
        }
        mcp_call(&self.client, &mcp_url, coord_token, "escalate", args).await
    }

    async fn fetch_repo_attention(&self, repo_id: &str) -> Value {
        let resp = self
            .client
            .get(self.url("/api/repos"))
            .send()
            .await
            .expect("GET /api/repos");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: Value = resp.json().await.expect("/api/repos json");
        body["repos"]
            .as_array()
            .expect("repos array")
            .iter()
            .find(|r| r["id"].as_str() == Some(repo_id))
            .expect("registered repo entry")["attention"]
            .clone()
    }

    async fn fetch_repo_state(&self, repo_id: &str) -> Value {
        let resp = self
            .client
            .get(self.url(&format!("/api/repos/{repo_id}/state")))
            .send()
            .await
            .expect("GET /api/repos/{id}/state");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        resp.json().await.expect("repo state json")
    }

    async fn fetch_board_cards(&self) -> Vec<Value> {
        let resp = self
            .client
            .get(self.url("/api/board"))
            .send()
            .await
            .expect("GET /api/board");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: Value = resp.json().await.expect("/api/board json");
        body["cards"].as_array().expect("cards array").clone()
    }

    async fn needs_you_cards_for(&self, repo_id: &str) -> Vec<Value> {
        self.fetch_board_cards()
            .await
            .into_iter()
            .filter(|c| {
                c["repo_id"].as_str() == Some(repo_id) && c["column"].as_str() == Some("needs_you")
            })
            .collect()
    }
}

// =========================================================================
// INV-ESC-4: E2E Advisor-First Triage, Silent Auto-Resolve, User Escalation & Fail-Safe
// =========================================================================

#[tokio::test]
async fn inv_esc_4_path_a_silent_advisor_auto_resolve_never_alerts_user() {
    if !isolated::rerun(
        "pdd_escalation_hierarchy::inv_esc_4_path_a_silent_advisor_auto_resolve_never_alerts_user",
    ) {
        return;
    }
    let h = EscHubHarness::start().await;
    let (repo_id, run_id, coord_token) = h.register_and_launch("Silent Advisor Resolution").await;

    let resolution_text = "Use JWT RS256 per repo architecture conventions.";
    h.executor.set_behavior(AdvisorBehavior::HoldThenResolve {
        resolution: resolution_text.to_owned(),
    });
    h.executor.hold_advisor();

    let turns_before = h.executor.advisor_turns_started();
    let esc_res = h
        .coordinator_escalate(
            &repo_id,
            &run_id,
            &coord_token,
            "product_ambiguity",
            "Should auth use JWT or server sessions?",
            Some("Need confirmation from repo architecture conventions."),
        )
        .await;
    assert_eq!(
        esc_res["result"]["isError"], false,
        "coordinator escalate must succeed, got {esc_res}"
    );

    // Wait for Hub to persist PendingAdvisor and start the Advisor triage turn.
    wait_until(Duration::from_secs(5), || async {
        h.executor.advisor_turns_started() > turns_before
    })
    .await;

    // While Advisor is triaging (PendingAdvisor): triaging_escalations == 1,
    // pending_escalations == 0, and user has 0 needs_you cards.
    let att_triaging = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(
        att_triaging["triaging_escalations"].as_u64(),
        Some(1),
        "PendingAdvisor escalation must report triaging_escalations == 1, got {att_triaging}"
    );
    assert_eq!(
        att_triaging["pending_escalations"].as_u64(),
        Some(0),
        "PendingAdvisor escalation must report pending_escalations == 0, got {att_triaging}"
    );
    assert!(
        h.needs_you_cards_for(&repo_id).await.is_empty(),
        "PendingAdvisor triage must produce 0 needs_you board cards"
    );

    // MCP boundary validation while PendingAdvisor: `escalate_to_user` with 1 option or a
    // blank title MUST fail closed (`isError == true`) and leave status `pending_advisor`.
    let pending_state = h.fetch_repo_state(&repo_id).await;
    let esc_id = pending_state["escalations"]
        .as_array()
        .expect("escalations array while triaging")
        .iter()
        .find(|e| e["status"] == "pending_advisor")
        .and_then(|e| e["id"].as_str())
        .expect("pending_advisor escalation id")
        .to_owned();
    let advisor_mcp_url = h.url(&format!("/advisor-mcp/{repo_id}"));
    let advisor_token = h.hub.advisor_token(&repo_id).expect("advisor bearer token");

    let one_opt_err = mcp_call(
        &h.client,
        &advisor_mcp_url,
        &advisor_token,
        "escalate_to_user",
        json!({
            "escalation_id": esc_id,
            "title": "Only One Option",
            "summary": "Should be rejected by validate_user_escalation_presentation.",
            "options": [{ "label": "Single option", "recommended": true }],
        }),
    )
    .await;
    assert_eq!(
        one_opt_err["result"]["isError"], true,
        "escalate_to_user with exactly 1 option must fail closed, got {one_opt_err}"
    );
    let blank_title_err = mcp_call(
        &h.client,
        &advisor_mcp_url,
        &advisor_token,
        "escalate_to_user",
        json!({
            "escalation_id": esc_id,
            "title": "   \t  ",
            "summary": "Blank title must be rejected.",
            "options": [
                { "label": "Option A", "recommended": true },
                { "label": "Option B", "recommended": false },
            ],
        }),
    )
    .await;
    assert_eq!(
        blank_title_err["result"]["isError"], true,
        "escalate_to_user with blank title must fail closed, got {blank_title_err}"
    );
    let still_pending = h.fetch_repo_state(&repo_id).await;
    let still_pending_status = still_pending["escalations"]
        .as_array()
        .and_then(|arr| arr.iter().find(|e| e["id"].as_str() == Some(&esc_id)))
        .and_then(|e| e["status"].as_str());
    assert_eq!(
        still_pending_status,
        Some("pending_advisor"),
        "rejected escalate_to_user calls must leave escalation in pending_advisor"
    );

    // Release Advisor so it calls `resolve_escalation`.
    h.executor.release_advisor();

    wait_until(Duration::from_secs(5), || async {
        let state = h.fetch_repo_state(&repo_id).await;
        state["escalations"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["status"] == "resolved_by_advisor"))
    })
    .await;

    let tool_results = h.executor.take_tool_results();
    assert!(
        !tool_results.is_empty() && tool_results.iter().all(|r| r["result"]["isError"] == false),
        "Advisor resolve_escalation MCP call must succeed: {tool_results:?}"
    );
    assert!(
        h.executor.all_advisor_turns_read_only(),
        "Advisor triage turns must always execute read_only=true"
    );

    // Post-resolution: triaging == 0, pending == 0, user NEVER alerted.
    let att_after = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(att_after["triaging_escalations"].as_u64(), Some(0));
    assert_eq!(att_after["pending_escalations"].as_u64(), Some(0));
    assert!(
        h.needs_you_cards_for(&repo_id).await.is_empty(),
        "Advisor-resolved escalation must keep needs_you count == 0"
    );

    // Coordinator receives `@coordinator ...` resolution post on swarm channel.
    let active = h.hub.active_swarm(&repo_id).expect("active swarm");
    let posts = active
        .broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 100)
        .expect("read_board");
    assert!(
        posts
            .iter()
            .any(|p| p.text.starts_with("@coordinator ") && p.text.contains(resolution_text)),
        "resolve_escalation must post '@coordinator ...' containing resolution text; posts={posts:?}"
    );
    let coord_posts_after = posts
        .iter()
        .filter(|p| p.text.starts_with("@coordinator "))
        .count();

    // Terminal state-machine guard at Advisor MCP boundary: a second `resolve_escalation` OR
    // `escalate_to_user` on the already-resolved escalation MUST return `isError == true`,
    // keep status `resolved_by_advisor`, and emit zero duplicate `@coordinator ` posts.
    let dup_advisor_resolve = mcp_call(
        &h.client,
        &advisor_mcp_url,
        &advisor_token,
        "resolve_escalation",
        json!({
            "escalation_id": esc_id,
            "resolution": "Duplicate advisor resolution attempt",
        }),
    )
    .await;
    assert_eq!(
        dup_advisor_resolve["result"]["isError"], true,
        "duplicate resolve_escalation on resolved_by_advisor must fail closed, got {dup_advisor_resolve}"
    );
    let post_resolve_escalate = mcp_call(
        &h.client,
        &advisor_mcp_url,
        &advisor_token,
        "escalate_to_user",
        json!({
            "escalation_id": esc_id,
            "title": "Late Escalation",
            "summary": "Cannot escalate an already-resolved escalation.",
            "options": [
                { "label": "A", "recommended": true },
                { "label": "B", "recommended": false },
            ],
        }),
    )
    .await;
    assert_eq!(
        post_resolve_escalate["result"]["isError"], true,
        "escalate_to_user on resolved_by_advisor must fail closed, got {post_resolve_escalate}"
    );
    let final_state = h.fetch_repo_state(&repo_id).await;
    let final_status = final_state["escalations"]
        .as_array()
        .and_then(|arr| arr.iter().find(|e| e["id"].as_str() == Some(&esc_id)))
        .and_then(|e| e["status"].as_str());
    assert_eq!(final_status, Some("resolved_by_advisor"));
    let coord_posts_final = active
        .broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 100)
        .expect("read_board")
        .iter()
        .filter(|p| p.text.starts_with("@coordinator "))
        .count();
    assert_eq!(
        coord_posts_final, coord_posts_after,
        "rejected MCP transitions must not emit duplicate '@coordinator ' posts"
    );
}

#[tokio::test]
async fn inv_esc_4_path_b_advisor_escalates_to_user_decision_card_resolve_and_dismiss() {
    if !isolated::rerun(
        "pdd_escalation_hierarchy::inv_esc_4_path_b_advisor_escalates_to_user_decision_card_resolve_and_dismiss",
    ) {
        return;
    }
    let h = EscHubHarness::start().await;
    let (repo_id, run_id, coord_token) = h.register_and_launch("User Decision Escalation").await;

    // 1. Advisor escalates to user with plain-English title, summary, and 2 options.
    let user_title = "Stripe Webhook Secret Needed";
    let user_summary = "The swarm needs a Stripe webhook signing secret for staging, or permission to use a local mock.";
    h.executor.set_behavior(AdvisorBehavior::EscalateToUser {
        title: user_title.to_owned(),
        summary: user_summary.to_owned(),
        options: vec![
            EscalationOption {
                label: "Use local mock verifier".to_owned(),
                recommended: true,
            },
            EscalationOption {
                label: "I will add the secret in Settings".to_owned(),
                recommended: false,
            },
        ],
    });

    let esc_res = h
        .coordinator_escalate(
            &repo_id,
            &run_id,
            &coord_token,
            "external_action_required",
            "Missing STRIPE_WEBHOOK_SECRET in staging environment",
            Some("Webhook signature test requires either real secret or mock mode."),
        )
        .await;
    assert_eq!(esc_res["result"]["isError"], false);

    wait_until(Duration::from_secs(5), || async {
        let state = h.fetch_repo_state(&repo_id).await;
        state["escalations"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["status"] == "awaiting_user"))
    })
    .await;

    let tool_results = h.executor.take_tool_results();
    assert!(
        !tool_results.is_empty() && tool_results.iter().all(|r| r["result"]["isError"] == false),
        "Advisor escalate_to_user MCP call must succeed: {tool_results:?}"
    );

    // Repo snapshot includes `escalations` with curated fields.
    let state = h.fetch_repo_state(&repo_id).await;
    let esc_obj = state["escalations"]
        .as_array()
        .expect("escalations array in repo snapshot")
        .iter()
        .find(|e| e["status"] == "awaiting_user")
        .expect("awaiting_user escalation in repo snapshot");
    let esc_id = esc_obj["id"].as_str().expect("esc id").to_owned();
    assert_eq!(esc_obj["user_title"].as_str(), Some(user_title));
    assert_eq!(esc_obj["user_summary"].as_str(), Some(user_summary));
    assert_eq!(
        esc_obj["options"].as_array().map(Vec::len),
        Some(2),
        "escalations entry must persist curated options"
    );

    // Attention reports pending_escalations == 1, triaging_escalations == 0.
    let att_waiting = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(att_waiting["pending_escalations"].as_u64(), Some(1));
    assert_eq!(att_waiting["triaging_escalations"].as_u64(), Some(0));

    // Kanban `needs_you` shows plain-English `user_title` with badge `Decision`.
    let needs_you = h.needs_you_cards_for(&repo_id).await;
    assert!(
        needs_you.iter().any(|c| {
            c["badge"].as_str() == Some("Decision")
                && (c["title"].as_str().is_some_and(|t| t.contains(user_title))
                    || c["subtitle"]
                        .as_str()
                        .is_some_and(|s| s.contains(user_title)))
        }),
        "Kanban needs_you must surface plain-English user_title with badge 'Decision'; got {needs_you:?}"
    );

    // 2. User resolves via POST /api/repos/{id}/escalations/{esc_id}/resolve.
    let resolve_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{repo_id}/escalations/{esc_id}/resolve"
        )))
        .json(&json!({ "resolution": "Use local mock verifier" }))
        .send()
        .await
        .expect("POST /escalations/{esc_id}/resolve");
    assert_eq!(resolve_resp.status(), reqwest::StatusCode::OK);

    let state_resolved = h.fetch_repo_state(&repo_id).await;
    let resolved_entry = state_resolved["escalations"]
        .as_array()
        .expect("escalations array")
        .iter()
        .find(|e| e["id"].as_str() == Some(&esc_id))
        .expect("resolved escalation entry");
    assert_eq!(resolved_entry["status"].as_str(), Some("resolved_by_user"));

    let att_cleared = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(att_cleared["pending_escalations"].as_u64(), Some(0));
    assert!(
        h.needs_you_cards_for(&repo_id).await.is_empty(),
        "resolving escalation must clear needs_you cards"
    );

    let active = h.hub.active_swarm(&repo_id).expect("active swarm");
    let posts_after_resolve = active
        .broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 100)
        .expect("read_board");
    assert!(
        posts_after_resolve.iter().any(|p| {
            p.text.starts_with("@coordinator ") && p.text.contains("Use local mock verifier")
        }),
        "resolving user escalation must post '@coordinator ...' to swarm board"
    );
    let coord_posts_after_resolve = posts_after_resolve
        .iter()
        .filter(|p| p.text.starts_with("@coordinator "))
        .count();

    // Terminal state-machine guard at Hub HTTP boundary: a duplicate `/resolve` or a `/dismiss`
    // on an already-resolved escalation MUST return non-200, keep status `resolved_by_user`,
    // and leave the count of `@coordinator ` board posts unchanged.
    let dup_resolve_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{repo_id}/escalations/{esc_id}/resolve"
        )))
        .json(&json!({ "resolution": "Stale duplicate submit" }))
        .send()
        .await
        .expect("duplicate POST /escalations/{esc_id}/resolve");
    assert!(
        !dup_resolve_resp.status().is_success(),
        "second /resolve on resolved_by_user must return non-200, got {}",
        dup_resolve_resp.status()
    );

    let post_resolve_dismiss_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{repo_id}/escalations/{esc_id}/dismiss"
        )))
        .json(&json!({}))
        .send()
        .await
        .expect("POST /escalations/{esc_id}/dismiss after resolve");
    assert!(
        !post_resolve_dismiss_resp.status().is_success(),
        "/dismiss on resolved_by_user must return non-200, got {}",
        post_resolve_dismiss_resp.status()
    );

    let state_after_dups = h.fetch_repo_state(&repo_id).await;
    let status_after_dups = state_after_dups["escalations"]
        .as_array()
        .and_then(|arr| arr.iter().find(|e| e["id"].as_str() == Some(&esc_id)))
        .and_then(|e| e["status"].as_str());
    assert_eq!(
        status_after_dups,
        Some("resolved_by_user"),
        "rejected /resolve and /dismiss must preserve resolved_by_user status"
    );
    let coord_posts_after_dups = active
        .broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 100)
        .expect("read_board")
        .iter()
        .filter(|p| p.text.starts_with("@coordinator "))
        .count();
    assert_eq!(
        coord_posts_after_dups, coord_posts_after_resolve,
        "rejected /resolve and /dismiss must not emit duplicate '@coordinator ' posts"
    );

    // 3. Second escalation dismissed via POST /api/repos/{id}/escalations/{esc_id}/dismiss.
    h.executor.set_behavior(AdvisorBehavior::EscalateToUser {
        title: "Choose Dark Accent".to_owned(),
        summary: "Pick an accent color or let the swarm choose a default.".to_owned(),
        options: vec![
            EscalationOption {
                label: "Indigo".to_owned(),
                recommended: true,
            },
            EscalationOption {
                label: "Teal".to_owned(),
                recommended: false,
            },
        ],
    });
    let esc2_res = h
        .coordinator_escalate(
            &repo_id,
            &run_id,
            &coord_token,
            "product_ambiguity",
            "Dark-mode accent color preference?",
            None,
        )
        .await;
    assert_eq!(esc2_res["result"]["isError"], false);

    wait_until(Duration::from_secs(5), || async {
        let s = h.fetch_repo_state(&repo_id).await;
        s["escalations"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["status"] == "awaiting_user"))
    })
    .await;

    let state2 = h.fetch_repo_state(&repo_id).await;
    let esc2_id = state2["escalations"]
        .as_array()
        .expect("escalations array")
        .iter()
        .find(|e| e["status"] == "awaiting_user")
        .and_then(|e| e["id"].as_str())
        .expect("second awaiting_user escalation id")
        .to_owned();

    let posts_before_dismiss = active
        .broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 200)
        .expect("read_board")
        .len();

    let dismiss_resp = h
        .client
        .post(h.url(&format!(
            "/api/repos/{repo_id}/escalations/{esc2_id}/dismiss"
        )))
        .json(&json!({}))
        .send()
        .await
        .expect("POST /escalations/{esc_id}/dismiss");
    assert_eq!(dismiss_resp.status(), reqwest::StatusCode::OK);

    let state_dismissed = h.fetch_repo_state(&repo_id).await;
    let dismissed_entry = state_dismissed["escalations"]
        .as_array()
        .expect("escalations")
        .iter()
        .find(|e| e["id"].as_str() == Some(&esc2_id))
        .expect("dismissed escalation entry");
    assert_eq!(dismissed_entry["status"].as_str(), Some("dismissed"));
    assert_eq!(
        h.fetch_repo_attention(&repo_id).await["pending_escalations"].as_u64(),
        Some(0)
    );

    let posts_after_dismiss = active
        .broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 200)
        .expect("read_board");
    assert!(
        posts_after_dismiss
            .iter()
            .skip(posts_before_dismiss)
            .any(|p| p.text.starts_with("@coordinator ")),
        "dismissing escalation must post '@coordinator ...' wakeup so swarm never stalls"
    );
}

#[tokio::test]
async fn inv_esc_4_path_c_advisor_noop_or_error_failsafe_auto_promotes_to_user() {
    if !isolated::rerun(
        "pdd_escalation_hierarchy::inv_esc_4_path_c_advisor_noop_or_error_failsafe_auto_promotes_to_user",
    ) {
        return;
    }
    let h = EscHubHarness::start().await;
    let (repo_id, run_id, coord_token) = h.register_and_launch("Fail-Safe Promotion").await;

    // Subcase C1: Advisor finishes without calling resolve_escalation or escalate_to_user.
    h.executor.set_behavior(AdvisorBehavior::FinishWithoutTool);
    let summary_c1 = "Database migration lock timeout in CI";
    let esc_c1 = h
        .coordinator_escalate(
            &repo_id,
            &run_id,
            &coord_token,
            "unrecoverable_failure",
            summary_c1,
            Some("Retries exhausted after 3 attempts."),
        )
        .await;
    assert_eq!(esc_c1["result"]["isError"], false);

    wait_until(Duration::from_secs(5), || async {
        let s = h.fetch_repo_state(&repo_id).await;
        s["escalations"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["status"] == "awaiting_user"))
    })
    .await;

    let state_c1 = h.fetch_repo_state(&repo_id).await;
    let promoted_c1 = state_c1["escalations"]
        .as_array()
        .expect("escalations")
        .iter()
        .find(|e| e["status"] == "awaiting_user")
        .expect("auto-promoted escalation C1");
    let c1_id = promoted_c1["id"].as_str().expect("c1 id").to_owned();
    let c1_fallback = promoted_c1["user_summary"].as_str().unwrap_or("");
    assert!(
        c1_fallback.contains(summary_c1),
        "fail-safe auto-promotion (no-op advisor) must populate user_summary with coordinator_summary '{summary_c1}', got {promoted_c1}"
    );
    assert!(
        promoted_c1["user_title"]
            .as_str()
            .is_some_and(|t| !t.trim().is_empty()),
        "fail-safe auto-promotion (no-op advisor) must populate non-empty fallback user_title, got {promoted_c1}"
    );
    let att_c1 = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(att_c1["pending_escalations"].as_u64(), Some(1));
    assert_eq!(att_c1["triaging_escalations"].as_u64(), Some(0));

    // Dismiss C1 before testing C2.
    let dismiss_c1 = h
        .client
        .post(h.url(&format!("/api/repos/{repo_id}/escalations/{c1_id}/dismiss")))
        .json(&json!({}))
        .send()
        .await
        .expect("dismiss c1");
    assert_eq!(dismiss_c1.status(), reqwest::StatusCode::OK);

    // Subcase C2: Advisor triage turn returns an error.
    h.executor.set_behavior(AdvisorBehavior::FailWithError);
    let summary_c2 = "Production API key rotation failed";
    let esc_c2 = h
        .coordinator_escalate(
            &repo_id,
            &run_id,
            &coord_token,
            "unrecoverable_failure",
            summary_c2,
            None,
        )
        .await;
    assert_eq!(esc_c2["result"]["isError"], false);

    wait_until(Duration::from_secs(5), || async {
        let s = h.fetch_repo_state(&repo_id).await;
        s["escalations"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["status"] == "awaiting_user"))
    })
    .await;

    let state_c2 = h.fetch_repo_state(&repo_id).await;
    let promoted_c2 = state_c2["escalations"]
        .as_array()
        .expect("escalations")
        .iter()
        .find(|e| e["status"] == "awaiting_user")
        .expect("auto-promoted escalation C2");
    let c2_fallback = promoted_c2["user_summary"].as_str().unwrap_or("");
    assert!(
        c2_fallback.contains(summary_c2),
        "fail-safe auto-promotion (errored advisor) must populate user_summary with coordinator_summary '{summary_c2}', got {promoted_c2}"
    );
    assert!(
        promoted_c2["user_title"]
            .as_str()
            .is_some_and(|t| !t.trim().is_empty()),
        "fail-safe auto-promotion (errored advisor) must populate non-empty fallback user_title, got {promoted_c2}"
    );
    let att_c2 = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(att_c2["pending_escalations"].as_u64(), Some(1));
    assert_eq!(att_c2["triaging_escalations"].as_u64(), Some(0));
    assert!(
        !h.executor.take_prompts().is_empty(),
        "Advisor triage turns must have been attempted before fail-safe promotion"
    );
}

// =========================================================================
// INV-ESC-5: Zero Raw `@human`/`@owner` Alert Scraping
// =========================================================================

fn attention_to_desktop_snapshot(repo_id: &str, att: &Value) -> RepoStatusSnapshot {
    let pending_pdd =
        usize::try_from(att["pending_pdd_approvals"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
    let pending_human = usize::try_from(
        att["pending_human_mentions"].as_u64().unwrap_or(0)
            + att["pending_escalations"].as_u64().unwrap_or(0),
    )
    .unwrap_or(usize::MAX);
    RepoStatusSnapshot {
        repo_id: repo_id.to_owned(),
        repo_name: "repo-esc".to_owned(),
        stage: att["stage"].as_str().unwrap_or("running").to_owned(),
        active_run_id: att["active_run_id"].as_str().map(ToOwned::to_owned),
        interrupted_run_id: att["interrupted_run_id"].as_str().map(ToOwned::to_owned),
        completed_run_id: None,
        pending_pdd_approvals: pending_pdd,
        pending_human_mentions: pending_human,
    }
}

#[tokio::test]
async fn inv_esc_5_raw_human_and_owner_board_mentions_produce_zero_alerts_and_notifications() {
    let h = EscHubHarness::start().await;
    let (repo_id, _run_id, _coord_token) = h.register_and_launch("No Raw Human Scraping").await;
    let active = h.hub.active_swarm(&repo_id).expect("active swarm");

    active
        .broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    active
        .broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "worker-1".to_owned(),
                role: RoleId::Builder,
                brief: "Work on ticket".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                fork: None,
                channels: vec!["main".to_owned()],
                owned_paths: vec![],
            },
        )
        .expect("add worker-1");

    wait_until(Duration::from_secs(5), || async {
        let members = active.broker.list_members().unwrap_or_default();
        members.len() >= 2 && members.iter().all(|m| m.state == MemberState::Waiting)
    })
    .await;

    // Cold-start baseline for desktop notification tracker.
    let mut tracker = NotificationTracker::new();
    let baseline_att = h.fetch_repo_attention(&repo_id).await;
    let baseline_notifs =
        tracker.ingest_snapshot(&[attention_to_desktop_snapshot(&repo_id, &baseline_att)]);
    assert!(
        baseline_notifs.is_empty(),
        "cold-start baseline must emit 0 notifications, got {baseline_notifs:?}"
    );

    // Both worker AND coordinator post raw @human and @owner text directly on the board.
    let worker = MemberName::parse_any("worker-1").expect("worker-1");
    let coord = MemberName::coordinator();
    active
        .broker
        .post_message(
            &worker,
            Some("main"),
            "@human Need decision on TTL right now",
        )
        .expect("worker raw @human");
    active
        .broker
        .post_message(&worker, Some("main"), "@owner Please review raw post")
        .expect("worker raw @owner");
    active
        .broker
        .post_message(
            &coord,
            Some("main"),
            "@human Coordinator raw mention without escalate tool",
        )
        .expect("coord raw @human");
    active
        .broker
        .post_message(&coord, Some("main"), "@owner Coordinator raw owner ping")
        .expect("coord raw @owner");

    // Raw board posts must produce 0 pending_escalations, 0 triaging_escalations,
    // 0 needs_you board cards, and 0 desktop notification triggers.
    let att = h.fetch_repo_attention(&repo_id).await;
    assert_eq!(
        att["pending_escalations"].as_u64(),
        Some(0),
        "raw @human/@owner posts must report pending_escalations == 0, got {att}"
    );
    assert_eq!(
        att["triaging_escalations"].as_u64(),
        Some(0),
        "raw @human/@owner posts must report triaging_escalations == 0, got {att}"
    );
    assert_eq!(
        att["pending_human_mentions"].as_u64().unwrap_or(0),
        0,
        "raw @human/@owner posts must NOT inflate pending_human_mentions, got {att}"
    );
    assert_ne!(
        att["stage"].as_str(),
        Some("needs_human"),
        "raw @human/@owner posts must NOT set stage == 'needs_human', got {att}"
    );

    let needs_you = h.needs_you_cards_for(&repo_id).await;
    assert!(
        needs_you.is_empty(),
        "raw @human/@owner posts must produce 0 needs_you board cards, got {needs_you:?}"
    );

    let state = h.fetch_repo_state(&repo_id).await;
    assert_eq!(
        state["escalations"].as_array().map(Vec::len),
        Some(0),
        "raw @human/@owner posts must create 0 escalations in repo snapshot"
    );

    let triggered = tracker.ingest_snapshot(&[attention_to_desktop_snapshot(&repo_id, &att)]);
    assert!(
        triggered.is_empty(),
        "raw @human/@owner posts must trigger 0 desktop notifications, got {triggered:?}"
    );
}

/// Worker tokens are never returned over MCP; tests read them from the broker.
fn member_token(broker: &SwarmBroker, name: &str) -> String {
    broker
        .list_members_with_tokens()
        .expect("members")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == name)
        .map(|(_, token)| token)
        .expect("member token")
}
