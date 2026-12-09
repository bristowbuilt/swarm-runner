use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;

use super::types::lock_hub;
use super::{AdvisorStore, HubError, HubEvent, SwarmHub};
use crate::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use crate::core::advisor::BriefStatus;
use crate::core::campaign::{CampaignTicket, ValidatedCampaign};
use crate::core::types::{CampaignTrackStatus, ProofTier, SwarmPlan};

#[derive(Debug, Default)]
struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("coord-test".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn init_git_repo(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "hub-test@local"][..],
        &["config", "user.name", "Hub Test"][..],
    ] {
        let st = Command::new("git").args(args).current_dir(dir).status()?;
        assert!(st.success());
    }
    std::fs::write(dir.join("README.md"), "# hub campaign unit test\n")?;
    let add = Command::new("git")
        .args(["add", "."])
        .current_dir(dir)
        .status()?;
    assert!(add.success());
    let commit = Command::new("git")
        .args(["commit", "-q", "-m", "init"])
        .current_dir(dir)
        .status()?;
    assert!(commit.success());
    Ok(())
}

fn build_sample_campaign(
    b1: &crate::core::advisor::BriefProposal,
    b2: &crate::core::advisor::BriefProposal,
    b3: &crate::core::advisor::BriefProposal,
) -> ValidatedCampaign {
    ValidatedCampaign {
        title: "Auth Campaign v1".to_owned(),
        proof_tier: ProofTier::Formal,
        tickets: vec![
            CampaignTicket {
                ticket_id: "t1".to_owned(),
                brief_id: b1.id.clone(),
                title: b1.title.clone(),
                goal: b1.goal.clone(),
                locked_decisions: b1.locked_decisions.clone(),
                channel: "t1-core-auth-engine".to_owned(),
                spec_id: "campaign-t1-core-auth-engine".to_owned(),
                proof_tier: b1.proof_tier,
                workflow_mode: b1.workflow_mode,
                depends_on: Vec::new(),
            },
            CampaignTicket {
                ticket_id: "t2".to_owned(),
                brief_id: b2.id.clone(),
                title: b2.title.clone(),
                goal: b2.goal.clone(),
                locked_decisions: b2.locked_decisions.clone(),
                channel: "t2-session-api-endpoints".to_owned(),
                spec_id: "campaign-t2-session-api-endpoints".to_owned(),
                proof_tier: b2.proof_tier,
                workflow_mode: b2.workflow_mode,
                depends_on: vec!["t1".to_owned()],
            },
            CampaignTicket {
                ticket_id: "t3".to_owned(),
                brief_id: b3.id.clone(),
                title: b3.title.clone(),
                goal: b3.goal.clone(),
                locked_decisions: b3.locked_decisions.clone(),
                channel: "t3-login-ui-polish".to_owned(),
                spec_id: "campaign-t3-login-ui-polish".to_owned(),
                proof_tier: b3.proof_tier,
                workflow_mode: b3.workflow_mode,
                depends_on: vec!["t2".to_owned()],
            },
        ],
        composed_goal: "# Campaign: Auth Campaign v1".to_owned(),
    }
}

fn create_three_briefs(
    hub: &SwarmHub<NoopExecutor>,
    repo_id: &str,
) -> Result<Vec<crate::core::advisor::BriefProposal>, HubError> {
    Ok(vec![
        hub.create_brief_proposal(
            repo_id,
            "Core Auth Engine",
            "Implement token verification core.",
            &["Constant-time compare".to_owned()],
            ProofTier::Contract,
        )?,
        hub.create_brief_proposal(
            repo_id,
            "Session API Endpoints",
            "Expose login and logout REST routes.",
            &["HttpOnly cookies".to_owned()],
            ProofTier::Formal,
        )?,
        hub.create_brief_proposal(
            repo_id,
            "Login UI Polish",
            "Render session list cleanly.",
            &[],
            ProofTier::None,
        )?,
    ])
}

