//! Members, turn usage, board messages, and typed domain events.

use swarm_core::gates::{DecisionKind, DecisionStatus};
use swarm_core::ids::DecisionCardId;
use swarm_core::ports::{DomainEvent, TurnStatus};
use swarm_core::scheduler::RunState;
use swarm_core::types::{MemberRecord, MemberState, RoleId, UsageMetrics};
use swarm_store::{MemberSessionRow, StoreError, TurnUsageRow};

use crate::common::{TestResult, member, populated_snapshot, repo_id, run_id, run_store, sha, tid};

fn builder(name: &str, token: &str) -> crate::common::Res<MemberSessionRow> {
    Ok(MemberSessionRow {
        record: MemberRecord {
            name: member(name)?,
            role: RoleId::Builder,
            lens: None,
            blinded: false,
            ticket_id: None,
            provider: "openai".to_owned(),
            model: "gpt-6".to_owned(),
            worktree_path: None,
            state: MemberState::Waiting,
            session_id: None,
            turns_used: 0,
            current_turn_started_at: None,
            last_activity_at: None,
        },
        auth_token: token.to_owned(),
        session_cost_usd: 0.0,
    })
}

#[tokio::test]
async fn member_crud_and_token_lookup() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let mut row = builder("builder-1", "secret-1")?;
    store.upsert_member(&row).await?;
    assert_eq!(
        store.get_member_by_token("secret-1").await?,
        Some(row.clone())
    );
    assert_eq!(store.get_member_by_token("nope").await?, None);

    store
        .update_member_session(&row.record.name, Some("sess-42"))
        .await?;
    row.record.session_id = Some("sess-42".to_owned());
    assert_eq!(store.get_member(&row.record.name).await?, Some(row.clone()));

    // `session_cost_usd` persists with an active session and resets to 0.0 when `session_id`
    // changes or clears.
    row.session_cost_usd = 1.75;
    store.upsert_member(&row).await?;
    assert_eq!(store.get_member(&row.record.name).await?, Some(row.clone()));
    store
        .update_member_session(&row.record.name, Some("sess-42"))
        .await?;
    assert_eq!(
        store
            .get_member(&row.record.name)
            .await?
            .map(|r| r.session_cost_usd),
        Some(1.75)
    );
    store
        .update_member_session(&row.record.name, Some("sess-99"))
        .await?;
    row.record.session_id = Some("sess-99".to_owned());
    row.session_cost_usd = 0.0;
    assert_eq!(store.get_member(&row.record.name).await?, Some(row.clone()));
    row.session_cost_usd = 0.5;
    store.upsert_member(&row).await?;
    row.record.session_id = None;
    store.upsert_member(&row).await?;
    row.session_cost_usd = 0.0;
    assert_eq!(store.get_member(&row.record.name).await?, Some(row.clone()));

    // Upsert updates in place and keeps registration order.
    store
        .upsert_member(&builder("builder-2", "secret-2")?)
        .await?;
    row.record.turns_used = 3;
    row.record.state = MemberState::Retired;
    store.upsert_member(&row).await?;
    let names: Vec<String> = store
        .list_members()
        .await?
        .into_iter()
        .map(|m| m.record.name.to_string())
        .collect();
    assert_eq!(names, ["builder-1", "builder-2"]);

    let dup = store
        .upsert_member(&builder("builder-3", "secret-1")?)
        .await
        .err()
        .ok_or("dup token")?;
    assert!(matches!(dup, StoreError::ConstraintViolation(_)), "{dup:?}");
    let missing = store
        .update_member_session(&member("ghost")?, None)
        .await
        .err()
        .ok_or("missing")?;
    assert!(
        matches!(
            missing,
            StoreError::NotFound {
                entity: "member",
                ..
            }
        ),
        "{missing:?}"
    );
    let unknown_ticket = MemberSessionRow {
        record: MemberRecord {
            ticket_id: Some(tid("ghost")?),
            ..row.record
        },
        ..row
    };
    let fk = store
        .upsert_member(&unknown_ticket)
        .await
        .err()
        .ok_or("fk")?;
    assert!(matches!(fk, StoreError::ConstraintViolation(_)), "{fk:?}");
    Ok(())
}

