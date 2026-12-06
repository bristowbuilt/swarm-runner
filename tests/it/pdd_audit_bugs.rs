#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration and proptest assertions fail tests explicitly"
)]

//! Audit-derived PDD invariants. Each test currently FAILS because of a real defect (not a compile error).

use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};

use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::board::MemberRecord;
use swarm_runner::core::error::CoreError;
use swarm_runner::core::pdd::{matches_simple_glob, verify_locked_spec_unchanged};
use swarm_runner::core::policy::{authorize_kill, authorize_model_switch};
use swarm_runner::core::types::{
    ChannelName, MemberName, MemberState, RoleId, Seq, WakeMode, WorkspaceMode,
};

fn seeded_runner() -> TestRunner {
    TestRunner::new_with_rng(
        Config {
            cases: 128,
            failure_persistence: None,
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &[7u8; 32]),
    )
}

fn member(name: &str, parent: Option<&str>, state: MemberState) -> MemberRecord {
    MemberRecord {
        name: MemberName::parse_any(name).unwrap(),
        role: RoleId::Builder,
        parent: parent.map(|p| MemberName::parse_any(p).unwrap()),
        model: "m".to_owned(),
        workspace_mode: WorkspaceMode::Inherit,
        workspace_path: "/repo".to_owned(),
        channels: Vec::<ChannelName>::new(),
        state,
        wake_mode: WakeMode::Mentions,
        wait_since: Seq::ZERO,
        last_read_seq: Seq::ZERO,
        last_post_seq: Seq::ZERO,
        last_error: None,
        owned_paths: Vec::new(),
    }
}

// BUG-1 (src/core/pdd.rs glob_match_slice): `**/` may start matching mid-path-segment.
// Law: a `**/<lit>` pattern matches `path` only when `<lit>` begins at a path-segment boundary
// (start of path or right after `/`). A locked `**/lock.rs` must NOT flag `unlock.rs`.
#[test]
fn inv_glob_double_star_respects_segment_boundary() {
    let mut runner = seeded_runner();
    runner
        .run(&("[a-z]{1,6}", "[a-z]{1,4}"), |(prefix, dir)| {
            // `prefix` glued onto filename => different file, not under the glob.
            let path = format!("{dir}/{prefix}lock.rs");
            prop_assert!(
                !matches_simple_glob("**/lock.rs", &path),
                "`**/lock.rs` wrongly matched {path}"
            );
            prop_assert!(
                verify_locked_spec_unchanged(
                    &["**/lock.rs".to_owned()],
                    std::slice::from_ref(&path)
                )
                .is_ok(),
                "false lock violation for {path}"
            );
            Ok(())
        })
        .unwrap();
    // Sanity: true positives still hold.
    assert!(matches_simple_glob("**/lock.rs", "lock.rs"));
    assert!(matches_simple_glob("**/lock.rs", "a/b/lock.rs"));
}

// BUG-2 (src/adapters/packs_loader.rs): profile/jig names are joined into paths unvalidated.
// Law: loader output depends only on files under `<target>/.swarm` or `<packs_root>`;
// a name that is absolute or contains `..` / separators never reads outside those roots,
// while legitimate names still load (positive control kills "read nothing" stubs).
#[test]
fn inv_packs_loader_rejects_path_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let packs = tmp.path().join("packs");
    let target = tmp.path().join("target");
    std::fs::create_dir_all(packs.join("profiles/domains")).unwrap();
    std::fs::create_dir_all(packs.join("jigs/okjig")).unwrap();
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(packs.join("profiles/domains/ok.md"), "LEGIT-DOMAIN").unwrap();
    std::fs::write(packs.join("jigs/okjig/prompt-hints.md"), "LEGIT-JIG").unwrap();
    std::fs::write(tmp.path().join("secret.md"), "TOP-SECRET").unwrap();
    std::fs::create_dir_all(tmp.path().join("evil")).unwrap();
    std::fs::write(tmp.path().join("evil/prompt-hints.md"), "TOP-SECRET").unwrap();

    let loader = PacksLoader::new(packs);

    // Positive controls: legit names load.
    assert_eq!(
        loader.load_profile_hints(&target, &["ok".to_owned()], None),
        vec!["LEGIT-DOMAIN".to_owned()]
    );
    assert_eq!(
        loader.load_jig_hints(&target, &["okjig".to_owned()]),
        vec!["LEGIT-JIG".to_owned()]
    );

    // Traversal-ish names (relative, redundant separators, `./` noise, absolute) all yield nothing.
    let abs_secret = tmp.path().join("secret").to_string_lossy().to_string();
    let abs_evil = tmp.path().join("evil").to_string_lossy().to_string();
    let mut runner = seeded_runner();
    runner
        .run(
            &(
                prop_oneof![
                    Just("../../../secret".to_owned()),
                    Just("..//..//..//secret".to_owned()),
                    Just("./../../../secret".to_owned()),
                    Just("../.././../secret".to_owned()),
                    Just(abs_secret.clone()),
                ],
                prop_oneof![
                    Just("../../evil".to_owned()),
                    Just("..//../evil".to_owned()),
                    Just("./../../evil".to_owned()),
                    Just(abs_evil.clone()),
                ],
            ),
            |(domain, jig)| {
                let h = loader.load_profile_hints(&target, std::slice::from_ref(&domain), None);
                prop_assert!(h.is_empty(), "domain {domain:?} leaked {h:?}");
                let j = loader.load_jig_hints(&target, std::slice::from_ref(&jig));
                prop_assert!(j.is_empty(), "jig {jig:?} leaked {j:?}");
                Ok(())
            },
        )
        .unwrap();
}