#[tokio::test]
async fn finish_campaign_launch_seeds_channels_plan_events_and_enforces_active_lock()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let repo_dir = tmp.path().join("repo-a");
    std::fs::create_dir_all(&repo_dir)?;
    init_git_repo(&repo_dir)?;

    // A saved model setting, so launching does not probe the agent tools installed here.
    crate::adapters::config::save_global_models_config(
        &tmp.path().join("hub-home"),
        &crate::core::providers::ModelsConfig::default(),
    )?;
    let hub = Arc::new(SwarmHub::open(
        tmp.path().join("hub-home"),
        Arc::new(NoopExecutor),
    )?);
    let reg = hub.register_repo(&repo_dir)?;
    let briefs = create_three_briefs(&hub, &reg.id)?;
    let (b1, b2, b3) = (&briefs[0], &briefs[1], &briefs[2]);

    let mut events_rx = hub.subscribe_events();
    let (repo, store) = hub.open_store(&reg.id)?;
    let campaign = build_sample_campaign(b1, b2, b3);

    let guard = lock_hub(&hub.active_swarms)?;
    let rec = hub.finish_campaign_launch(&reg.id, &repo, &store, guard, &briefs, &campaign)?;
    assert_eq!(rec.title, "Auth Campaign v1");
    assert_eq!(rec.proof_tier, ProofTier::Formal);
    assert_eq!(rec.status, "running");
    assert!(hub.has_active_swarm(&reg.id));

    let broker = hub.resolve_run_broker(&reg.id, &rec.run_id)?;
    let ch_map: BTreeMap<String, String> = broker
        .list_channels()?
        .into_iter()
        .map(|c| (c.name.as_str().to_owned(), c.topic))
        .collect();
    for (ch, topic) in [
        ("main", ""),
        ("t1-core-auth-engine", "Core Auth Engine"),
        ("t2-session-api-endpoints", "Session API Endpoints"),
        ("t3-login-ui-polish", "Login UI Polish"),
    ] {
        assert!(ch_map.contains_key(ch));
        if !topic.is_empty() {
            assert_eq!(ch_map.get(ch).map(String::as_str), Some(topic));
        }
    }

    let plan: SwarmPlan = serde_json::from_slice(&std::fs::read(
        std::path::PathBuf::from(&rec.run_dir).join("plan.json"),
    )?)?;
    assert_eq!(plan.tracks.len(), 3);
    assert_eq!(plan.tracks[0].status, CampaignTrackStatus::Spec);
    assert_eq!(
        plan.tracks[0].spec_id.as_deref(),
        Some("campaign-t1-core-auth-engine")
    );
    assert_eq!(plan.tracks[0].depends_on, Vec::<String>::new());
    assert_eq!(plan.tracks[1].depends_on, vec!["t1"]);
    assert_eq!(plan.tracks[2].depends_on, vec!["t2"]);

    let store_check = AdvisorStore::open(&repo_dir)?;
    for id in [&b1.id, &b2.id, &b3.id] {
        let b = store_check.get_brief_proposal(id)?;
        assert_eq!(b.status, BriefStatus::Launched);
        assert_eq!(b.launched_run_id.as_deref(), Some(rec.run_id.as_str()));
    }

    let (updated_ids, saw_running, saw_repos) =
        drain_launch_events(&mut events_rx, &reg.id, &rec.run_id);
    assert_eq!(
        updated_ids,
        BTreeSet::from([b1.id.clone(), b2.id.clone(), b3.id.clone()])
    );
    assert!(saw_running);
    assert!(saw_repos);

    let b4 = hub.create_brief_proposal(&reg.id, "Extra 1", "Goal 4", &[], ProofTier::None)?;
    let b5 = hub.create_brief_proposal(&reg.id, "Extra 2", "Goal 5", &[], ProofTier::None)?;
    let conflict = hub.launch_brief_group(&reg.id, &[b4.id.clone(), b5.id.clone()], None, None);
    assert!(matches!(conflict, Err(HubError::SwarmAlreadyActive(_))));

    hub.stop_active_swarm(&reg.id)?;
    for _ in 0..80 {
        if !hub.has_active_swarm(&reg.id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!hub.has_active_swarm(&reg.id));

    let relaunch = hub.launch_brief_group(&reg.id, &[b1.id.clone(), b4.id.clone()], None, None);
    assert!(matches!(relaunch, Err(HubError::Core(_))));
    assert_eq!(
        store_check.get_brief_proposal(&b4.id)?.status,
        BriefStatus::Pending
    );
    assert_eq!(store_check.list_run_records()?.len(), 1);
    Ok(())
}

fn drain_launch_events(
    events_rx: &mut tokio::sync::broadcast::Receiver<HubEvent>,
    expected_repo: &str,
    expected_run: &str,
) -> (BTreeSet<String>, bool, bool) {
    let mut updated_ids = BTreeSet::new();
    let mut saw_running = false;
    let mut saw_repos = false;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            HubEvent::BriefUpdated { repo_id, brief }
                if repo_id == expected_repo
                    && brief.status == BriefStatus::Launched
                    && brief.launched_run_id.as_deref() == Some(expected_run) =>
            {
                updated_ids.insert(brief.id);
            }
            HubEvent::SwarmStatusChanged {
                repo_id,
                run_id,
                status,
            } if repo_id == expected_repo && run_id == expected_run && status == "running" => {
                saw_running = true;
            }
            HubEvent::ReposUpdated => saw_repos = true,
            _ => {}
        }
    }
    (updated_ids, saw_running, saw_repos)
}

