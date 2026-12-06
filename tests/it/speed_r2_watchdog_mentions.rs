#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration tests use expect/unwrap for explicit failure diagnostics"
)]

use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::core::board::{BoardPost, MemberRecord, StallDiagnosis, should_wake_member};
use swarm_runner::core::mentions::parse_post_signals;
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{
    ChannelName, MemberName, MemberState, RoleId, Seq, WakeMode, WorkspaceMode,
};

fn make_member(name: &str, role: RoleId) -> MemberRecord {
    MemberRecord {
        name: MemberName::parse_any(name).expect("member name"),
        role,
        parent: Some(MemberName::coordinator()),
        model: "sonnet".to_owned(),
        workspace_mode: WorkspaceMode::Inherit,
        workspace_path: ".".to_owned(),
        channels: vec![ChannelName::main()],
        state: MemberState::Waiting,
        wake_mode: WakeMode::Mentions,
        wait_since: Seq::ZERO,
        last_read_seq: Seq::ZERO,
        last_post_seq: Seq::ZERO,
        last_error: None,
        owned_paths: Vec::new(),
    }
}

#[test]
fn mentions_ignore_code_spans_fences_and_prevent_stray_informational_or_mid_sentence_wakeups() {
    let reviewer = make_member("reviewer", RoleId::Reviewer);
    let hub_builder = make_member("t1-hub-builder", RoleId::Builder);
    let spec = make_member("t2-spec", RoleId::SpecAuthor);
    let coord = make_member("coordinator", RoleId::Coordinator);
    let sender = MemberName::parse_any("t1-core-builder").expect("sender");

    // 1. Backticked and fenced mentions never trigger wakeups.
    let code_post = BoardPost::new(
        Seq(10),
        "2026-12-03T00:00:00Z".to_owned(),
        ChannelName::main(),
        sender.clone(),
        "Updated `@import`, `@all`, and `@reviewer [done]` handling.\n```md\n@t1-hub-builder @all\n```\n~~~sh\n@t2-spec\n~~~"
            .to_owned(),
    );
    assert!(!should_wake_member(&reviewer, &code_post, Seq::ZERO, true));
    assert!(!should_wake_member(
        &hub_builder,
        &code_post,
        Seq::ZERO,
        true
    ));
    assert!(!should_wake_member(&spec, &code_post, Seq::ZERO, true));

    // 2. Stray unclosed backtick in paragraph 1 does not swallow paragraph 2 mentions.
    let stray_tick = parse_post_signals("Note about `unclosed tick.\n\n@reviewer please check #12");
    assert_eq!(stray_tick.addressed_members, vec!["reviewer"]);
    assert!(stray_tick.member_mentions.contains(&"reviewer".to_owned()));

    // 3. Explicit addressing: `@coordinator [stall] @t1-hub-builder did not respond` wakes ONLY coordinator.
    let escalation_post = BoardPost::new(
        Seq(11),
        "2026-12-03T00:00:00Z".to_owned(),
        ChannelName::main(),
        MemberName::parse_any("watchdog").expect("watchdog"),
        "@coordinator [stall] @t1-hub-builder did not respond to #47; step in.".to_owned(),
    );
    assert!(should_wake_member(
        &coord,
        &escalation_post,
        Seq::ZERO,
        true
    ));
    assert!(!should_wake_member(
        &hub_builder,
        &escalation_post,
        Seq::ZERO,
        true
    ));

    // 4. Informational `Ack` / `FYI` / `[fyi]` posts never trigger stray wakeups.
    for text in [
        "Ack #7: @t2-spec is actively working (tests written).",
        "@reviewer FYI: @t1-hub-builder is wrapping up, no action needed yet.",
        "[fyi] @reviewer @t2-spec status update only.",
        "Status: @t1-hub-builder running cargo test.",
    ] {
        let info_post = BoardPost::new(
            Seq(12),
            "2026-12-03T00:00:00Z".to_owned(),
            ChannelName::main(),
            MemberName::coordinator(),
            text.to_owned(),
        );
        assert!(
            info_post.signals.informational,
            "expected informational flag for: {text}"
        );
        assert!(!should_wake_member(&spec, &info_post, Seq::ZERO, true));
        assert!(!should_wake_member(&reviewer, &info_post, Seq::ZERO, true));
        assert!(!should_wake_member(
            &hub_builder,
            &info_post,
            Seq::ZERO,
            true
        ));
    }
}

