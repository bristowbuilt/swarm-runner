//! PDD Layer 1 proof suite for Ticket T1 (`campaign-t1-blueprint-workshop-t1-core-do`):
//! Blueprint Workshop Core Domain, SQLite Store, Project Init & Fresh `.swarm.toml` Reload.
//!
//! - INV-T1.1: `validate_blueprint_spec` & `validate_new_project_name` properties + edge rejections.
//! - INV-T1.2: `render_blueprint_toml` determinism & `ProjectConfig` round-trip, markdown, synthesis.
//! - INV-T1.3: Blueprint state-machine guards across seeded proptest combinations.
//! - INV-T1.4: Read-only ACP allowlist, `RepoLeversSummary` specs/greenfield, and prompt builders.
//! - INV-T1.5: `init_greenfield_project` (happy path, reject non-empty/git, rollback) & Hub create.
//! - INV-T1.6: `AdvisorStore` blueprint CRUD, challenges, atomic materialization across cold reopen.
//! - INV-T1.7: `broker_checks` fresh `.swarm.toml` reload after open + malformed-TOML fallback.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap for explicit counterexample diagnostics"
)]

#[path = "pdd_t1_blueprints_fixtures.rs"]
mod fixtures;

use std::fs;
use std::sync::Arc;

use proptest::prelude::*;
use tempfile::TempDir;

use fixtures::{
    NoopExecutor, finding, git_out, init_plain_git_repo, link, runner, s, sample_spec, ticket,
    valid_spec_strat,
};
use swarm_runner::adapters::broker::SwarmBroker;
use swarm_runner::adapters::config::{ModelsConfig, ProjectConfig};
use swarm_runner::adapters::hub::{AdvisorStore, HubError, SwarmHub};
use swarm_runner::adapters::jigs::CheckStatus;
use swarm_runner::adapters::project_init::{ProjectInitError, init_greenfield_project};
use swarm_runner::core::advisor::{
    DiscoveredSpecLever, RepoLeversSummary, format_repo_levers_context,
    is_read_only_acp_tool_allowed as acp_ok,
};
use swarm_runner::core::blueprint::{
    BlueprintChallengeRound, BlueprintKind, BlueprintStatus, ChallengeSeverity, ChallengeVerdict,
    can_challenge_blueprint, can_dismiss_blueprint, can_edit_blueprint, can_lock_blueprint,
    can_materialize_blueprint, render_blueprint_markdown, render_blueprint_toml,
    synthesize_blueprint_briefs, validate_blueprint_spec, validate_new_project_name,
};
use swarm_runner::core::blueprint_prompts::{
    BLUEPRINT_WORKSHOP_ADVISOR_RULE, format_address_blueprint_findings_prompt,
    format_architecture_challenger_prompt,
};
use swarm_runner::core::checks::FindingKind;
use swarm_runner::core::types::{MemberName, RepoPosture};