#[test]
fn structured_escalations_enforce_monotonic_states_and_ignore_raw_human_posts()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::core::escalation::{EscalationCategory, EscalationOption, EscalationStatus};

    let tmp = TempDir::new()?;
    let repo_dir = tmp.path().join("repo-esc-unit");
    std::fs::create_dir_all(&repo_dir)?;
    init_git_repo(&repo_dir)?;

    let hub = Arc::new(SwarmHub::open(
        tmp.path().join("hub-home"),
        Arc::new(NoopExecutor),
    )?);
    let reg = hub.register_repo(&repo_dir)?;
    let store = AdvisorStore::open(&repo_dir)?;

    // 1. Create PendingAdvisor escalation and verify illegal user-resolve fails closed.
    let esc = store.create_escalation(
        "run-1",
        "main",
        EscalationCategory::ProductAmbiguity,
        "Choose token rotation policy",
        Some("Immediate vs grace window"),
    )?;
    assert_eq!(esc.status, EscalationStatus::PendingAdvisor);
    assert!(store.resolve_escalation_by_user(&esc.id, "Rotate").is_err());

    // 2. Promote PendingAdvisor -> AwaitingUser with valid 2 options.
    let opts = vec![
        EscalationOption {
            label: "Rotate immediately".to_owned(),
            recommended: true,
        },
        EscalationOption {
            label: "5m grace window".to_owned(),
            recommended: false,
        },
    ];
    let promoted = hub.escalate_to_user(
        &reg.id,
        &esc.id,
        "Token rotation policy",
        "Pick whether refresh tokens rotate on every use.",
        &opts,
    )?;
    assert_eq!(promoted.status, EscalationStatus::AwaitingUser);

    // 3. Resolve AwaitingUser -> ResolvedByUser using `use_recommended = true`.
    let resolved = hub.resolve_escalation_by_user(&reg.id, &esc.id, None, None, None, true)?;
    assert_eq!(resolved.status, EscalationStatus::ResolvedByUser);
    assert_eq!(resolved.resolution.as_deref(), Some("Rotate immediately"));

    // 4. Terminal state immutability: repeat resolve or dismiss fails closed.
    assert!(
        hub.resolve_escalation_by_user(&reg.id, &esc.id, Some("Dup"), None, None, false)
            .is_err()
    );
    assert!(hub.dismiss_escalation(&reg.id, &esc.id, None).is_err());
    assert_eq!(
        store.get_escalation(&esc.id)?.status,
        EscalationStatus::ResolvedByUser
    );
    Ok(())
}

