use super::*;

#[test]
fn execution_credentials_never_reach_children_or_diagnostics() {
    let cfg = EnvConfig {
        passthrough: [" SWARM_EXECUTION_TOKEN ", "SWARM_PRIVATE_TOKEN", "SAFE"]
            .map(String::from)
            .into(),
        ..EnvConfig::default()
    };
    let extra = BTreeMap::from([
        ("swarm_execution_token".into(), "marker-extra".into()),
        ("SWARM_RELAY_PROOF".into(), "marker-relay".into()),
        ("SWARM_PRIVATE_TOKEN".into(), "marker-private".into()),
    ]);
    assert_eq!(env_var_names(&extra), Vec::<String>::new());
    for kind in [ChildEnvKind::Agent, ChildEnvKind::Check] {
        let env = declared_env_from(
            kind,
            &cfg,
            &extra,
            |key| match key {
                "SAFE" => Some("ok".into()),
                "SWARM_EXECUTION_TOKEN" | "SWARM_PRIVATE_TOKEN" => Some("marker-host".into()),
                _ => None,
            },
            "/bin",
        );
        assert_eq!(env["SAFE"], "ok");
        assert!(!format!("{env:?}").contains("marker"));
    }
}