#[test]
fn inv_t1_1_blueprint_validation_and_project_name_properties() {
    runner(48, 0x7101_0001)
        .run(&valid_spec_strat(), |sp| {
            prop_assert!(validate_blueprint_spec(&sp).is_ok());
            prop_assert!(validate_new_project_name(&sp.slug).is_ok());
            Ok(())
        })
        .expect("proptest valid specs");

    let mut cyc_l = sample_spec("cyclic-layers", BlueprintKind::Greenfield);
    cyc_l.rules.allowed_edges = vec![[s("core"), s("adapters")], [s("adapters"), s("core")]];
    assert!(validate_blueprint_spec(&cyc_l).is_err());

    let mut cyc_t = sample_spec("cyclic-tickets", BlueprintKind::Feature);
    cyc_t.tickets[0].depends_on = vec![s("t2")];
    cyc_t.tickets[1].depends_on = vec![s("t1")];
    assert!(validate_blueprint_spec(&cyc_t).is_err());

    let mut back_w = sample_spec("backward-wave", BlueprintKind::Feature);
    back_w.tickets[0].depends_on = vec![s("t3")];
    assert!(validate_blueprint_spec(&back_w).is_err());

    let mut unk = sample_spec("unknown-dep", BlueprintKind::Feature);
    unk.tickets[2].depends_on = vec![s("t99")];
    assert!(validate_blueprint_spec(&unk).is_err());

    let mut ov = sample_spec("overlap-wave", BlueprintKind::Feature);
    ov.tickets[0].owned_paths = vec![s("src/core/**")];
    ov.tickets[1].owned_paths = vec![s("src/core/ledger.rs")];
    ov.tickets[1].depends_on.clear();
    assert!(validate_blueprint_spec(&ov).is_err());
    ov.tickets[1].depends_on = vec![s("t1")];
    assert!(validate_blueprint_spec(&ov).is_ok());

    for bad in ["", "Upper", "-lead", "bad/slash", "a..b", &"a".repeat(49)] {
        let mut sp = sample_spec("ok", BlueprintKind::Feature);
        sp.slug = s(bad);
        assert!(validate_blueprint_spec(&sp).is_err(), "slug '{bad}'");
    }
    let mut bad_jig = sample_spec("bad-jig", BlueprintKind::Feature);
    bad_jig.rules.jigs = vec![s("../escape")];
    assert!(validate_blueprint_spec(&bad_jig).is_err());

    let mut no_tk = sample_spec("no-tk", BlueprintKind::Feature);
    no_tk.tickets.clear();
    assert!(validate_blueprint_spec(&no_tk).is_err());

    let mut many = sample_spec("many", BlueprintKind::Feature);
    many.tickets = (1..=17)
        .map(|i| ticket(&format!("t{i}"), 1, &format!("src/f{i}.rs"), &[]))
        .collect();
    assert!(validate_blueprint_spec(&many).is_err());

    let mut w0 = sample_spec("w0", BlueprintKind::Feature);
    w0.tickets[0].wave = 0;
    assert!(validate_blueprint_spec(&w0).is_err());

    for bad in ["", "   ", "..", "../foo", "a/b", r"a\b", ".hidden", "a\0b"] {
        assert!(validate_new_project_name(bad).is_err(), "name '{bad}'");
    }
}

#[test]
fn inv_t1_2_render_toml_roundtrip_markdown_and_brief_synthesis() {
    runner(48, 0x7102_0002)
        .run(&valid_spec_strat(), |sp| {
            let toml_out = render_blueprint_toml(&sp);
            prop_assert_eq!(&toml_out, &render_blueprint_toml(&sp));
            let cfg: ProjectConfig = toml::from_str(&toml_out)
                .map_err(|e| TestCaseError::fail(format!("bad TOML:\n{toml_out}\n{e}")))?;
            if sp.kind == BlueprintKind::Greenfield {
                prop_assert_eq!(cfg.project.posture, RepoPosture::Greenfield);
            }
            prop_assert_eq!(cfg.project.proof_tier, sp.rules.proof_tier);
            prop_assert_eq!(cfg.boundaries.layers.len(), sp.rules.layers.len());
            prop_assert_eq!(cfg.blast_radius.max_file_lines, sp.rules.max_file_lines);
            prop_assert_eq!(
                cfg.blast_radius.max_files_per_worker,
                sp.rules.max_files_per_worker
            );
            Ok(())
        })
        .expect("proptest render_blueprint_toml");

    let sp = sample_spec("ledger-v1", BlueprintKind::Greenfield);
    let md = render_blueprint_markdown(&sp);
    for needle in [
        &sp.title,
        &sp.problem,
        &sp.architecture_overview,
        &sp.verification_plan,
    ] {
        assert!(md.contains(needle), "markdown missing {needle:?}");
    }
    let emb = synthesize_blueprint_briefs(&sp, true);
    let plain = synthesize_blueprint_briefs(&sp, false);
    assert_eq!(emb.len(), sp.tickets.len());
    assert!(emb.windows(2).all(|w| w[0].wave <= w[1].wave));
    assert!(emb[0].goal.contains(".swarm.toml"));
    assert!(emb[0].goal.contains(".swarm/specs/ledger-v1.md"));
    assert!(!plain[0].goal.contains("[boundaries]"));
    assert_eq!(emb[2].depends_on_keys, vec![s("t1")]);
}