#[test]
fn submit_interview_rejects_dismissed_and_submitted_cards() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::core::advisor::{CardStatus, InterviewAnswer, InterviewOption, InterviewQuestion};
    use crate::core::error::CoreError;

    let tmp = TempDir::new()?;
    let repo_dir = tmp.path().join("repo-interview-guard");
    std::fs::create_dir_all(&repo_dir)?;
    init_git_repo(&repo_dir)?;

    let hub = Arc::new(SwarmHub::open(
        tmp.path().join("hub-home"),
        Arc::new(NoopExecutor),
    )?);
    let reg = hub.register_repo(&repo_dir)?;
    let questions = vec![InterviewQuestion {
        id: "q1".to_owned(),
        prompt: "Choose rollout mode".to_owned(),
        multi_select: false,
        options: vec![
            InterviewOption {
                label: "Canary".to_owned(),
                recommended: true,
            },
            InterviewOption {
                label: "All-at-once".to_owned(),
                recommended: false,
            },
        ],
    }];
    let first_answers = vec![InterviewAnswer {
        question_id: "q1".to_owned(),
        selected: vec!["Canary".to_owned()],
        custom_note: None,
    }];
    let stale_answers = vec![InterviewAnswer {
        question_id: "q1".to_owned(),
        selected: vec!["All-at-once".to_owned()],
        custom_note: Some("stale".to_owned()),
    }];

    // 1. Dismissed interview card cannot be submitted and emits zero messages/events.
    let dismissed_card = hub.create_interview_card(&reg.id, "Rollout", &questions)?;
    assert_eq!(
        hub.dismiss_interview(&reg.id, &dismissed_card.id)?.status,
        CardStatus::Dismissed
    );
    let store = AdvisorStore::open(&repo_dir)?;
    let msgs_after_dismiss = store.list_messages(100)?.len();
    let mut events_rx = hub.subscribe_events();

    let err = hub.submit_interview(
        &reg.id,
        &dismissed_card.id,
        Some(stale_answers.clone()),
        false,
    );
    assert!(matches!(
        err,
        Err(HubError::Core(CoreError::InvalidConfig(_)))
    ));
    let reloaded = store.get_interview_card(&dismissed_card.id)?;
    assert_eq!(reloaded.status, CardStatus::Dismissed);
    assert_eq!(reloaded.answers, Vec::<InterviewAnswer>::new());
    assert_eq!(store.list_messages(100)?.len(), msgs_after_dismiss);
    assert!(events_rx.try_recv().is_err());

    // 2. Auto-superseded interview card rejects submit and never clobbers the active card.
    let superseded = hub.create_interview_card(&reg.id, "Old scope", &questions)?;
    let active = hub.create_interview_card(&reg.id, "New scope", &questions)?;
    let msgs_after_supersede = store.list_messages(100)?.len();
    let err = hub.submit_interview(&reg.id, &superseded.id, Some(stale_answers.clone()), false);
    assert!(matches!(
        err,
        Err(HubError::Core(CoreError::InvalidConfig(_)))
    ));
    assert_eq!(
        store.get_interview_card(&superseded.id)?.status,
        CardStatus::Dismissed
    );
    assert_eq!(
        store.get_interview_card(&active.id)?.status,
        CardStatus::Pending
    );
    assert_eq!(store.list_messages(100)?.len(), msgs_after_supersede);

    // 3. Already-submitted interview card rejects duplicate submit without overwriting answers.
    assert_eq!(
        store
            .submit_interview_card(&active.id, &first_answers)?
            .status,
        CardStatus::Submitted
    );
    let msgs_after_submit = store.list_messages(100)?.len();
    assert!(matches!(
        store.submit_interview_card(&active.id, &stale_answers),
        Err(HubError::Core(CoreError::InvalidConfig(_)))
    ));
    assert!(matches!(
        hub.submit_interview(&reg.id, &active.id, Some(stale_answers), false),
        Err(HubError::Core(CoreError::InvalidConfig(_)))
    ));
    let final_card = store.get_interview_card(&active.id)?;
    assert_eq!(final_card.status, CardStatus::Submitted);
    assert_eq!(final_card.answers, first_answers);
    assert_eq!(store.list_messages(100)?.len(), msgs_after_submit);
    Ok(())
}

#[tokio::test]
async fn resume_run_recovers_pending_advisor_escalations_via_failsafe()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::core::escalation::{EscalationCategory, EscalationStatus};

    let tmp = TempDir::new()?;
    let repo_dir = tmp.path().join("repo-resume-esc");
    std::fs::create_dir_all(&repo_dir)?;
    init_git_repo(&repo_dir)?;

    // A saved model setting, so launching does not probe the agent tools installed here.
    crate::adapters::config::save_global_models_config(
        &tmp.path().join("hub-home"),
        &crate::core::providers::ModelsConfig::default(),
    )?;
    let hub = Arc::new(SwarmHub::open(
        tmp.path().join("hub-home"),
        Arc::new(NoopExecutor),
    )?);
    let reg = hub.register_repo(&repo_dir)?;
    let brief = hub.create_brief_proposal(
        &reg.id,
        "Resume Escalation Recovery",
        "Verify PendingAdvisor recovery on resume",
        &[],
        ProofTier::Stateful,
    )?;
    let rec = hub.launch_brief(&reg.id, &brief.id, None, None, None)?;
    hub.shutdown_all_swarms();
    assert!(!hub.has_active_swarm(&reg.id));

    let store = AdvisorStore::open(&repo_dir)?;
    let summary = "Production deploy key expired mid-triage";
    let esc = store.create_escalation(
        &rec.run_id,
        "main",
        EscalationCategory::UnrecoverableFailure,
        summary,
        Some("Simulated Hub restart while Advisor triage was in-flight."),
    )?;
    assert_eq!(esc.status, EscalationStatus::PendingAdvisor);

    hub.resume_run(&reg.id, &rec.run_id)?;
    for _ in 0..400 {
        if store.get_escalation(&esc.id)?.status == EscalationStatus::AwaitingUser {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let recovered = store.get_escalation(&esc.id)?;
    assert_eq!(recovered.status, EscalationStatus::AwaitingUser);
    assert!(
        recovered
            .user_summary
            .as_deref()
            .is_some_and(|s| s.contains(summary))
    );
    assert!(
        recovered
            .user_title
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty())
    );
    let _ = hub.stop_active_swarm(&reg.id);
    Ok(())
}
