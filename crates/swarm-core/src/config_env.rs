//! Owner-only `[env]` configuration: host environment variable names passed through to
//! checks and agents, and extra `PATH` directories.

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// `[env]` table of a config layer (owner-only).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnvConfigLayer {
    pub passthrough: Vec<String>,
    pub path: Vec<String>,
}

/// Resolved owner-declared child environment additions (never configurable by a repo).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvConfig {
    #[serde(default)]
    pub passthrough: Vec<String>,
    #[serde(default)]
    pub path: Vec<String>,
}

pub(crate) fn validate_env_layer(env: &EnvConfigLayer) -> Result<(), CoreError> {
    if env
        .passthrough
        .iter()
        .any(|k| k.trim().is_empty() || k.contains(['=', '\0']))
    {
        return Err(CoreError::InvalidConfig(
            "env.passthrough entries must be valid variable names".to_owned(),
        ));
    }
    if env
        .path
        .iter()
        .any(|p| p.trim().is_empty() || p.contains('\0'))
    {
        return Err(CoreError::InvalidConfig(
            "env.path entries must be non-blank paths".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn reject_repo_env(env: &EnvConfigLayer) -> Result<(), CoreError> {
    if !env.passthrough.is_empty() {
        return Err(CoreError::InvalidConfig(
            "repo .swarm.toml cannot set env.passthrough; configure it in ~/.swarm-runner/config.toml"
                .to_owned(),
        ));
    }
    if !env.path.is_empty() {
        return Err(CoreError::InvalidConfig(
            "repo .swarm.toml cannot set env.path; configure it in ~/.swarm-runner/config.toml"
                .to_owned(),
        ));
    }
    Ok(())
}
