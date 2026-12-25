use proptest::prelude::*;
use swarm_core::config::ChecksConfig;
use swarm_core::error::CoreError;
use swarm_core::paths::{
    is_code_tree_excluded, matches_owned_path, normalize_repo_path, paths_overlap,
    protected_check_paths, verify_builder_paths, verify_owned_paths, verify_protected_check_paths,
};
use swarm_core::ports::{ConfigLayer, DriverKind, EffectiveConfig, merge_config_layers};
use swarm_core::spec::check_non_hollow_test_source;
use swarm_core::ticket::{MAX_BATCH_TICKETS, TicketDag, TicketState, compose_ticket_prompt};
use swarm_core::types::{Rigour, RoleId, SandboxMode};

use crate::support::{R, ticket};

const REPO_SWARM_TOML: &str = include_str!("../../../../.swarm.toml");

#[test]
fn glob_overlap_handles_mid_segment_wildcards() {
    assert!(paths_overlap(
        "crates/swarm-*/**",
        "crates/swarm-core/src/lib.rs"
    ));
    assert!(paths_overlap("src/a*.rs", "src/ab.rs"));
    assert!(paths_overlap("src/a*.rs", "src/*b.rs"));
    assert!(paths_overlap("src/**/mod.rs", "src/x/y/mod.rs"));
    assert!(paths_overlap("src/core", "src/core/inner.rs"));
    assert!(!paths_overlap("src/a*.rs", "src/b.rs"));
    assert!(!paths_overlap("crates/swarm-*/**", "crates/other/lib.rs"));
    assert!(!paths_overlap("src/a.rs", "src/ab.rs"));
}

#[test]
fn repo_paths_normalize_dots_and_double_slashes() {
    assert_eq!(
        normalize_repo_path("./src//a/./b.rs").as_deref(),
        Some("src/a/b.rs")
    );
    assert_eq!(
        normalize_repo_path("src\\win.rs").as_deref(),
        Some("src/win.rs")
    );
    for bad in ["", ".", "/etc/passwd", "C:/x", "a/../b", "a\0b"] {
        assert_eq!(normalize_repo_path(bad), None, "{bad:?} must be rejected");
    }
    assert!(paths_overlap("./src//core.rs", "src/core.rs"));
}

#[test]
fn owned_paths_protect_swarm_config_and_locked_specs() {
    let owned = |p: &[&str]| p.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert!(verify_owned_paths(&owned(&[".swarm/jigs/rust/check"]), &owned(&["**"])).is_err());
    assert!(verify_owned_paths(&owned(&[".swarm.toml"]), &owned(&["**"])).is_err());
    for sneaky in [".SWARM.TOML", ".Swarm/formal/a.tla", ".sWaRm/jigs/x"] {
        assert!(
            verify_owned_paths(&owned(&[sneaky]), &owned(&["**"])).is_err(),
            "{sneaky}"
        );
    }
    assert!(
        verify_owned_paths(
            &owned(&[".Swarm/formal/a.tla"]),
            &owned(&[".swarm/formal/**"])
        )
        .is_err()
    );
    assert!(
        verify_owned_paths(
            &owned(&[".swarm/formal/Spec.tla"]),
            &owned(&[".swarm/formal/**"])
        )
        .is_ok()
    );
    assert!(is_code_tree_excluded(".swarm/formal/Spec.tla"));
    assert!(is_code_tree_excluded(".swarm/bench/hotpath/bench"));
    assert!(!is_code_tree_excluded("src/lib.rs"));

    let ok = verify_builder_paths(
        &owned(&["src/a.rs"]),
        &owned(&["src/**", "tests/**"]),
        &owned(&["tests/t1_spec.rs"]),
    );
    assert!(ok.is_ok());
    let errors = verify_builder_paths(
        &owned(&["src/a.rs", "./tests//t1_spec.rs"]),
        &owned(&["src/**", "tests/**"]),
        &owned(&["tests/t1_spec.rs"]),
    )
    .err()
    .unwrap_or_default();
    assert_eq!(errors.len(), 1);
    assert!(
        matches!(&errors[0], CoreError::OwnedPathViolation { path, .. } if path == "tests/t1_spec.rs")
    );
}

