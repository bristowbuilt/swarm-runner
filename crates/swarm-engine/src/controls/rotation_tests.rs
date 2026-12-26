//! Owner-approved quota replacement must never consume an unapproved seat.
use super::{
    ledger,
    recovery_tests::{claim, fixture},
};
use crate::execution::Action;
use serde_json::json;
use swarm_core::{council::CouncilRound, ids::MemberName, scheduler::RunState, types::ModelFamily};
use swarm_store::HubStore;

type Res = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
async fn rotation_requires_authority_cost_coverage_and_persistent_budget() -> Res {
    for case in ["default", "private", "unauthorized", "no_budget", "valid"] {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("hub.db");
        let hub = HubStore::open(&path).await?;
        let (mut b, r, mut s) = fixture(Action::Reassign)?;
        s.state = RunState::BlindCouncil;
        s.decisions.clear();
        s.pause_reason = None;
        s.run_root_head = Some(r.revision.clone());
        let judges = vec![
            (MemberName::parse("one")?, ModelFamily::Claude),
            (MemberName::parse("two")?, ModelFamily::Gemini),
        ];
        s.council = Some(CouncilRound::new(
            "round".to_owned(),
            r.revision,
            s.code_tree_oid.clone().ok_or("tree")?,
            0,
            1,
            judges,
            false,
        )?);
        if case != "default" {
            b.policy["recovery"]["auto_rotate_reviewers"] = json!(true);
        }
        if case == "private" {
            b.policy["recovery"]["private_only"] = json!(["reassign"]);
        }
        if case == "no_budget" {
            b.policy["max_retries"] = json!(0);
        }
        if case == "unauthorized" {
            b.policy["actions"] = json!(["retry"]);
        }
        claim(&hub, &b).await?;
        let models = ["openai/gpt".to_owned(), "openai/new".to_owned()];
        if case == "unauthorized" {
            assert!(ledger::permit_rotation(&hub, &s, &models).await.is_err());
            continue;
        }
        assert!(!ledger::permit_rotation(&hub, &s, &["unapproved/model".to_owned()]).await?);
        s.unreported_cost_turns = 1;
        assert!(!ledger::permit_rotation(&hub, &s, &models).await?);
        s.unreported_cost_turns = 0;
        s.usage.cost_usd = Some(10.0);
        assert!(!ledger::permit_rotation(&hub, &s, &models).await?);
        s.usage.cost_usd = Some(1.0);
        let (one, two) = tokio::join!(
            ledger::permit_rotation(&hub, &s, &models),
            ledger::permit_rotation(&hub, &s, &models)
        );
        assert_eq!(
            usize::from(one?) + usize::from(two?),
            usize::from(case == "valid"),
            "{case}"
        );
        drop(hub);
        let hub = HubStore::open(path).await?;
        assert!(!ledger::permit_rotation(&hub, &s, &models).await?);
    }
    Ok(())
}