#[test]
fn inv_t1_3_blueprint_state_machine_invariants() {
    use BlueprintStatus::{Challenging, Dismissed, Draft, Locked, Materialized};
    use ChallengeSeverity::{Blocker, Major, Minor};
    use ChallengeVerdict::{Pass, Reject, Revise};

    let st_s = prop_oneof![
        Just(Draft),
        Just(Challenging),
        Just(Locked),
        Just(Materialized),
        Just(Dismissed)
    ];
    let vd_s = prop_oneof![Just(Pass), Just(Revise), Just(Reject)];
    let sv_s = prop_oneof![Just(Blocker), Just(Major), Just(Minor)];
    let strat = (
        st_s,
        prop::option::of((vd_s, prop::collection::vec(sv_s, 0..=4))),
        any::<bool>(),
    );

    runner(96, 0x7103_0003)
        .run(&strat, |(st, mr, force)| {
            prop_assert_eq!(can_edit_blueprint(st), st == Draft);
            prop_assert_eq!(can_challenge_blueprint(st), st == Draft);
            prop_assert_eq!(can_materialize_blueprint(st), st == Locked);
            prop_assert_eq!(
                can_dismiss_blueprint(st),
                matches!(st, Draft | Locked | Dismissed)
            );

            let rnd = mr.map(|(verdict, sevs)| BlueprintChallengeRound {
                round: 1,
                model: s("reviewer"),
                verdict,
                summary: s("summary"),
                findings: sevs.into_iter().map(|sv| finding(sv, "f")).collect(),
                created_at_utc: s("2026-12-13T00:00:00Z"),
            });
            let ok = st == Draft
                && (force
                    || rnd.as_ref().is_some_and(|r| {
                        r.verdict != Reject && !r.findings.iter().any(|f| f.severity == Blocker)
                    }));
            prop_assert_eq!(can_lock_blueprint(st, rnd.as_ref(), force).is_ok(), ok);
            Ok(())
        })
        .expect("proptest state machine");
}

#[test]
fn inv_t1_4_acp_allowlist_repo_levers_and_prompt_builders() {
    let tools = [
        "propose_blueprint",
        "update_blueprint",
        "get_blueprint",
        "challenge_blueprint",
        "submit_blueprint_challenge",
    ];
    for tool in tools {
        let p = format!("mcp_swarm_{tool}");
        let rp = format!("Run mcp_swarm_{tool}");
        let bad = format!("write_file {tool}");
        assert!(acp_ok(None, Some(tool)) && acp_ok(Some("other"), Some(&p)));
        assert!(acp_ok(Some("other"), Some(&rp)) && !acp_ok(Some("other"), Some(&bad)));
    }
    assert!(!acp_ok(Some("edit"), Some("src/lib.rs")));
    assert!(!acp_ok(Some("execute"), Some("git commit -m x")));
    assert!(!acp_ok(Some("execute"), Some("rm -rf /tmp/x")));

    let empty = RepoLeversSummary::default();
    assert!(empty.is_empty() && format_repo_levers_context(&empty).is_empty());

    let lev = RepoLeversSummary {
        specs: vec![DiscoveredSpecLever {
            slug: s("ledger-v1"),
            path: s(".swarm/specs/ledger-v1.md"),
            title: s("Ledger Engine Blueprint"),
        }],
        is_greenfield_empty: true,
        ..RepoLeversSummary::default()
    };
    let ctx = format_repo_levers_context(&lev);
    assert!(!lev.is_empty() && ctx.contains(".swarm/specs/ledger-v1.md"));
    assert!(ctx.to_ascii_lowercase().contains("greenfield"));

    assert!(!BLUEPRINT_WORKSHOP_ADVISOR_RULE.trim().is_empty());
    let sp = sample_spec("ledger-v1", BlueprintKind::Greenfield);
    let ch = format_architecture_challenger_prompt("demo", &sp, &[], None);
    assert!(ch.contains(&sp.title) && ch.contains("submit_blueprint_challenge"));
    let rnd = BlueprintChallengeRound {
        round: 1,
        model: s("reviewer"),
        verdict: ChallengeVerdict::Revise,
        summary: s("Tighten tx"),
        findings: vec![finding(ChallengeSeverity::Blocker, "Missing atomic tx")],
        created_at_utc: s("2026-12-13T00:00:00Z"),
    };
    let addr = format_address_blueprint_findings_prompt("bp-12345678", &sp, &rnd, Some("Lean"));
    assert!(addr.contains("bp-12345678") && addr.contains("Missing atomic tx"));
    assert!(addr.contains("update_blueprint"));
}