#[test]
fn protected_check_paths_fences_base_scripts_but_not_manifests_or_dirs() {
    let w = |line: &str| {
        line.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let checks = ChecksConfig {
        fast: vec![
            w("python3 -B ./scripts/verify_contract.py --base {base_sha}"),
            w("cargo test --manifest-path Cargo.toml"),
            w("cargo test --test contract_and_ios_acceptance -- --test arg"),
        ],
        full: vec![
            w("sh scripts/verify_contract.py"),
            w("sh tools/gate.sh Package.swift ios/Package.swift Makefile"),
            w("xcodebuild -project ios/App.xcodeproj/project.pbxproj tests"),
            w("cargo nextest run --test=my_harness"),
            w("cargo +nightly test --test=root_suite"),
            w("cargo nextest run --test nested_h"),
            w("cargo clippy --test unguarded"),
        ],
    };
    let base = w(concat!(
        "Cargo.toml Package.swift ios/Package.swift Makefile ios/App.xcodeproj/project.pbxproj ",
        "scripts/verify_contract.py tools/gate.sh tests/smoke.rs ",
        "crates/api/tests/contract_and_ios_acceptance.rs crates/b/tests/nested_h.rs ",
        "tests/my_harness.rs tests/root_suite.rs tests/arg.rs tests/unguarded.rs",
    ));
    let protected = protected_check_paths(&checks, &base);
    let expected = w(concat!(
        "crates/api/tests/contract_and_ios_acceptance.rs crates/b/tests/nested_h.rs ",
        "scripts/verify_contract.py tests/my_harness.rs tests/root_suite.rs tools/gate.sh",
    ));
    assert_eq!(protected, expected);
    assert!(
        verify_protected_check_paths(
            &w("src/lib.rs Cargo.toml tests/arg.rs tests/unguarded.rs"),
            &protected,
        )
        .is_ok()
    );
    assert!(verify_protected_check_paths(&w("tests/my_harness.rs"), &protected).is_err());
    let errs = verify_protected_check_paths(&w("./Scripts/VERIFY_CONTRACT.py"), &protected)
        .err()
        .unwrap_or_default();
    assert!(matches!(
        errs.as_slice(),
        [CoreError::OwnedPathViolation { path, reason }]
            if path == "Scripts/VERIFY_CONTRACT.py"
                && reason == "cannot modify protected [checks] file from base commit"
    ));
}

#[test]
fn anti_hollow_check_ignores_comments_and_constant_assertions() {
    for real in [
        "#[test] fn f() { assert_eq!(add(1, 2), 3); }",
        "#[test] fn f() { assert!(is_valid(&input)); }",
        "#[test] fn f() { assert_eq!(parse(\"1\"), Ok(1)); }",
        "#[test] fn f() { assert_ne!(x, 0, \"nonzero\"); }",
        "#[test] fn f() { assert_eq!(2, compute()); }",
        "fn f<'a>(s: &'a str) { let c = 'x'; assert_eq!(s.len(), LEN); }",
    ] {
        assert!(
            check_non_hollow_test_source("tests/a.rs", real).is_ok(),
            "{real:?}"
        );
    }
    let ts = "test('adds', () => { expect(add(1, 2)).toBe(3); });";
    assert!(check_non_hollow_test_source("tests/a.test.ts", ts).is_ok());
    let ts_hollow = "test('adds', () => { const s = 'expect(add(1, 2))'; });";
    assert!(check_non_hollow_test_source("tests/a.test.ts", ts_hollow).is_err());
    for hollow in [
        "#[test] fn f() { let _ = \"assert\"; }",
        "#[test] fn f() { let _ = \"esc \\\" assert!(x)\"; }",
        "#[test] fn f() { let _ = r#\"assert_eq!(a, b)\"#; }",
        "#[test] fn f() { let _ = '\\''; let _ = b\"assert\"; }",
        "#[test] fn f() { assert_eq!(2, 2); }",
        "#[test] fn f() { assert_eq!(false, false); }",
        "#[test] fn f() { assert!(1 == 1); }",
        "#[test] fn f() { assert_ne!(1, 2); }",
        "#[test] fn f() { debug_assert_eq!(MAX_LEN, 3, \"msg {}\", x); }",
        "#[test] fn f() { assert_eq!(\"a\", \"b\"); assert!(!false); }",
        "fn f() {}",
        "#[test] fn f() { assert!(true); }",
        "#[test] fn f() { assert!(false); }",
        "#[test] fn f() { assert!(false, \"todo\"); }",
        "#[test] fn f() { // assert_eq!(add(1, 2), 3);\n }",
        "#[test] fn f() { /* assert!(x == y) */ }",
    ] {
        assert!(
            check_non_hollow_test_source("tests/a.rs", hollow).is_err(),
            "{hollow:?}"
        );
    }
}

#[test]
fn anti_hollow_check_understands_xctest_and_swift_testing() {
    for real in [
        "func testAdd() { XCTAssertEqual(result, 42) }",
        "func testAdd() { XCTAssertEqual(foo(1), 42) }",
        "func testThrows() { XCTAssertThrowsError(try decode(raw)) }",
        "func testNil() { XCTAssertNil(cache.lookup(key)) }",
        "func testUnwrap() throws { let _ = try XCTUnwrap(cache.lookup(key)) }",
        "func testGuard() { guard case .ok = r else { XCTFail(\"bad\"); return } }",
        "@Test func record() { do { try run() } catch { Issue.record(error) } }",
        "@Test func boolFlag() { #expect(Bool(isValid)) }",
        "@Test func body() { #expect(msg.body == \"hi\") }",
        "@Test func first() throws { let id = try #require(items.first?.id == 1) }",
        "@Test func throwing() { #expect(throws: DecodeError.self) { try decode(raw) } }",
    ] {
        assert!(
            check_non_hollow_test_source("Tests/AppTests/a.swift", real).is_ok(),
            "{real:?}"
        );
    }
    for hollow in [
        "func testA() { XCTAssert(true) }",
        "func testA() { XCTAssertTrue(true) }",
        "func testA() { XCTAssertTrue(Bool(true)) }",
        "func testA() { XCTAssertFalse(false) }",
        "func testA() { XCTAssertEqual(1, 1) }",
        "func testA() { XCTAssertNotEqual(1, 2, \"msg\") }",
        "func testA() { XCTAssertNil(nil) }",
        "func testA() throws { let _ = try XCTUnwrap(nil) }",
        "func testTodo() { XCTFail(\"todo\") }",
        "final class T: XCTestCase { func testTodo() { XCTFail(\"todo\") } }",
        "@Test func todo() { Issue.record(\"todo\") }",
        "@Test func a() { #expect(true) }",
        "@Test func a() { #expect(Bool(true)) }",
        "@Test func a() { #expect(Bool(false)) }",
        "@Test func a() { #expect(1 == 1) }",
        "@Test func a() throws { try #require(true) }",
        "@Test func a() { let _ = \"#expect(x == y)\" }",
        "@Test func a() { // #expect(add(1, 2) == 3)\n }",
        "func testA() { /* XCTAssertEqual(add(1, 2), 3) */ }",
    ] {
        assert!(
            check_non_hollow_test_source("Tests/AppTests/a.swift", hollow).is_err(),
            "{hollow:?}"
        );
    }
    // `#` still comments out Python and shell assertions.
    let py = "def test_a():\n    # assert add(1, 2) == 3\n    pass\n";
    assert!(check_non_hollow_test_source("tests/test_a.py", py).is_err());
    let py_real = "def test_a():\n    assert add(1, 2) == 3  # sum\n";
    assert!(check_non_hollow_test_source("tests/test_a.py", py_real).is_ok());
}

#[test]
fn dag_rejects_cycles_unknown_deps_oversize_and_parallel_overlaps() -> R {
    assert!(matches!(
        TicketDag::new(vec![ticket("t1", &["src/a.rs"], &["missing"])?]),
        Err(CoreError::UnknownTicket(_))
    ));
    assert!(matches!(
        TicketDag::new(vec![
            ticket("t1", &["src/a.rs"], &["t2"])?,
            ticket("t2", &["src/b.rs"], &["t1"])?
        ]),
        Err(CoreError::CyclicDependency { .. })
    ));
    let too_many = (0..=MAX_BATCH_TICKETS)
        .map(|i| ticket(&format!("t{i}"), &[&format!("src/f{i}.rs")], &[]))
        .collect::<Result<Vec<_>, _>>()?;
    assert!(matches!(
        TicketDag::new(too_many),
        Err(CoreError::InvalidConfig(_))
    ));
    assert!(matches!(
        TicketDag::new(vec![ticket("t1", &[], &[])?]),
        Err(CoreError::InvalidConfig(_))
    ));
    assert!(matches!(
        TicketDag::new(vec![
            ticket("t1", &["crates/swarm-*/**"], &[])?,
            ticket("t2", &["crates/swarm-core/src/lib.rs"], &[])?
        ]),
        Err(CoreError::PathOverlap { .. })
    ));
    TicketDag::new(vec![
        ticket("t1", &["src/core/**"], &[])?,
        ticket("t2", &["src/core/mod.rs"], &["t1"])?,
    ])?;

    // A finished ticket can no longer run in parallel, so appended fix-ups may reuse its paths.
    let mut merged = ticket("t1", &["src/core.rs"], &[])?;
    merged.state = TicketState::Merged;
    TicketDag::new(vec![merged, ticket("fix-1", &["src/core.rs"], &[])?])?;
    Ok(())
}

#[test]
fn ticket_prompt_is_scoped_to_ticket_and_direct_deps() -> R {
    let t2 = ticket("t2", &["src/b.rs"], &["t1"])?;
    let all = vec![
        ticket("t1", &["src/a.rs"], &[])?,
        t2.clone(),
        ticket("t3", &["src/c.rs"], &[])?,
    ];
    let prompt = compose_ticket_prompt(&t2, &all);
    assert!(prompt.contains("Goal for t2") && prompt.contains("Title t1"));
    assert!(!prompt.contains("Goal for t1") && !prompt.contains("t3"));
    Ok(())
}

#[test]
fn repo_swarm_toml_parses_and_merges_over_global_layer() -> R {
    let repo: ConfigLayer = toml::from_str(REPO_SWARM_TOML)?;
    let global: ConfigLayer = toml::from_str(
        r#"
        [project]
        rigour = "fast"
        jigs = ["python"]

        [sandbox]
        mode = "off"
        extra_writable_caches = ["~/.cargo"]

        [budget]
        max_cost_usd = 12.5
        max_turns_per_worker = 50

        [ratchet]
        exclude_dirs = ["vendor"]

        [models.default]
        driver = "claude_cli"
        provider = "claude"
        model = "sonnet"

        [models.roles.verifier]
        driver = "codex_cli"
        provider = "codex"
        model = "gpt-5.4"
        command = ["codex", "exec"]
        "#,
    )?;
    let merged = merge_config_layers(&EffectiveConfig::default(), &global, &repo)?;
    assert_eq!(merged.rigour, Rigour::Standard);
    assert_eq!(merged.jigs, vec!["rust"]);
    assert_eq!(merged.sandbox_mode, SandboxMode::Enforced);
    assert_eq!(merged.extra_writable_caches, vec!["~/.cargo"]);
    assert_eq!(merged.budget.max_cost_usd, Some(12.5));
    assert_eq!(merged.budget.max_turns_per_worker, 40);
    assert_eq!(merged.ratchet.max_file_lines, 800);
    assert!(merged.ratchet.exclude_dirs.iter().any(|d| d == "vendor"));
    assert!(merged.ratchet.exclude_dirs.iter().any(|d| d == "target"));
    let verifier = merged
        .role_models
        .get(&RoleId::Verifier)
        .ok_or("verifier model")?;
    assert_eq!(verifier.driver, DriverKind::CodexCli);
    assert_eq!(
        verifier.command,
        Some(vec!["codex".to_owned(), "exec".to_owned()])
    );
    assert_eq!(
        merged.default_model.map(|m| m.model).as_deref(),
        Some("sonnet")
    );
    Ok(())
}

#[test]
fn untrusted_repo_layer_cannot_weaken_sandbox_or_set_driver_commands() -> R {
    let base = EffectiveConfig::default();
    let none = ConfigLayer::default();
    for risky in [
        "[sandbox]\nmode = \"off\"\n",
        "[sandbox]\nextra_writable_caches = [\"~/.ssh\"]\n",
        "[models.default]\ndriver = \"claude_cli\"\nprovider = \"claude\"\nmodel = \"m\"\ncommand = [\"sh\"]\n",
        "[models.roles.builder]\ndriver = \"pi_rpc\"\nprovider = \"pi\"\nmodel = \"m\"\ncommand = [\"sh\"]\n",
    ] {
        let layer: ConfigLayer = toml::from_str(risky)?;
        assert!(
            matches!(
                merge_config_layers(&base, &none, &layer),
                Err(CoreError::InvalidConfig(_))
            ),
            "repo {risky:?} must be rejected"
        );
        merge_config_layers(&base, &layer, &none)?;
    }
    let benign: ConfigLayer = toml::from_str(
        "[sandbox]\nmode = \"enforced\"\nextra_writable_caches = []\n\n[models.default]\ndriver = \"acp\"\nprovider = \"x\"\nmodel = \"m\"\n",
    )?;
    let merged = merge_config_layers(&base, &none, &benign)?;
    assert_eq!(merged.sandbox_mode, SandboxMode::Enforced);
    Ok(())
}

#[test]
fn untrusted_repo_layer_may_only_tighten_rigour_and_caps() -> R {
    let base = EffectiveConfig::default();
    let global: ConfigLayer = toml::from_str(
        "[project]\nrigour = \"formal\"\n[budget]\nmax_cost_usd = 10.0\nmax_turns_per_worker = 20\n[ratchet]\nmax_file_lines = 500\n",
    )?;
    for loosen in [
        "[project]\nrigour = \"standard\"\n",
        "[budget]\nmax_cost_usd = 10.5\n",
        "[budget]\nmax_turns_per_worker = 21\n",
        "[budget]\nmax_concurrent_agent_turns = 9\n",
        "[budget]\nmax_concurrent_build_jobs = 5\n",
        "[ratchet]\nmax_file_lines = 501\n",
    ] {
        let layer: ConfigLayer = toml::from_str(loosen)?;
        assert!(
            matches!(
                merge_config_layers(&base, &global, &layer),
                Err(CoreError::InvalidConfig(_))
            ),
            "repo {loosen:?} must be rejected"
        );
        merge_config_layers(&base, &layer, &ConfigLayer::default())?;
    }
    let tighten: ConfigLayer = toml::from_str(
        "[project]\nrigour = \"formal\"\njigs = [\"rust\"]\n[budget]\nmax_cost_usd = 2.0\nmax_turns_per_worker = 5\nmax_concurrent_agent_turns = 2\nmax_concurrent_build_jobs = 1\n[ratchet]\nmax_file_lines = 300\nexclude_dirs = [\"gen\"]\n",
    )?;
    let merged = merge_config_layers(&base, &global, &tighten)?;
    assert_eq!(merged.rigour, Rigour::Formal);
    assert_eq!(merged.budget.max_cost_usd, Some(2.0));
    assert_eq!(merged.budget.max_concurrent_build_jobs, 1);
    assert_eq!(merged.ratchet.max_file_lines, 300);
    // Without a global cost cap the repo may set one.
    let capped: ConfigLayer = toml::from_str("[budget]\nmax_cost_usd = 99.0\n")?;
    let merged = merge_config_layers(&base, &ConfigLayer::default(), &capped)?;
    assert_eq!(merged.budget.max_cost_usd, Some(99.0));
    Ok(())
}

#[test]
fn config_rejects_unknown_keys_and_invalid_limits() -> R {
    assert!(toml::from_str::<ConfigLayer>("[budget]\nmax_turns = 3\n").is_err());
    assert!(toml::from_str::<ConfigLayer>("[mystery]\nx = 1\n").is_err());
    let base = EffectiveConfig::default();
    let ratchet = swarm_core::ports::RatchetConfig::default();
    assert_eq!(ratchet.max_file_lines, 800);
    assert_eq!(base.ratchet.max_file_lines, 800);
    for bad in [
        "[ratchet]\nmax_file_lines = 801\n",
        "[budget]\nmax_turns_per_worker = 0\n",
        "[budget]\nmax_concurrent_build_jobs = 0\n",
        "[budget]\nmax_cost_usd = -1.0\n",
        "[ratchet]\nmax_file_lines = 0\n",
    ] {
        let layer: ConfigLayer = toml::from_str(bad)?;
        assert!(
            matches!(
                merge_config_layers(&base, &ConfigLayer::default(), &layer),
                Err(CoreError::InvalidConfig(_))
            ),
            "{bad:?} must be rejected"
        );
    }
    Ok(())
}

fn pattern() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(vec!["a", "b", "ab", "*", "**", "a*", "*b"]),
        1..4,
    )
    .prop_map(|segs| segs.join("/"))
}

