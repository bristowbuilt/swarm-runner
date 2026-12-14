#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap for explicit counterexample diagnostics"
)]

use std::fs;
use std::sync::Arc;

use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::fixtures::{
    BarrierExecutor, ScriptedTurn, git_out, sample_spec, start_hub_server, wait_for_advisor_idle,
};
use crate::with_saved_models;
use swarm_runner::adapters::config::ProjectConfig;
use swarm_runner::adapters::hub::{
    AdvisorStore, HubBoardCard, MaterializeBlueprintResult, RepoSnapshot, SwarmHub,
};
use swarm_runner::core::blueprint::{
    BlueprintKind, BlueprintStatus, ChallengeVerdict, render_blueprint_markdown,
    render_blueprint_toml,
};
use swarm_runner::core::integrations::{GitHubRepoBinding, RepoIntegrationsConfig};

#[tokio::test]
async fn inv_t2_3_materialize_safety_board_snapshot_and_greenfield_levers() {
    let tmp = TempDir::new().expect("tempdir");
    let hub_home = with_saved_models(tmp.path().join("hub-home"));
    let exec = Arc::new(BarrierExecutor::new());
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&exec)).expect("open hub"));
    let (base_url, server) = start_hub_server(Arc::clone(&hub)).await;
    let client = reqwest::Client::new();

    // Case A: pr_per_swarm = true -> ZERO working-tree writes, Wave 1 embeds .swarm.toml & spec.
    let pr_dir = tmp.path().join("pr-mode-repo");
    let pr_repo = hub
        .create_and_register_project(&pr_dir, Some("pr-mode-repo"))
        .expect("create pr repo");
    AdvisorStore::open(&pr_dir)
        .expect("store")
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".to_owned(),
                repo: "pr-mode".to_owned(),
                pr_per_swarm: true,
                ..GitHubRepoBinding::default()
            }),
            linear: None,
        })
        .expect("save integrations");
    let pr_head_before = git_out(&pr_dir, &["rev-parse", "HEAD"]);
    let pr_spec = sample_spec("pr-ledger", BlueprintKind::Greenfield);
    let pr_bp = hub
        .create_blueprint(&pr_repo.id, &pr_spec)
        .expect("create bp");

    // Locking unchallenged without force=true MUST fail and leave status Draft.
    let bad_lock = client
        .post(format!(
            "{base_url}/api/repos/{}/blueprints/{}/lock",
            pr_repo.id, pr_bp.id
        ))
        .json(&json!({ "force": false }))
        .send()
        .await
        .expect("lock fail");
    assert_eq!(bad_lock.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        hub.get_blueprint(&pr_repo.id, &pr_bp.id).unwrap().status,
        BlueprintStatus::Draft
    );

    hub.lock_blueprint(&pr_repo.id, &pr_bp.id, true)
        .expect("force lock");
    let pr_mat = hub
        .materialize_blueprint(&pr_repo.id, &pr_bp.id, true, true)
        .expect("materialize pr");
    assert_eq!(pr_mat.blueprint.status, BlueprintStatus::Materialized);
    assert!(pr_mat.embedded_in_wave1 && pr_mat.applied_files.is_empty());
    assert!(pr_mat.bootstrap_commit_sha.is_none());
    assert!(!pr_dir.join(".swarm.toml").exists());
    assert!(!pr_dir.join(".swarm/specs/pr-ledger.md").exists());
    assert_eq!(git_out(&pr_dir, &["rev-parse", "HEAD"]), pr_head_before);
    assert_eq!(git_out(&pr_dir, &["status", "--porcelain"]).trim(), "");
    assert_eq!((pr_mat.briefs.len(), pr_mat.links.len()), (3, 3));
    let pr_toml = render_blueprint_toml(&pr_spec);
    assert!(pr_mat.briefs[0].goal.contains(&pr_toml));
    assert!(
        pr_mat.briefs[0]
            .goal
            .contains(&render_blueprint_markdown(&pr_spec))
    );
    assert!(
        pr_mat.briefs[1..]
            .iter()
            .all(|b| !b.goal.contains(&pr_toml)),
        "only Wave 1's root ticket should embed .swarm.toml"
    );
    let t1_link = pr_mat
        .links
        .iter()
        .find(|l| l.ticket_key == "t1")
        .expect("t1 link");
    let t3_link = pr_mat
        .links
        .iter()
        .find(|l| l.ticket_key == "t3")
        .expect("t3 link");
    assert_eq!(t3_link.depends_on_brief_ids, vec![t1_link.brief_id.clone()]);

    // Case B: Dirty working tree -> ZERO working-tree writes, Wave 1 embeds config/spec.
    let dirty_dir = tmp.path().join("dirty-repo");
    let dirty_repo = hub
        .create_and_register_project(&dirty_dir, Some("dirty-repo"))
        .expect("dirty repo");
    fs::write(dirty_dir.join("uncommitted.txt"), "wip").expect("write dirty");
    let dirty_head_before = git_out(&dirty_dir, &["rev-parse", "HEAD"]);
    let dirty_bp = hub
        .create_blueprint(
            &dirty_repo.id,
            &sample_spec("dirty-bp", BlueprintKind::Greenfield),
        )
        .expect("bp");
    hub.lock_blueprint(&dirty_repo.id, &dirty_bp.id, true)
        .expect("lock");
    let dirty_mat = hub
        .materialize_blueprint(&dirty_repo.id, &dirty_bp.id, true, true)
        .expect("dirty mat");
    assert!(dirty_mat.embedded_in_wave1 && dirty_mat.applied_files.is_empty());
    assert!(!dirty_dir.join(".swarm.toml").exists());
    assert!(!dirty_dir.join(".swarm/specs/dirty-bp.md").exists());
    assert_eq!(
        git_out(&dirty_dir, &["rev-parse", "HEAD"]),
        dirty_head_before
    );

    // Case C: Clean local greenfield repo -> board/snapshot/levers + disk apply + clean commit.
    let clean_dir = tmp.path().join("clean-greenfield");
    let clean_repo = hub
        .create_and_register_project(&clean_dir, Some("clean-greenfield"))
        .expect("clean repo");

    // Greenfield repo lever detection via real Advisor boot prompt.
    let mut events = hub.subscribe_events();
    exec.clear_captured();
    exec.push(ScriptedTurn::immediate("Let's draft a blueprint."));
    hub.send_advisor_message(&clean_repo.id, "Help me design this app")
        .expect("send msg");
    wait_for_advisor_idle(&mut events, &clean_repo.id).await;
    let boot_prompt = exec
        .captured()
        .last()
        .expect("boot req")
        .system_prompt
        .clone();
    assert!(
        boot_prompt.contains("### Greenfield Repository"),
        "empty greenfield repo must activate `### Greenfield Repository` lever in Advisor boot prompt"
    );

    let clean_spec = sample_spec("clean-ledger", BlueprintKind::Greenfield);
    let clean_bp = hub
        .create_blueprint(&clean_repo.id, &clean_spec)
        .expect("clean bp");

    // Draft Blueprint appears in RepoSnapshot, RepoAttention.pending_blueprints, and Kanban plan.
    let snap: RepoSnapshot = client
        .get(format!("{base_url}/api/repos/{}/state", clean_repo.id))
        .send()
        .await
        .expect("state")
        .json()
        .await
        .expect("parse state");
    assert_eq!(snap.attention.pending_blueprints, 1);
    assert!(snap.blueprints.iter().any(|b| b.id == clean_bp.id));
    let board_val: Value = client
        .get(format!("{base_url}/api/board"))
        .send()
        .await
        .expect("board")
        .json()
        .await
        .expect("parse board");
    let cards: Vec<HubBoardCard> =
        serde_json::from_value(board_val["cards"].clone()).expect("cards");
    assert!(cards.iter().any(|c| {
        c.repo_id == clean_repo.id
            && c.column == "plan"
            && c.kind == "blueprint"
            && c.blueprint.as_ref().is_some_and(|b| b.id == clean_bp.id)
    }));

    hub.lock_blueprint(&clean_repo.id, &clean_bp.id, true)
        .expect("lock clean");
    let mat_resp = client
        .post(format!(
            "{base_url}/api/repos/{}/blueprints/{}/materialize",
            clean_repo.id, clean_bp.id
        ))
        .json(&json!({ "apply_to_disk": true, "commit_bootstrap": true }))
        .send()
        .await
        .expect("mat http");
    assert_eq!(mat_resp.status(), StatusCode::OK);
    let clean_mat: MaterializeBlueprintResult = mat_resp.json().await.expect("parse mat");
    assert!(!clean_mat.embedded_in_wave1 && clean_mat.bootstrap_commit_sha.is_some());
    assert!(clean_dir.join(".swarm.toml").is_file());
    assert!(clean_dir.join(".swarm/specs/clean-ledger.md").is_file());
    assert!(
        fs::read_to_string(clean_dir.join(".swarm/advisor.md"))
            .unwrap()
            .contains("clean-ledger"),
        ".swarm/advisor.md must be updated with locked blueprint slug on disk apply"
    );
    let parsed_cfg: ProjectConfig =
        toml::from_str(&fs::read_to_string(clean_dir.join(".swarm.toml")).unwrap())
            .expect("written .swarm.toml must parse cleanly");
    assert_eq!(parsed_cfg.project.name.as_deref(), Some("clean-ledger"));
    assert_eq!(git_out(&clean_dir, &["status", "--porcelain"]).trim(), "");
    assert!(
        git_out(&clean_dir, &["log", "-1", "--pretty=%s"])
            .contains("docs(blueprint): lock clean-ledger")
    );

    // Cold SQLite reopen preserves links, and board attaches blueprint_link to pending briefs.
    let reopened = AdvisorStore::open(&clean_dir).expect("reopen");
    assert_eq!(
        reopened
            .list_blueprint_brief_links(Some(&clean_bp.id))
            .unwrap()
            .len(),
        3
    );
    let post_cards = hub.list_board_cards().expect("post cards");
    assert!(
        !post_cards
            .iter()
            .any(|c| c.repo_id == clean_repo.id && c.kind == "blueprint" && c.id == clean_bp.id),
        "materialized blueprint must not linger as an active plan blueprint card"
    );
    let linked_brief_cards = post_cards
        .iter()
        .filter(|c| c.repo_id == clean_repo.id && c.kind == "brief" && c.blueprint_link.is_some())
        .count();
    assert_eq!(linked_brief_cards, 3);

    // Re-materializing or challenging an already-Materialized blueprint fails without mutating status.
    assert!(
        hub.materialize_blueprint(&clean_repo.id, &clean_bp.id, true, true)
            .is_err()
    );
    assert!(
        hub.challenge_blueprint(&clean_repo.id, &clean_bp.id)
            .is_err()
    );
    assert!(
        hub.submit_blueprint_challenge(
            &clean_repo.id,
            &clean_bp.id,
            Some("reviewer"),
            ChallengeVerdict::Pass,
            "late",
            &[],
        )
        .is_err()
    );
    assert_eq!(
        hub.get_blueprint(&clean_repo.id, &clean_bp.id)
            .unwrap()
            .status,
        BlueprintStatus::Materialized
    );

    // Discovered `.swarm/specs/clean-ledger.md` appears in Advisor boot context; escaped symlinks are ignored.
    let outside_spec = tmp.path().join("outside-secret-spec.md");
    fs::write(&outside_spec, "# Escaped Secret Spec\n").expect("write outside");
    std::os::unix::fs::symlink(&outside_spec, clean_dir.join(".swarm/specs/escaped.md"))
        .expect("symlink escaped spec");
    exec.clear_captured();
    exec.push(ScriptedTurn::immediate("Spec seen."));
    hub.send_advisor_message(&clean_repo.id, "Review our locked spec")
        .expect("send msg 2");
    wait_for_advisor_idle(&mut events, &clean_repo.id).await;
    let spec_prompt = exec
        .captured()
        .last()
        .expect("spec req")
        .system_prompt
        .clone();
    assert!(
        spec_prompt.contains("### Architecture Specs")
            && spec_prompt.contains(".swarm/specs/clean-ledger.md")
    );
    assert!(
        !spec_prompt.contains("escaped.md") && !spec_prompt.contains("Escaped Secret Spec"),
        "symlink escaping repo root must never be surfaced in Architecture Specs"
    );

    // Case D: Existing brownfield `.swarm.toml` is NEVER clobbered by Feature materialization.
    let bf_dir = tmp.path().join("brownfield-repo");
    let bf_repo = hub
        .create_and_register_project(&bf_dir, Some("brownfield-repo"))
        .expect("bf repo");
    let custom_toml = "[project]\nname = \"custom-existing\"\nposture = \"brownfield\"\nproof_tier = \"standard\"\n";
    fs::write(bf_dir.join(".swarm.toml"), custom_toml).expect("write existing toml");
    git_out(&bf_dir, &["add", ".swarm.toml"]);
    git_out(&bf_dir, &["commit", "-q", "-m", "add custom config"]);
    let bf_bp = hub
        .create_blueprint(&bf_repo.id, &sample_spec("feat-x", BlueprintKind::Feature))
        .expect("bf bp");
    hub.lock_blueprint(&bf_repo.id, &bf_bp.id, true)
        .expect("bf lock");
    let bf_head_before = git_out(&bf_dir, &["rev-parse", "HEAD"]);
    let _ = hub
        .materialize_blueprint(&bf_repo.id, &bf_bp.id, true, false)
        .expect("bf mat");
    assert_eq!(
        fs::read_to_string(bf_dir.join(".swarm.toml")).unwrap(),
        custom_toml,
        "existing brownfield .swarm.toml must NEVER be overwritten"
    );
    assert!(bf_dir.join(".swarm/specs/feat-x.md").is_file());
    assert_eq!(
        git_out(&bf_dir, &["rev-parse", "HEAD"]),
        bf_head_before,
        "commit_bootstrap=false must not create a commit"
    );

    // Case E: Multi-step materialization disk-write fault rolls back cleanly and retry succeeds.
    let fault_dir = tmp.path().join("fault-mat-repo");
    let fault_repo = hub
        .create_and_register_project(&fault_dir, Some("fault-mat-repo"))
        .expect("fault repo");
    fs::write(fault_dir.join(".swarm/specs"), "blocking regular file").expect("write obstacle");
    git_out(&fault_dir, &["add", "-f", ".swarm/specs"]);
    git_out(&fault_dir, &["commit", "-q", "-m", "commit specs obstacle"]);
    assert_eq!(git_out(&fault_dir, &["status", "--porcelain"]).trim(), "");
    let fault_head_before = git_out(&fault_dir, &["rev-parse", "HEAD"]);

    let fault_bp = hub
        .create_blueprint(
            &fault_repo.id,
            &sample_spec("fault-bp", BlueprintKind::Greenfield),
        )
        .expect("fault bp");
    hub.lock_blueprint(&fault_repo.id, &fault_bp.id, true)
        .expect("lock fault bp");

    assert!(
        hub.materialize_blueprint(&fault_repo.id, &fault_bp.id, true, true)
            .is_err(),
        "materialization MUST fail when .swarm/specs is a blocking regular file"
    );
    assert_eq!(
        hub.get_blueprint(&fault_repo.id, &fault_bp.id)
            .unwrap()
            .status,
        BlueprintStatus::Locked,
        "failed materialization must leave blueprint Locked"
    );
    let fault_store = AdvisorStore::open(&fault_dir).expect("fault store");
    assert!(
        fault_store
            .list_blueprint_brief_links(Some(&fault_bp.id))
            .unwrap()
            .is_empty(),
        "failed materialization must persist 0 links"
    );
    assert!(
        fault_store.list_brief_proposals().unwrap().is_empty(),
        "failed materialization must persist 0 orphan briefs"
    );
    drop(fault_store);
    assert_eq!(
        git_out(&fault_dir, &["rev-parse", "HEAD"]),
        fault_head_before
    );
    assert_eq!(
        git_out(&fault_dir, &["status", "--porcelain"]).trim(),
        "",
        "failed materialization must leave working tree clean with no partial .swarm.toml"
    );

    git_out(&fault_dir, &["rm", ".swarm/specs"]);
    git_out(&fault_dir, &["commit", "-q", "-m", "remove specs obstacle"]);
    let retry_mat = hub
        .materialize_blueprint(&fault_repo.id, &fault_bp.id, true, true)
        .expect("retry after removing obstacle must succeed");
    assert_eq!(retry_mat.blueprint.status, BlueprintStatus::Materialized);
    assert_eq!((retry_mat.briefs.len(), retry_mat.links.len()), (3, 3));
    assert_eq!(
        AdvisorStore::open(&fault_dir)
            .unwrap()
            .list_brief_proposals()
            .unwrap()
            .len(),
        3,
        "retry must produce exactly 3 briefs with zero duplicates"
    );
    server.abort();
}