#[test]
fn inv_t1_5_project_init_and_hub_create_register() {
    let tmp = TempDir::new().expect("tempdir");
    let target = tmp.path().join("my-new-app");
    let init = init_greenfield_project(&target, Some("my-new-app")).expect("init");
    assert_eq!(init.name, "my-new-app");
    assert!(target.join(".git").exists() && target.join("README.md").is_file());
    assert!(target.join(".swarm/advisor.md").is_file());
    let gi = fs::read_to_string(target.join(".gitignore")).expect(".gitignore");
    for pat in [".swarm/runs/", ".swarm/mechanics/", ".swarm/advisor.db*"] {
        assert!(gi.contains(pat), ".gitignore missing {pat}");
    }
    assert!(!git_out(&target, &["rev-parse", "HEAD"]).trim().is_empty());
    assert!(
        git_out(&target, &["status", "--porcelain"])
            .trim()
            .is_empty()
    );

    let ne = tmp.path().join("existing-files");
    fs::create_dir_all(&ne).expect("mkdir");
    fs::write(ne.join("keep.txt"), "precious").expect("write");
    let err = init_greenfield_project(&ne, None).expect_err("reject non-empty");
    assert!(matches!(err, ProjectInitError::DirectoryNotEmpty(_)));
    assert_eq!(
        fs::read_to_string(ne.join("keep.txt")).expect("read"),
        "precious"
    );

    assert!(init_greenfield_project(&target, None).is_err());
    let orphan = tmp.path().join("should-not-exist");
    assert!(init_greenfield_project(&orphan, Some("../bad")).is_err() && !orphan.exists());

    let hub = SwarmHub::open(tmp.path().join("hub-home"), Arc::new(NoopExecutor)).expect("hub");
    let hp = tmp.path().join("hub-created-app");
    let reg = hub
        .create_and_register_project(&hp, Some("hub-created-app"))
        .expect("reg");
    assert_eq!(reg.name, "hub-created-app");
    assert!(hub.get_repo(&reg.id).is_ok() && hp.join(".git").exists());
}