fn file() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(vec!["a", "b", "ab", "ba"]), 1..5)
        .prop_map(|segs| segs.join("/"))
}

proptest! {
    #[test]
    fn paths_overlap_is_symmetric_and_reflexive(a in pattern(), b in pattern()) {
        prop_assert_eq!(paths_overlap(&a, &b), paths_overlap(&b, &a));
        prop_assert!(paths_overlap(&a, &a));
    }

    #[test]
    fn paths_overlap_is_sound_for_shared_files(f in file(), a in pattern(), b in pattern()) {
        if matches_owned_path(&f, &a) && matches_owned_path(&f, &b) {
            prop_assert!(paths_overlap(&a, &b), "{} matches {} and {} but no overlap", f, a, b);
        }
    }

    #[test]
    fn forward_only_dag_never_cycles(edges in prop::collection::vec((0usize..6, 0usize..6), 0..10)) {
        let mut tickets = Vec::new();
        for i in 0..6 {
            let deps: Vec<String> = edges
                .iter()
                .filter(|&&(u, v)| v == i && u < i)
                .map(|&(u, _)| format!("t{u}"))
                .collect();
            let dep_refs: Vec<&str> = deps.iter().map(String::as_str).collect();
            let Ok(t) = ticket(&format!("t{i}"), &[&format!("src/m{i}.rs")], &dep_refs) else {
                return Err(TestCaseError::fail("valid ticket"));
            };
            tickets.push(t);
        }
        prop_assert!(TicketDag::new(tickets).is_ok());
    }
}
