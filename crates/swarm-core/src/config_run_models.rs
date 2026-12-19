//! Per-run model override contracts (`default`, per-role, and per-lens overrides) and their
//! resolved form persisted on `RunSnapshot`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::config::{EffectiveConfig, RoleModelOverride};
use crate::error::CoreError;
use crate::ports::DriverKind;
use crate::types::{RoleId, VerifierLens};

/// Caller-supplied per-run model override for default, role, or verifier lens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunModelSpec {
    #[serde(default)]
    pub driver: Option<DriverKind>,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub command: Option<Vec<String>>,
}

impl RunModelSpec {
    /// Whether this entry specifies a custom driver executable argv.
    pub const fn has_custom_command(&self) -> bool {
        self.command.is_some()
    }

    /// Validates non-blank provider/model strings and any custom command argv entries.
    pub fn validate(&self, label: &str) -> Result<(), CoreError> {
        if self.provider.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "{label}.provider must not be blank"
            )));
        }
        if self.model.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "{label}.model must not be blank"
            )));
        }
        if let Some(argv) = &self.command {
            if argv.is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "{label}.command must be a non-empty argv array"
                )));
            }
            for entry in argv {
                if entry.trim().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        "{label}.command entries must not be blank"
                    )));
                }
                if entry.chars().any(char::is_control) {
                    return Err(CoreError::InvalidConfig(format!(
                        "{label}.command entries must not contain control characters"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Per-run model override request (`default`, per-role, and per-lens entries).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunModelsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<RunModelSpec>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<RoleId, RunModelSpec>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub lenses: BTreeMap<VerifierLens, RunModelSpec>,
}

impl RunModelsConfig {
    /// Whether no default, role, or lens override is configured.
    pub fn is_empty(&self) -> bool {
        self.default.is_none() && self.roles.is_empty() && self.lenses.is_empty()
    }

    /// Whether any configured entry specifies a custom driver `command` argv.
    pub fn has_custom_command(&self) -> bool {
        self.default
            .iter()
            .chain(self.roles.values())
            .chain(self.lenses.values())
            .any(RunModelSpec::has_custom_command)
    }

    /// Validates every configured default, role, and lens entry.
    pub fn validate(&self) -> Result<(), CoreError> {
        if let Some(default) = &self.default {
            default.validate("models.default")?;
        }
        for (role, spec) in &self.roles {
            spec.validate(&format!("models.roles.{role}"))?;
        }
        for (lens, spec) in &self.lenses {
            spec.validate(&format!("models.lenses.{lens}"))?;
        }
        Ok(())
    }
}

/// Resolved per-run model overrides persisted on `RunSnapshot` and applied onto
/// `EffectiveConfig`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResolvedRunModels {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<RoleModelOverride>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub roles: BTreeMap<RoleId, RoleModelOverride>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub lenses: BTreeMap<VerifierLens, RoleModelOverride>,
}

impl ResolvedRunModels {
    /// Whether no default, role, or lens override is present.
    pub fn is_empty(&self) -> bool {
        self.default.is_none() && self.roles.is_empty() && self.lenses.is_empty()
    }

    /// Applies configured default, role, and lens overrides onto `config` without
    /// clobbering unspecified entries.
    pub fn apply_to(&self, config: &mut EffectiveConfig) {
        if let Some(default) = &self.default {
            config.default_model = Some(default.clone());
        }
        for (role, model) in &self.roles {
            config.role_models.insert(*role, model.clone());
        }
        for (lens, model) in &self.lenses {
            config.lens_models.insert(*lens, model.clone());
        }
    }
}