#[test]
fn inv_t1_6_store_blueprint_crud_challenges_and_materialization_survive_reopen() {
    use BlueprintStatus::{Dismissed, Draft, Locked, Materialized};
    let tmp = TempDir::new().expect("tempdir");
    let sp1 = sample_spec("store-spec", BlueprintKind::Greenfield);
    let mut sp2 = sp1.clone();
    sp2.summary = s("Updated summary.");

    let (bp_id, second_id) = {
        let st = AdvisorStore::open(tmp.path()).expect("open");
        let bp = st.create_blueprint(&sp1).expect("create");
        assert_eq!((bp.status, bp.revision), (Draft, 1));
        let upd = st.update_blueprint_spec(&bp.id, &sp2).expect("update");
        assert_eq!(
            (upd.revision, upd.spec.summary.as_str()),
            (2, "Updated summary.")
        );

        let f = [finding(ChallengeSeverity::Blocker, "Missing edge")];
        let r1 = st
            .record_blueprint_challenge(&bp.id, "rev", ChallengeVerdict::Revise, "Fix", &f)
            .expect("r1");
        let r2 = st
            .record_blueprint_challenge(&bp.id, "rev", ChallengeVerdict::Pass, "Ok", &[])
            .expect("r2");
        assert_eq!((r1.challenges.len(), r1.challenges[0].round), (1, 1));
        assert_eq!((r2.challenges.len(), r2.challenges[1].round), (2, 2));

        assert!(
            st.transition_blueprint_status(&bp.id, Locked, Draft)
                .is_err()
        );
        let lkd = st
            .transition_blueprint_status(&bp.id, Draft, Locked)
            .expect("lock");
        assert_eq!(lkd.status, Locked);
        assert!(st.update_blueprint_spec(&bp.id, &sp1).is_err());

        let links = vec![
            link(&bp.id, "brief-1", "t1", 1, &[]),
            link(&bp.id, "brief-2", "t3", 2, &["brief-1"]),
        ];
        let files = vec![s(".swarm.toml"), s(".swarm/specs/store-spec.md")];
        let mat = st
            .record_blueprint_materialization(&bp.id, &links, &files)
            .expect("mat");
        assert_eq!(mat.status, Materialized);
        assert_eq!(
            (&mat.materialized_links, &mat.applied_files),
            (&links, &files)
        );
        assert!(st.dismiss_blueprint(&bp.id).is_err());

        let b2 = st.create_blueprint(&sp1).expect("second");
        assert_eq!(st.dismiss_blueprint(&b2.id).expect("d1").status, Dismissed);
        assert_eq!(st.dismiss_blueprint(&b2.id).expect("d2").status, Dismissed);
        (bp.id, b2.id)
    };

    let st = AdvisorStore::open(tmp.path()).expect("reopen");
    let got = st.get_blueprint(&bp_id).expect("get");
    assert_eq!(
        (got.status, got.revision, got.challenges.len()),
        (Materialized, 2, 2)
    );
    assert_eq!(
        got.materialized_links[1].depends_on_brief_ids,
        vec![s("brief-1")]
    );
    assert_eq!(
        got.applied_files,
        vec![s(".swarm.toml"), s(".swarm/specs/store-spec.md")]
    );
    assert_eq!(st.list_blueprints().expect("list").len(), 2);
    assert_eq!(
        st.list_blueprint_brief_links(Some(&bp_id))
            .expect("links")
            .len(),
        2
    );
    assert_eq!(st.get_blueprint(&second_id).expect("b2").status, Dismissed);
    assert!(matches!(
        st.get_blueprint("bp-missing"),
        Err(HubError::BlueprintNotFound(_))
    ));
}

#[test]
fn inv_t1_7_broker_checks_reloads_swarm_toml_fresh_after_open() {
    let tmp = TempDir::new().expect("tempdir");
    let (repo_dir, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    fs::create_dir_all(repo_dir.join("src/core")).expect("mkdir");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    fs::write(
        repo_dir.join("src/core/bad.rs"),
        "use std::fs;\npub fn x() {}\n",
    )
    .expect("bad");
    init_plain_git_repo(&repo_dir);

    let (broker, _tok) = SwarmBroker::open_in_memory_with_models_config(
        repo_dir.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("open broker");
    let coord = MemberName::coordinator();
    let before = broker
        .run_checks(&coord, None, false, None)
        .expect("before");
    assert_eq!(before.status, CheckStatus::Pass);

    let cfg = "[project]\nname = \"reload\"\nposture = \"greenfield\"\nproof_tier = \"standard\"\n\n[boundaries]\nlayers = [{ name = \"core\", paths = [\"src/core/**\"], pure = true }]\nforbidden_core_imports = [\"std::fs\"]\n";
    fs::write(repo_dir.join(".swarm.toml"), cfg).expect("write .swarm.toml");
    let after = broker.run_checks(&coord, None, false, None).expect("after");
    assert_eq!(after.status, CheckStatus::CodeFailure);
    let has_impure = after
        .static_findings
        .iter()
        .any(|f| f.kind == FindingKind::ImpureCoreImport && f.path.ends_with("src/core/bad.rs"));
    assert!(
        has_impure,
        "expected ImpureCoreImport, got: {:?}",
        after.static_findings
    );

    fs::write(repo_dir.join(".swarm.toml"), "[[[invalid toml").expect("corrupt");
    let fallback = broker
        .run_checks(&coord, None, false, None)
        .expect("fallback");
    assert_eq!(fallback.status, CheckStatus::Pass);
}