// BUG-3 (src/core/policy.rs): state checks run before authorization in model-switch AND kill.
// Law (authorize-before-state): an actor with no authority over `target` is always
// PermissionDenied regardless of target state; authorized actors still succeed/see state errors.
#[test]
fn inv_policy_denies_unauthorized_before_reporting_state() {
    let mut runner = seeded_runner();
    runner
        .run(
            &(
                "[a-z][a-z0-9]{1,8}",
                prop_oneof![
                    Just(MemberState::Working),
                    Just(MemberState::Waiting),
                    Just(MemberState::Killed)
                ],
            ),
            |(suffix, state)| {
                let target = member(&format!("t{suffix}"), Some("coordinator"), state);
                let outsider = MemberName::parse_any(&format!("o{suffix}")).unwrap();
                let sw = authorize_model_switch(&outsider, &target);
                prop_assert!(
                    matches!(sw, Err(CoreError::PermissionDenied { .. })),
                    "model switch, state {state:?}: expected PermissionDenied, got {sw:?}"
                );
                let kl = authorize_kill(&outsider, &target);
                prop_assert!(
                    matches!(kl, Err(CoreError::PermissionDenied { .. })),
                    "kill, state {state:?}: expected PermissionDenied, got {kl:?}"
                );
                Ok(())
            },
        )
        .unwrap();
}

// Positive controls for BUG-3: authorized actors are never PermissionDenied and succeed
// where the documented physics allow (kills "always deny" stubs).
#[test]
fn inv_policy_authorized_actors_still_succeed() {
    let coord = MemberName::coordinator();
    let waiting = member("worker", Some("lead"), MemberState::Waiting);
    let working = member("worker", Some("lead"), MemberState::Working);
    let killed = member("worker", Some("lead"), MemberState::Killed);
    let parent = MemberName::parse_any("lead").unwrap();
    let me = MemberName::parse_any("worker").unwrap();

    // Model switch: coordinator/parent/self OK on an idle target; self OK even while working.
    assert!(authorize_model_switch(&coord, &waiting).is_ok());
    assert!(authorize_model_switch(&parent, &waiting).is_ok());
    assert!(authorize_model_switch(&me, &waiting).is_ok());
    assert!(authorize_model_switch(&me, &working).is_ok());
    // Authorized-but-blocked actors get a state error, never PermissionDenied.
    for actor in [&coord, &parent] {
        let r = authorize_model_switch(actor, &working);
        assert!(
            !matches!(r, Err(CoreError::PermissionDenied { .. })),
            "{r:?}"
        );
    }
    assert!(matches!(
        authorize_model_switch(&coord, &killed),
        Err(CoreError::MemberKilled { .. })
    ));

    // Kill: coordinator and parent may kill; killed target reports MemberKilled to them.
    assert!(authorize_kill(&coord, &waiting).is_ok());
    assert!(authorize_kill(&parent, &working).is_ok());
    assert!(matches!(
        authorize_kill(&coord, &killed),
        Err(CoreError::MemberKilled { .. })
    ));
}