#[tokio::test]
async fn turn_usage_round_trips_in_order() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    store.save_snapshot(&populated_snapshot()?).await?;
    let mut rows = vec![
        TurnUsageRow {
            id: 0,
            member: member("builder-1")?,
            role: None,
            final_text: String::new(),
            ticket_id: Some(tid("zeta")?),
            provider: "anthropic".to_owned(),
            model: "claude".to_owned(),
            usage: UsageMetrics {
                input_tokens: 10,
                output_tokens: 20,
                cache_read_tokens: 5,
                cost_usd: Some(0.1 + 0.7),
                duration_ms: 1234,
            },
            outcome: TurnStatus::Completed,
            error_message: None,
            review_coverage: None,
            created_at_utc: "t1".to_owned(),
        },
        TurnUsageRow {
            id: 0,
            member: member("scout")?,
            role: None,
            final_text: String::new(),
            error_message: None,
            review_coverage: None,
            ticket_id: None,
            provider: "openai".to_owned(),
            model: "codex".to_owned(),
            usage: UsageMetrics::default(),
            outcome: TurnStatus::Failed("rate limited {\"x\"}".to_owned()),
            created_at_utc: "t2".to_owned(),
        },
    ];
    let first = store.record_turn_usage(&rows[0]).await?;
    let second = store.record_turn_usage(&rows[1]).await?;
    assert!(second > first);
    (rows[0].id, rows[1].id) = (first, second);
    assert_eq!(store.list_turn_usage(true).await?, rows);
    assert_eq!(store.get_turn_usage(second).await?.as_ref(), Some(&rows[1]));
    assert_eq!(store.get_turn_usage(second + 1).await?, None);

    let mut too_big = rows[1].clone();
    too_big.usage.input_tokens = u64::MAX;
    let err = store
        .record_turn_usage(&too_big)
        .await
        .err()
        .ok_or("overflow")?;
    assert!(matches!(err, StoreError::ConstraintViolation(_)), "{err:?}");
    Ok(())
}

#[tokio::test]
async fn messages_filter_by_channel_and_seq() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let a1 = store
        .post_message("ticket-a", "builder-1", "started", "t1")
        .await?;
    let b1 = store
        .post_message("general", "owner", "steer: hurry", "t2")
        .await?;
    let a2 = store
        .post_message("ticket-a", "builder-1", "done", "t3")
        .await?;

    let all: Vec<i64> = store
        .list_messages(None, None)
        .await?
        .iter()
        .map(|m| m.seq)
        .collect();
    assert_eq!(all, [a1, b1, a2]);
    let a = store.list_messages(Some("ticket-a"), None).await?;
    assert_eq!(
        a.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(),
        ["started", "done"]
    );
    let after = store.list_messages(Some("ticket-a"), Some(a1)).await?;
    assert_eq!(after.len(), 1);
    assert_eq!(
        (
            after[0].seq,
            after[0].sender.as_str(),
            after[0].created_at_utc.as_str()
        ),
        (a2, "builder-1", "t3")
    );
    assert_eq!(store.list_messages(None, Some(a2)).await?, vec![]);
    Ok(())
}

#[tokio::test]
async fn typed_domain_events_append_and_page() -> TestResult {
    let (_dir, _path, store) = run_store().await?;
    let events = vec![
        DomainEvent::RunStateChanged {
            run_id: run_id()?,
            state: RunState::BlindCouncil,
        },
        DomainEvent::DecisionOpened {
            run_id: run_id()?,
            card_id: DecisionCardId::parse("dc-1")?,
            kind: DecisionKind::GateOverride,
            title: "Override full_check_on_head".to_owned(),
            excerpt: "rust: failed (exit 1)".to_owned(),
        },
        DomainEvent::DecisionResolved {
            run_id: run_id()?,
            card_id: DecisionCardId::parse("dc-1")?,
            status: DecisionStatus::Approved,
        },
        DomainEvent::UsageRecorded {
            run_id: run_id()?,
            member: member("builder-1")?,
            usage: UsageMetrics {
                cost_usd: Some(1.0 / 3.0),
                ..UsageMetrics::default()
            },
        },
        DomainEvent::RunCompleted {
            run_id: run_id()?,
            repo_id: repo_id()?,
            head_sha: sha(7)?,
            waived_gates: vec!["blind_council_passed".to_owned()],
        },
    ];
    let mut seqs = Vec::new();
    for (i, event) in events.iter().enumerate() {
        seqs.push(store.append_event(event, &format!("t{i}")).await?);
    }
    let listed = store.list_events(None).await?;
    assert_eq!(
        listed.iter().map(|e| e.event.clone()).collect::<Vec<_>>(),
        events
    );
    assert_eq!(listed.iter().map(|e| e.seq).collect::<Vec<_>>(), seqs);
    assert_eq!(listed[4].created_at_utc, "t4");

    let tail = store.list_events(Some(seqs[2])).await?;
    assert_eq!(
        tail.iter().map(|e| e.event.clone()).collect::<Vec<_>>(),
        events[3..]
    );
    Ok(())
}
