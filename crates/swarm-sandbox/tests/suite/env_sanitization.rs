//! Tests for declared environment filtering, transient temp-dir sanitization, and Cargo
//! parallelism variable passthrough.

use std::collections::BTreeMap;

use swarm_core::config::EnvConfig;
use swarm_sandbox::env::{ChildEnvKind, declared_env_from, env_var_names};

#[test]
fn declared_env_drops_unlisted_vars_and_separates_check_from_agent() {
    let host = BTreeMap::from([
        ("HOME".to_owned(), "/Users/dev".to_owned()),
        ("CARGO_HOME".to_owned(), "/Users/dev/.cargo".to_owned()),
        ("ANTHROPIC_API_KEY".to_owned(), "sk-ant-test".to_owned()),
        ("CLAUDECODE".to_owned(), "1".to_owned()),
        ("T3_SESSION_SECRET".to_owned(), "leak".to_owned()),
        ("MY_CUSTOM_FLAG".to_owned(), "yes".to_owned()),
    ]);
    let cfg = EnvConfig {
        passthrough: vec!["MY_CUSTOM_FLAG".to_owned()],
        path: vec!["/custom/bin".to_owned()],
    };
    let lookup = |k: &str| host.get(k).cloned();
    let extra = BTreeMap::from([("SWARM_CHECK_MODE".to_owned(), "full".to_owned())]);

    let check = declared_env_from(
        ChildEnvKind::Check,
        &cfg,
        &extra,
        lookup,
        "/custom/bin:/usr/bin",
    );
    assert_eq!(check.get("HOME").map(String::as_str), Some("/Users/dev"));
    assert_eq!(
        check.get("CARGO_HOME").map(String::as_str),
        Some("/Users/dev/.cargo")
    );
    assert_eq!(check.get("MY_CUSTOM_FLAG").map(String::as_str), Some("yes"));
    assert_eq!(
        check.get("PATH").map(String::as_str),
        Some("/custom/bin:/usr/bin")
    );
    assert!(!check.contains_key("CLAUDECODE"));
    assert!(!check.contains_key("T3_SESSION_SECRET"));
    assert!(
        !check.contains_key("ANTHROPIC_API_KEY"),
        "checks must not receive agent API keys unless listed"
    );

    let agent = declared_env_from(
        ChildEnvKind::Agent,
        &cfg,
        &BTreeMap::new(),
        lookup,
        "/custom/bin:/usr/bin",
    );
    assert_eq!(
        agent.get("ANTHROPIC_API_KEY").map(String::as_str),
        Some("sk-ant-test")
    );
    assert_eq!(agent.get("MY_CUSTOM_FLAG").map(String::as_str), Some("yes"));
    assert!(!agent.contains_key("CLAUDECODE"));
    assert!(!agent.contains_key("T3_SESSION_SECRET"));

    let names = env_var_names(&check);
    assert!(names.contains(&"HOME".to_owned()));
    assert!(!names.iter().any(|n| n.contains("sk-ant") || n == "yes"));
}

#[test]
fn declared_env_sanitizes_transient_t3_tmpdir_and_allows_cargo_parallelism_vars() {
    let transient = "/Users/dev/.t3/userdata/antigravity-tmp/abc/run-123";
    let durable = "/var/folders/xx/yy/T/";
    let cfg = EnvConfig::default();

    let host_transient = BTreeMap::from([
        ("TMPDIR".to_owned(), transient.to_owned()),
        ("TEMP".to_owned(), transient.to_owned()),
        ("TMP".to_owned(), transient.to_owned()),
        ("CARGO_BUILD_JOBS".to_owned(), "3".to_owned()),
        ("NEXTEST_TEST_THREADS".to_owned(), "2".to_owned()),
        ("RUST_TEST_THREADS".to_owned(), "1".to_owned()),
    ]);
    let out = declared_env_from(
        ChildEnvKind::Check,
        &cfg,
        &BTreeMap::new(),
        |k| host_transient.get(k).cloned(),
        "/usr/bin",
    );
    assert_eq!(out.get("CARGO_BUILD_JOBS").map(String::as_str), Some("3"));
    assert_eq!(
        out.get("NEXTEST_TEST_THREADS").map(String::as_str),
        Some("2")
    );
    assert_eq!(out.get("RUST_TEST_THREADS").map(String::as_str), Some("1"));
    #[cfg(not(windows))]
    {
        assert_eq!(out.get("TMPDIR").map(String::as_str), Some("/tmp"));
        assert!(!out.contains_key("TEMP"));
        assert!(!out.contains_key("TMP"));
    }

    let host_durable = BTreeMap::from([
        ("TMPDIR".to_owned(), durable.to_owned()),
        ("TEMP".to_owned(), durable.to_owned()),
        ("TMP".to_owned(), durable.to_owned()),
    ]);
    let kept = declared_env_from(
        ChildEnvKind::Check,
        &cfg,
        &BTreeMap::new(),
        |k| host_durable.get(k).cloned(),
        "/usr/bin",
    );
    assert_eq!(kept.get("TMPDIR").map(String::as_str), Some(durable));
    assert_eq!(kept.get("TEMP").map(String::as_str), Some(durable));
    assert_eq!(kept.get("TMP").map(String::as_str), Some(durable));
}

#[test]
fn declared_env_forwards_go_toolchain_vars_and_drops_unlisted() {
    let host = BTreeMap::from([
        (
            "GOCACHE".to_owned(),
            "/Users/dev/Library/Caches/go-build".to_owned(),
        ),
        ("GOPATH".to_owned(), "/Users/dev/go".to_owned()),
        ("GOMODCACHE".to_owned(), "/Users/dev/go/pkg/mod".to_owned()),
        ("UNLISTED_HOST_SECRET".to_owned(), "do-not-leak".to_owned()),
        ("ANTHROPIC_API_KEY".to_owned(), "sk-ant-test".to_owned()),
    ]);
    let cfg = EnvConfig::default();
    let lookup = |k: &str| host.get(k).cloned();

    for kind in [ChildEnvKind::Check, ChildEnvKind::Agent] {
        let out = declared_env_from(kind, &cfg, &BTreeMap::new(), lookup, "/usr/bin");
        assert_eq!(
            out.get("GOCACHE").map(String::as_str),
            Some("/Users/dev/Library/Caches/go-build"),
            "{kind:?}"
        );
        assert_eq!(
            out.get("GOPATH").map(String::as_str),
            Some("/Users/dev/go"),
            "{kind:?}"
        );
        assert_eq!(
            out.get("GOMODCACHE").map(String::as_str),
            Some("/Users/dev/go/pkg/mod"),
            "{kind:?}"
        );
        assert!(
            !out.contains_key("UNLISTED_HOST_SECRET"),
            "{kind:?} must drop unlisted host variables"
        );
        assert_eq!(
            out.contains_key("ANTHROPIC_API_KEY"),
            kind == ChildEnvKind::Agent,
            "{kind:?} agent auth isolation"
        );
    }
}