#[tokio::test]
async fn watchdog_respects_activity_heartbeats_and_swarm_wait_timeout_restores_working() {
    let tmp = TempDir::new().expect("tempdir");
    let (broker, _token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        ModelsConfig::default(),
    )
    .expect("open broker");
    let broker = Arc::new(broker);
    let coord = MemberName::coordinator();

    let added = broker
        .add_worker(
            &coord,
            AddWorkerParams {
                name: "builder-1".to_owned(),
                role: RoleId::Builder,
                brief: "Implement feature".to_owned(),
                workspace: WorkspaceMode::Inherit,
                fork: None,
                model: None,
                channels: Vec::new(),
                owned_paths: Vec::new(),
            },
        )
        .expect("add worker");

    // 1. MCP swarm_wait timeout must restore Working state instead of leaking Waiting.
    let empty = broker
        .swarm_wait(
            &added.name,
            added.brief_seq,
            true,
            Some(Duration::from_millis(25)),
        )
        .await
        .expect("swarm_wait timeout");
    assert_eq!(empty.len(), 0);
    let members = broker.list_members().expect("list_members");
    let b1 = members
        .iter()
        .find(|m| m.name == added.name)
        .expect("builder-1");
    assert_eq!(
        b1.state,
        MemberState::Working,
        "swarm_wait timeout must restore Working state"
    );

    // 2. Even if DB state is Waiting, live ActivityEvent / begin_active_turn keeps watchdog HealthyActive.
    broker
        .set_member_state(&coord, MemberState::Waiting, None)
        .expect("park coord");
    broker
        .set_member_state(&added.name, MemberState::Waiting, None)
        .expect("park builder");

    // Without heartbeat -> UnansweredMention detected.
    assert!(matches!(
        broker.check_stall_with_window(Duration::from_secs(10)).expect("check_stall"),
        StallDiagnosis::UnansweredMention { ref target, .. } if target == &added.name
    ));

    // Emit live ActivityEvent heartbeat -> immediately HealthyActive!
    broker.emit_activity(
        added.name.clone(),
        "tool_call".to_owned(),
        "cargo test --workspace".to_owned(),
    );
    assert_eq!(
        broker
            .check_stall_with_window(Duration::from_secs(10))
            .expect("check_stall"),
        StallDiagnosis::HealthyActive
    );

    // Spawn watchdog with short interval while periodic activity heartbeats arrive -> zero [stall] posts!
    let watchdog = broker.spawn_stall_watchdog(Duration::from_millis(40));
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        broker.emit_activity(
            added.name.clone(),
            "tool_call".to_owned(),
            "still compiling".to_owned(),
        );
    }
    let posts_while_active = broker
        .read_board(&added.name, Seq::ZERO, Some("*"), 50)
        .expect("read_board");
    assert!(
        !posts_while_active.iter().any(|p| p.signals.is_stall()),
        "watchdog must not emit [stall] while worker emits activity heartbeats: {posts_while_active:?}"
    );
    watchdog.abort();

    // 3. When activity stops and turn ends, watchdog DOES fire after interval and backticks target on escalation.
    broker.begin_active_turn(&added.name);
    assert_eq!(
        broker
            .check_stall_with_window(Duration::ZERO)
            .expect("active turn"),
        StallDiagnosis::HealthyActive
    );
    broker.end_active_turn(&added.name);

    let watchdog2 = broker.spawn_stall_watchdog(Duration::from_millis(35));
    tokio::time::sleep(Duration::from_millis(120)).await;
    watchdog2.abort();

    let posts_after_stall = broker
        .read_board(&added.name, Seq::ZERO, Some("*"), 50)
        .expect("read_board");
    let stall_posts: Vec<_> = posts_after_stall
        .iter()
        .filter(|p| p.signals.is_stall())
        .collect();
    assert!(
        stall_posts.len() >= 2,
        "expected direct nudge + coordinator escalation after true stall, got: {stall_posts:?}"
    );
    let escalation = stall_posts
        .iter()
        .find(|p| p.text.contains("@coordinator"))
        .expect("coordinator escalation post");
    assert!(
        escalation.text.contains("`@builder-1`"),
        "escalation must backtick target handle: {}",
        escalation.text
    );
    assert!(
        !escalation
            .signals
            .member_mentions
            .contains(&"builder-1".to_owned()),
        "escalation must not wake builder-1 via member_mentions"
    );
}
