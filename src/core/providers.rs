//! Pure core provider discovery models, fail-safe CLI JSON parsers, and smart model routing.
//!
//! Strictly 100% pure: zero filesystem, subprocess, network, async runtime, or adapter imports.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::core::error::CoreError;
use crate::core::reasoning::{
    ReasoningEffort, default_advisor_reasoning_effort, default_reasoning_effort_for_role,
};
use crate::core::types::RoleId;

/// Hard upper bound on council panel size (never 3 redundant judges like opus + fable).
pub const MAX_COUNCIL_JUDGES: usize = 2;

/// Minimum delegate count for lightweight parallel `/council` spec review.
pub const MIN_SPEC_COUNCIL_DELEGATES: usize = 2;

/// Maximum delegate count for lightweight parallel `/council` spec review.
pub const MAX_SPEC_COUNCIL_DELEGATES: usize = 3;

/// Default maximum delegate count for lightweight parallel `/council` spec review.
pub const DEFAULT_SPEC_COUNCIL_MAX_DELEGATES: usize = 3;

/// Default maximum remediation fix rounds after Stage 2/3 before escalating to the owner.
pub const DEFAULT_MAX_FIX_ROUNDS: usize = 1;

/// Hard upper bound on remediation fix rounds to prevent infinite review loops.
pub const HARD_MAX_FIX_ROUNDS: usize = 3;

const fn default_council_enabled() -> bool {
    true
}

const fn default_max_judges() -> usize {
    MAX_COUNCIL_JUDGES
}

const fn default_max_fix_rounds() -> usize {
    DEFAULT_MAX_FIX_ROUNDS
}

const fn default_spec_council_enabled() -> bool {
    true
}

const fn default_spec_council_max_delegates() -> usize {
    DEFAULT_SPEC_COUNCIL_MAX_DELEGATES
}

/// Explicit judge target in `[council]` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilJudgeSpec {
    pub driver: String,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
}

/// `[council]` configuration block inside `ModelsConfig` (`.swarm/models.toml` or global `models.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilConfig {
    #[serde(default = "default_council_enabled")]
    pub enabled: bool,
    #[serde(default = "default_max_judges")]
    pub max_judges: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub judges: Vec<CouncilJudgeSpec>,
    #[serde(default = "default_max_fix_rounds")]
    pub max_fix_rounds: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rubric_path: Option<String>,
    /// Enable lightweight parallel `/council` spec review on every Standard/Formal ticket.
    #[serde(default = "default_spec_council_enabled")]
    pub spec_council: bool,
    /// Maximum number of distinct-family parallel delegates for spec review (clamped `2..=3`).
    #[serde(default = "default_spec_council_max_delegates")]
    pub spec_council_max_delegates: usize,
}

impl Default for CouncilConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_judges: MAX_COUNCIL_JUDGES,
            judges: Vec::new(),
            max_fix_rounds: DEFAULT_MAX_FIX_ROUNDS,
            rubric_path: None,
            spec_council: default_spec_council_enabled(),
            spec_council_max_delegates: default_spec_council_max_delegates(),
        }
    }
}

impl CouncilConfig {
    /// Returns `true` when this config equals `Self::default()` (used for clean TOML/JSON serialization).
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Returns `spec_council_max_delegates` clamped strictly into `2..=3`.
    #[must_use]
    pub const fn effective_spec_council_max_delegates(&self) -> usize {
        if self.spec_council_max_delegates < MIN_SPEC_COUNCIL_DELEGATES {
            MIN_SPEC_COUNCIL_DELEGATES
        } else if self.spec_council_max_delegates > MAX_SPEC_COUNCIL_DELEGATES {
            MAX_SPEC_COUNCIL_DELEGATES
        } else {
            self.spec_council_max_delegates
        }
    }

    /// Validates hard council caps (`max_judges` in `1..=2`, `judges.len() <= max_judges`,
    /// distinct model families for explicit pairs, bounded `max_fix_rounds`, safe `rubric_path`).
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.max_judges == 0 || self.max_judges > MAX_COUNCIL_JUDGES {
            return Err(CoreError::InvalidConfig(format!(
                "[council].max_judges must be in 1..={MAX_COUNCIL_JUDGES} (got {})",
                self.max_judges
            )));
        }
        if self.max_fix_rounds > HARD_MAX_FIX_ROUNDS {
            return Err(CoreError::InvalidConfig(format!(
                "[council].max_fix_rounds must be <= {HARD_MAX_FIX_ROUNDS} (got {})",
                self.max_fix_rounds
            )));
        }
        if self.judges.len() > self.max_judges || self.judges.len() > MAX_COUNCIL_JUDGES {
            return Err(CoreError::InvalidConfig(format!(
                "[council].judges cannot exceed max_judges={} (hard cap {MAX_COUNCIL_JUDGES}, got {})",
                self.max_judges,
                self.judges.len()
            )));
        }
        let mut seen_families = BTreeSet::new();
        for (idx, judge) in self.judges.iter().enumerate() {
            if judge.driver.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "[council].judges[{idx}].driver must not be empty"
                )));
            }
            if judge.provider.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "[council].judges[{idx}].provider must not be empty"
                )));
            }
            if judge.model.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "[council].judges[{idx}].model must not be empty"
                )));
            }
            let family = classify_model_family(&judge.provider, &judge.model);
            if !seen_families.insert(family.clone()) {
                return Err(CoreError::InvalidConfig(format!(
                    "[council].judges must belong to distinct model families; duplicate family {family:?} at judges[{idx}] ({}/{})",
                    judge.provider, judge.model
                )));
            }
        }
        if let Some(ref raw_path) = self.rubric_path {
            validate_repo_relative_rubric_path(raw_path)?;
        }
        Ok(())
    }
}

/// Validates that a configured council rubric path is a clean repo-relative path without
/// absolute prefixes, drive letters, NUL bytes, or `..` traversal segments.
pub fn validate_repo_relative_rubric_path(raw: &str) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidConfig(
            "[council].rubric_path must not be empty".to_owned(),
        ));
    }
    if trimmed.contains('\0') {
        return Err(CoreError::InvalidConfig(
            "[council].rubric_path must not contain NUL bytes".to_owned(),
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(CoreError::InvalidConfig(format!(
            "[council].rubric_path must be repo-relative, got absolute path '{trimmed}'"
        )));
    }
    if trimmed.as_bytes().get(1) == Some(&b':')
        && trimmed
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
    {
        return Err(CoreError::InvalidConfig(format!(
            "[council].rubric_path must be repo-relative, got drive-qualified path '{trimmed}'"
        )));
    }
    let normalized = trimmed.replace('\\', "/");
    for seg in normalized.split('/') {
        if seg == ".." {
            return Err(CoreError::InvalidConfig(format!(
                "[council].rubric_path must not traverse parent directories ('..'): '{trimmed}'"
            )));
        }
    }
    Ok(normalized)
}

/// Supported universal CLI / ACP agent harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Omp,
    Claude,
    Antigravity,
    Codex,
    Pi,
    Opencode,
}

impl ProviderId {
    pub const ALL: [Self; 6] = [
        Self::Omp,
        Self::Claude,
        Self::Antigravity,
        Self::Codex,
        Self::Pi,
        Self::Opencode,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Omp => "omp",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Opencode => "opencode",
        }
    }

    pub const fn default_driver(self) -> &'static str {
        match self {
            Self::Omp | Self::Antigravity | Self::Opencode => "acp",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    pub const fn fallback_model(self) -> &'static str {
        match self {
            Self::Omp => "sonnet",
            Self::Claude => "opus",
            Self::Antigravity => "neon",
            Self::Codex => "gpt-5.4",
            Self::Pi => "claude-sonnet-4-5",
            Self::Opencode => "default",
        }
    }

    pub fn default_command(self) -> Vec<String> {
        match self {
            Self::Omp => vec!["omp".to_owned(), "acp".to_owned()],
            Self::Opencode => vec!["opencode".to_owned(), "acp".to_owned()],
            Self::Claude | Self::Antigravity | Self::Codex | Self::Pi => Vec::new(),
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Model & driver routing configuration for defaults, named roles, and failover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelsConfig {
    pub defaults: RoleModelTarget,
    #[serde(default)]
    pub roles: BTreeMap<String, RoleModelTarget>,
    /// Legacy model-name chain, used as the fallback list of every role that sets no
    /// `fallbacks` of its own.
    #[serde(default)]
    pub failover: FailoverConfig,
    /// Per tool (`claude`, `pi`, ...), the models the owner offers in role Model menus. Empty or
    /// missing means all. Pure data for the UI; nothing enforces it at run time.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolSettings>,
    /// 2-judge blind whole-run council configuration (`[council]` block).
    #[serde(default, skip_serializing_if = "CouncilConfig::is_default")]
    pub council: CouncilConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolSettings {
    #[serde(default)]
    pub models: Vec<String>,
}

/// How a role pays for its model. Unset means automatic: Claude Code uses the subscription
/// when one is signed in and a saved API key otherwise; other tools use whatever they find.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Billing {
    /// The tool's own sign-in. Enforced for Claude Code and Codex only (their vendor API keys
    /// are kept from them); pi, omp and opencode still receive saved keys and choose for
    /// themselves, and Antigravity never gets Google keys.
    Subscription,
    /// A saved API key, billed per use.
    ApiKey,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        let mut roles = BTreeMap::new();
        let opus_reviewer = RoleModelTarget {
            driver: "claude".to_owned(),
            provider: "claude".to_owned(),
            model: "opus".to_owned(),
            command: Vec::new(),
            reasoning_effort: Some(ReasoningEffort::High),
            billing: None,
            fallbacks: Vec::new(),
        };
        let defaults = RoleModelTarget {
            driver: "acp".to_owned(),
            provider: "antigravity".to_owned(),
            model: "neon".to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        };
        roles.insert("reviewer".to_owned(), opus_reviewer.clone());
        // A scout lists and searches folders with file tools, which Antigravity only has in a
        // shell a scout is not given: it goes where the reviewers go.
        roles.insert(
            "scout".to_owned(),
            opus_reviewer
                .clone()
                .with_reasoning_effort(ReasoningEffort::Medium),
        );
        roles.insert(
            "visual-critic".to_owned(),
            opus_reviewer.with_reasoning_effort(ReasoningEffort::Medium),
        );
        roles.insert(
            "spec-author".to_owned(),
            defaults
                .clone()
                .with_reasoning_effort(ReasoningEffort::High),
        );
        roles.insert(
            "mechanic".to_owned(),
            defaults.clone().with_reasoning_effort(ReasoningEffort::Low),
        );

        Self {
            defaults,
            roles,
            failover: FailoverConfig {
                chain: vec!["neon".to_owned(), "opus".to_owned(), "sonnet".to_owned()],
            },
            tools: BTreeMap::new(),
            council: CouncilConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleModelTarget {
    #[serde(default = "default_driver")]
    pub driver: String,
    pub provider: String,
    pub model: String,
    /// Optional explicit ACP binary + args (e.g. `["agy", "acp"]` or `["codex-acp"]`).
    #[serde(default)]
    pub command: Vec<String>,
    /// Optional per-role reasoning effort (`low`, `medium`, `high`, `xhigh`).
    #[serde(default, alias = "effort", skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Subscription or API key; unset is automatic (see [`Billing`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
    /// Complete targets tried in order when this one runs out of quota. A fallback entry has no
    /// fallbacks of its own (`validate` rejects that). Empty: the legacy `[failover] chain`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<Self>,
}

impl RoleModelTarget {
    #[must_use]
    pub const fn with_reasoning_effort(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning_effort = Some(effort);
        self
    }
}

fn default_driver() -> String {
    "acp".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FailoverConfig {
    #[serde(default)]
    pub chain: Vec<String>,
}

impl ModelsConfig {
    pub fn resolve(&self, role: RoleId) -> RoleModelTarget {
        self.roles
            .get(role.as_str())
            .or_else(|| match role {
                RoleId::Qa | RoleId::FormalVerifier => self.roles.get("reviewer"),
                RoleId::Mechanic => self.roles.get("builder"),
                _ => None,
            })
            .cloned()
            .unwrap_or_else(|| self.defaults.clone())
    }

    /// Resolves the target for the Advisor persona:
    /// `roles["advisor"]` -> `roles["coordinator"]` -> `defaults`.
    pub fn resolve_advisor(&self) -> RoleModelTarget {
        self.roles
            .get("advisor")
            .or_else(|| self.roles.get("coordinator"))
            .cloned()
            .unwrap_or_else(|| self.defaults.clone())
    }

    /// Resolves the effective [`ReasoningEffort`] for `role`, using explicit config when set
    /// or falling back to smart role defaults (`low` for coordinator/mechanic, `medium` for
    /// visual-critic/qa loops, `high` for spec-author/reviewer/builder).
    pub fn effective_reasoning_effort(&self, role: RoleId) -> ReasoningEffort {
        self.resolve(role)
            .reasoning_effort
            .unwrap_or_else(|| default_reasoning_effort_for_role(role))
    }

    /// Resolves the effective [`ReasoningEffort`] for the Hub Advisor.
    pub fn effective_advisor_reasoning_effort(&self) -> ReasoningEffort {
        self.resolve_advisor()
            .reasoning_effort
            .unwrap_or_else(default_advisor_reasoning_effort)
    }

    /// `role_target` followed by the targets it falls back to on quota exhaustion. A target with
    /// no `fallbacks` uses the legacy `[failover] chain` instead: each model maps to the
    /// configured target that names it (`role_target` first, then the defaults and the other
    /// roles), and a model no target names keeps the previous entry's tool. The legacy chain
    /// need not contain the role's own model; a member on a model absent from the list has
    /// nothing to fail over to.
    pub fn fallback_chain(&self, role_target: &RoleModelTarget) -> Vec<RoleModelTarget> {
        if !role_target.fallbacks.is_empty() {
            return std::iter::once(role_target)
                .chain(&role_target.fallbacks)
                .cloned()
                .collect();
        }
        let mut chain: Vec<RoleModelTarget> = Vec::new();
        for model in &self.failover.chain {
            let mut entry = self
                .configured_target(role_target, model)
                .or_else(|| chain.last())
                .unwrap_or(role_target)
                .clone();
            model.clone_into(&mut entry.model);
            // The legacy chain only ever switched the model, so effort stays the role's own.
            entry.reasoning_effort = role_target.reasoning_effort;
            // Nor did it change who pays: never move a subscription role onto a key.
            entry.billing = role_target.billing;
            entry.fallbacks.clear();
            chain.push(entry);
        }
        chain
    }

    /// The configured target that runs `model`: `role_target` and its fallbacks first, then the
    /// defaults and the other roles, so a switch to a model such as `opus` runs on the tool
    /// configured for it.
    pub fn configured_target<'a>(
        &'a self,
        role_target: &'a RoleModelTarget,
        model: &str,
    ) -> Option<&'a RoleModelTarget> {
        std::iter::once(role_target)
            .chain(&role_target.fallbacks)
            .chain(std::iter::once(&self.defaults))
            .chain(self.roles.values())
            .find(|t| t.model == model)
    }

    /// The target that runs a member's `model`: [`Self::configured_target`] first, then the
    /// `[council].judges` entry naming `model` (as a target with that judge's driver, provider,
    /// command, effort and billing, and no fallbacks), so a council judge on a tool no role is
    /// configured for runs on its own tool instead of the reviewer's. The judge entry's
    /// `reasoning_effort` and `billing` are returned as configured, `None` included.
    pub fn configured_target_for_member(
        &self,
        role_target: &RoleModelTarget,
        model: &str,
    ) -> Option<RoleModelTarget> {
        self.configured_target(role_target, model)
            .cloned()
            .or_else(|| self.council_judge_target(model))
    }

    /// The `[council].judges` entry naming `model`, as a target with no fallbacks.
    fn council_judge_target(&self, model: &str) -> Option<RoleModelTarget> {
        self.council
            .judges
            .iter()
            .find(|j| j.model == model)
            .map(|j| RoleModelTarget {
                driver: j.driver.clone(),
                provider: j.provider.clone(),
                model: j.model.clone(),
                command: j.command.clone(),
                reasoning_effort: j.reasoning_effort,
                billing: j.billing,
                fallbacks: Vec::new(),
            })
    }

    /// Validates that `defaults`, every role and every fallback name a non-empty `driver` and
    /// `model`, and that fallbacks have no fallbacks of their own. Run on every load, so it
    /// must never refuse a file older versions accepted; see [`Self::validate_for_save`].
    pub fn validate(&self) -> Result<(), String> {
        self.check(false)
    }

    /// [`Self::validate`], plus refusing a model its tool cannot run. Only for saving, so a
    /// file an older version wrote (e.g. a Bedrock ARN on Claude Code) still loads.
    pub fn validate_for_save(&self) -> Result<(), String> {
        self.check(true)
    }

    fn check(&self, models: bool) -> Result<(), String> {
        std::iter::once(("defaults".to_owned(), &self.defaults))
            .chain(self.roles.iter().map(|(n, t)| (format!("roles.{n}"), t)))
            .try_for_each(|(at, target)| {
                validate_target(&at, target, models)?;
                target.fallbacks.iter().enumerate().try_for_each(|(i, f)| {
                    let at = format!("{at}.fallbacks[{i}]");
                    if !f.fallbacks.is_empty() {
                        return Err(format!("{at} must not have fallbacks of its own"));
                    }
                    validate_target(&at, f, models)
                })
            })?;
        self.council.validate().map_err(|err| err.to_string())?;
        if models {
            for (idx, judge) in self.council.judges.iter().enumerate() {
                model_fits_driver(&judge.driver, &judge.model)
                    .map_err(|err| format!("council.judges[{idx}]: {err}"))?;
            }
        }
        Ok(())
    }
}

fn validate_target(at: &str, target: &RoleModelTarget, models: bool) -> Result<(), String> {
    if target.driver.trim().is_empty() {
        return Err(format!("{at}.driver must not be empty"));
    }
    if target.model.trim().is_empty() {
        return Err(format!("{at}.model must not be empty"));
    }
    if !models {
        return Ok(());
    }
    model_fits_driver(&target.driver, &target.model).map_err(|e| format!("{at}: {e}"))
}

/// Refuses a model its tool cannot run. Deliberately small: only Claude Code is checked, since
/// it runs Anthropic models only and a `vendor/model` id (as pi, omp and opencode use) is
/// certainly another tool's. pi, omp and opencode accept both forms (a bare id uses their
/// default provider), and codex and Antigravity ids have no shape worth guessing at.
pub fn model_fits_driver(driver: &str, model: &str) -> Result<(), String> {
    // Bedrock inference-profile ARNs contain `/` but are Claude models.
    if driver == ProviderId::Claude.default_driver()
        && model.contains('/')
        && !model.starts_with("arn:")
    {
        return Err(format!(
            "model '{model}' is not a Claude model; Claude Code runs models such as opus or sonnet"
        ));
    }
    Ok(())
}

/// Source tier that won when resolving the effective `ModelsConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelsConfigSource {
    Repo,
    Global,
    Auto,
}

impl ModelsConfigSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Global => "global",
            Self::Auto => "auto",
        }
    }
}

impl fmt::Display for ModelsConfigSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pure precedence helper: `Repo` > `Global` > `Auto`.
pub const fn resolve_models_config_source(
    has_repo_override: bool,
    has_global_override: bool,
) -> ModelsConfigSource {
    if has_repo_override {
        ModelsConfigSource::Repo
    } else if has_global_override {
        ModelsConfigSource::Global
    } else {
        ModelsConfigSource::Auto
    }
}

/// Single model advertised by a discovered provider harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub label: String,
    pub provider: String,
    pub driver: String,
    pub command: Vec<String>,
    pub context_window: Option<u64>,
    pub note: Option<String>,
}

/// Quota / subscription account usage snapshot for a provider harness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscriptionUsage {
    pub label: String,
    pub provider: String,
    pub used_percent: Option<f64>,
    pub reset_at: Option<String>,
    pub status: Option<String>,
}

/// Discovery state for a single CLI / ACP harness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredProvider {
    pub id: ProviderId,
    pub label: String,
    pub driver: String,
    pub installed: bool,
    pub ready: bool,
    pub detail: String,
    pub models: Vec<DiscoveredModel>,
    pub accounts: Vec<SubscriptionUsage>,
}

/// Full catalog returned by provider discovery, including smart default recommendations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderCatalog {
    pub providers: Vec<DiscoveredProvider>,
    pub any_ready: bool,
    pub recommended_config: ModelsConfig,
}

impl ProviderCatalog {
    pub fn from_providers(providers: Vec<DiscoveredProvider>) -> Self {
        let any_ready = providers.iter().any(|p| p.ready);
        let recommended_config = recommend_models_config_from_providers(&providers);
        Self {
            providers,
            any_ready,
            recommended_config,
        }
    }
}

/// Pure, total, fail-safe parser for `omp models --json` output.
///
/// Accepts top-level arrays, wrapped objects (`{"models": [...]}`, `{"data": [...]}`,
/// `{"items": [...]}`), or provider-keyed maps (`{"anthropic": [...]}`), and never panics
/// on malformed or unexpected JSON.
pub fn parse_omp_models_json(raw: &str) -> Vec<DiscoveredModel> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(root) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen_ids = BTreeSet::new();

    match &root {
        Value::Array(items) => {
            collect_omp_models_from_array(items, None, &mut seen_ids, &mut out);
        }
        Value::Object(map) => {
            let mut matched_wrapper = false;
            for key in ["models", "data", "items"] {
                if let Some(Value::Array(items)) = map.get(key) {
                    collect_omp_models_from_array(items, None, &mut seen_ids, &mut out);
                    matched_wrapper = true;
                    break;
                }
            }
            if !matched_wrapper {
                for (provider_key, val) in map {
                    if let Value::Array(items) = val {
                        collect_omp_models_from_array(
                            items,
                            Some(provider_key.as_str()),
                            &mut seen_ids,
                            &mut out,
                        );
                    }
                }
            }
        }
        _ => {}
    }

    out
}

fn collect_omp_models_from_array(
    items: &[Value],
    fallback_provider: Option<&str>,
    seen_ids: &mut BTreeSet<String>,
    out: &mut Vec<DiscoveredModel>,
) {
    for item in items {
        if let Some(model) = parse_single_omp_model(item, fallback_provider) {
            if seen_ids.insert(model.id.clone()) {
                out.push(model);
            }
        }
    }
}

fn parse_single_omp_model(
    item: &Value,
    fallback_provider: Option<&str>,
) -> Option<DiscoveredModel> {
    match item {
        Value::String(s) => {
            let id = s.trim();
            if id.is_empty() {
                return None;
            }
            Some(DiscoveredModel {
                id: id.to_owned(),
                label: id.to_owned(),
                provider: fallback_provider.unwrap_or("omp").to_owned(),
                driver: "acp".to_owned(),
                command: vec!["omp".to_owned(), "acp".to_owned()],
                context_window: None,
                note: None,
            })
        }
        Value::Object(obj) => {
            let id = first_non_empty_str(obj, &["selector", "id", "model", "model_id", "name"])?;
            let label =
                first_non_empty_str(obj, &["label", "name", "display_name", "displayName", "id"])
                    .unwrap_or_else(|| id.clone());
            let provider = first_non_empty_str(obj, &["provider", "vendor"])
                .or_else(|| fallback_provider.map(ToOwned::to_owned))
                .unwrap_or_else(|| "omp".to_owned());
            let driver = first_non_empty_str(obj, &["driver"]).unwrap_or_else(|| "acp".to_owned());
            let command = parse_string_vec(obj.get("command"))
                .unwrap_or_else(|| vec!["omp".to_owned(), "acp".to_owned()]);
            let context_window = first_u64(
                obj,
                &[
                    "context_window",
                    "contextWindow",
                    "context_length",
                    "contextLength",
                    "max_context",
                ],
            );
            let note = first_non_empty_str(obj, &["note", "description", "kind"]);

            Some(DiscoveredModel {
                id,
                label,
                provider,
                driver,
                command,
                context_window,
                note,
            })
        }
        _ => None,
    }
}

/// Pure, total, fail-safe parser for `omp usage --json` output.
///
/// Accepts `omp`'s native `{"reports": [{"provider", "limits": [...], "metadata": {...}}]}`
/// format as well as flat arrays, `{"accounts": [...]}`, `{"usage": [...]}`, `{"data": [...]}`,
/// or a single usage object, and never panics on malformed or unexpected JSON.
pub fn parse_omp_usage_json(raw: &str) -> Vec<SubscriptionUsage> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(root) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };

    let mut out = Vec::new();

    match &root {
        Value::Array(items) => {
            for item in items {
                collect_usage_item(item, None, &mut out);
            }
        }
        Value::Object(map) => {
            let mut matched_wrapper = false;
            if let Some(Value::Array(reports)) = map.get("reports") {
                for report in reports {
                    collect_omp_report(report, &mut out);
                }
                matched_wrapper = true;
            }
            if !matched_wrapper {
                for key in ["accounts", "usage", "subscriptions", "items", "data"] {
                    if let Some(Value::Array(items)) = map.get(key) {
                        for item in items {
                            collect_usage_item(item, None, &mut out);
                        }
                        matched_wrapper = true;
                        break;
                    }
                }
            }
            if !matched_wrapper {
                if let Some(single) = parse_flat_usage_object(map, None) {
                    out.push(single);
                } else {
                    for (provider_key, val) in map {
                        match val {
                            Value::Array(items) => {
                                for item in items {
                                    collect_usage_item(item, Some(provider_key.as_str()), &mut out);
                                }
                            }
                            Value::Object(inner) => {
                                if let Some(single) =
                                    parse_flat_usage_object(inner, Some(provider_key.as_str()))
                                {
                                    out.push(single);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        _ => {}
    }

    out
}

fn collect_omp_report(report: &Value, out: &mut Vec<SubscriptionUsage>) {
    let Some(obj) = report.as_object() else {
        return;
    };
    let provider = first_non_empty_str(obj, &["provider", "service", "harness"])
        .unwrap_or_else(|| "omp".to_owned());
    let metadata = obj.get("metadata").and_then(Value::as_object);
    let account_hint = metadata
        .and_then(|m| first_non_empty_str(m, &["email", "orgName", "planType", "accountId"]))
        .or_else(|| first_non_empty_str(obj, &["label", "account", "email"]));
    let report_status = first_non_empty_str(obj, &["status", "state"])
        .or_else(|| metadata.and_then(|m| first_non_empty_str(m, &["planType"])));

    if let Some(Value::Array(limits)) = obj.get("limits") {
        if !limits.is_empty() {
            for limit in limits {
                if let Some(lim_obj) = limit.as_object() {
                    let window_obj = lim_obj.get("window").and_then(Value::as_object);
                    let amount_obj = lim_obj.get("amount").and_then(Value::as_object);
                    let limit_label = first_non_empty_str(lim_obj, &["label", "id"])
                        .or_else(|| {
                            window_obj.and_then(|w| first_non_empty_str(w, &["label", "id"]))
                        })
                        .unwrap_or_else(|| "quota".to_owned());
                    let label = match &account_hint {
                        Some(hint) => format!("{provider} ({hint}) · {limit_label}"),
                        None => format!("{provider} · {limit_label}"),
                    };
                    let used_percent = amount_obj
                        .and_then(extract_used_percent)
                        .or_else(|| extract_used_percent(lim_obj));
                    let reset_at = window_obj
                        .and_then(|w| {
                            first_scalar_as_string(w, &["resetsAt", "reset_at", "resetAt"])
                        })
                        .or_else(|| {
                            first_scalar_as_string(lim_obj, &["reset_at", "resetAt", "resetsAt"])
                        });
                    let status = first_non_empty_str(lim_obj, &["status", "state"])
                        .or_else(|| report_status.clone());
                    out.push(SubscriptionUsage {
                        label,
                        provider: provider.clone(),
                        used_percent,
                        reset_at,
                        status,
                    });
                }
            }
            return;
        }
    }

    if let Some(single) = parse_flat_usage_object(obj, Some(&provider)) {
        out.push(single);
    } else {
        let label = match account_hint {
            Some(hint) => format!("{provider} ({hint})"),
            None => provider.clone(),
        };
        out.push(SubscriptionUsage {
            label,
            provider,
            used_percent: None,
            reset_at: first_scalar_as_string(obj, &["reset_at", "resetAt", "resetsAt"]),
            status: report_status,
        });
    }
}

fn collect_usage_item(
    item: &Value,
    fallback_provider: Option<&str>,
    out: &mut Vec<SubscriptionUsage>,
) {
    let Some(obj) = item.as_object() else {
        return;
    };
    if obj.get("limits").and_then(Value::as_array).is_some() {
        collect_omp_report(item, out);
        return;
    }
    if let Some(usage) = parse_flat_usage_object(obj, fallback_provider) {
        out.push(usage);
    }
}

fn parse_flat_usage_object(
    obj: &Map<String, Value>,
    fallback_provider: Option<&str>,
) -> Option<SubscriptionUsage> {
    let has_usage_signal = obj.contains_key("used_percent")
        || obj.contains_key("usedPercent")
        || obj.contains_key("percent_used")
        || obj.contains_key("percentUsed")
        || obj.contains_key("usedFraction")
        || obj.contains_key("used_fraction")
        || obj.contains_key("used")
        || obj.contains_key("status")
        || obj.contains_key("label")
        || obj.contains_key("account")
        || obj.contains_key("email")
        || obj.contains_key("provider");
    if !has_usage_signal {
        return None;
    }

    let provider = first_non_empty_str(obj, &["provider", "service", "harness"])
        .or_else(|| fallback_provider.map(ToOwned::to_owned))
        .unwrap_or_else(|| "omp".to_owned());
    let label = first_non_empty_str(obj, &["label", "account", "name", "email", "id"])
        .unwrap_or_else(|| provider.clone());
    let used_percent = extract_used_percent(obj);
    let reset_at = first_scalar_as_string(
        obj,
        &["reset_at", "resetAt", "resets_at", "resetsAt", "reset"],
    );
    let status = first_non_empty_str(obj, &["status", "state", "plan", "planType"]);

    Some(SubscriptionUsage {
        label,
        provider,
        used_percent,
        reset_at,
        status,
    })
}

fn extract_used_percent(obj: &Map<String, Value>) -> Option<f64> {
    if let Some(frac) = first_finite_f64(obj, &["usedFraction", "used_fraction", "ratio"]) {
        return Some((frac * 100.0).clamp(0.0, 100.0));
    }
    if let Some(pct) = first_finite_f64(
        obj,
        &[
            "used_percent",
            "usedPercent",
            "percent_used",
            "percentUsed",
            "utilization",
        ],
    ) {
        return Some(pct.clamp(0.0, 100.0));
    }
    let used = first_finite_f64(obj, &["used", "current"])?;
    if let Some(limit) = first_finite_f64(obj, &["limit", "max", "quota"]) {
        if limit > 0.0 {
            return Some(((used / limit) * 100.0).clamp(0.0, 100.0));
        }
    }
    if obj
        .get("unit")
        .and_then(Value::as_str)
        .is_some_and(|u| u.eq_ignore_ascii_case("percent"))
    {
        return Some(used.clamp(0.0, 100.0));
    }
    None
}

fn first_non_empty_str(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn first_scalar_as_string(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        match obj.get(*key) {
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
            Some(Value::Number(n)) => {
                return Some(n.to_string());
            }
            _ => {}
        }
    }
    None
}

fn first_u64(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(v) = obj.get(*key).and_then(Value::as_u64) {
            return Some(v);
        }
    }
    None
}

fn first_finite_f64(obj: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    for key in keys {
        if let Some(v) = obj.get(*key).and_then(Value::as_f64) {
            if v.is_finite() {
                return Some(v);
            }
        }
    }
    None
}

fn parse_string_vec(val: Option<&Value>) -> Option<Vec<String>> {
    let arr = val?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str()?.trim();
        if !s.is_empty() {
            out.push(s.to_owned());
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Computes smart default `ModelsConfig` from a discovered `ProviderCatalog`.
///
/// - **2+ distinct ready providers:** splits Builders (`defaults`) and Reviewers
///   (`reviewer`, `visual-critic`) across DISTINCT ready providers
///   (`defaults.provider != reviewer.provider`), sets a strong ready `roles["advisor"]`,
///   and populates a deduplicated `failover.chain`.
/// - **1 ready provider:** routes `defaults`, `advisor`, `reviewer`, and `visual-critic`
///   all cleanly to that single ready provider (never referencing an uninstalled provider).
/// - **0 ready providers:** returns `ModelsConfig::default()`.
pub fn recommend_models_config(catalog: &ProviderCatalog) -> ModelsConfig {
    recommend_models_config_from_providers(&catalog.providers)
}

fn recommend_models_config_from_providers(providers: &[DiscoveredProvider]) -> ModelsConfig {
    const BUILDER_PREF: [ProviderId; 6] = [
        ProviderId::Antigravity,
        ProviderId::Omp,
        ProviderId::Codex,
        ProviderId::Claude,
        ProviderId::Pi,
        ProviderId::Opencode,
    ];
    const REVIEWER_PREF: [ProviderId; 6] = [
        ProviderId::Claude,
        ProviderId::Codex,
        ProviderId::Omp,
        ProviderId::Antigravity,
        ProviderId::Pi,
        ProviderId::Opencode,
    ];
    const ADVISOR_PREF: [ProviderId; 6] = [
        ProviderId::Claude,
        ProviderId::Omp,
        ProviderId::Antigravity,
        ProviderId::Codex,
        ProviderId::Pi,
        ProviderId::Opencode,
    ];

    let ready: Vec<&DiscoveredProvider> = providers.iter().filter(|p| p.ready).collect();
    if ready.is_empty() {
        return ModelsConfig::default();
    }

    if ready.len() == 1 {
        let only = ready[0];
        let target = pick_primary_target(only);
        let roles = build_smart_roles(&target, &target, &target);
        let failover_chain = build_failover_chain(&target.model, only);
        return ModelsConfig {
            defaults: target,
            roles,
            failover: FailoverConfig {
                chain: failover_chain,
            },
            tools: BTreeMap::new(),
            council: CouncilConfig::default(),
        };
    }

    let builder_provider = select_preferred_provider(&ready, &BUILDER_PREF, None);
    let reviewer_provider =
        select_preferred_provider(&ready, &REVIEWER_PREF, Some(builder_provider.id));
    let advisor_provider = select_preferred_provider(&ready, &ADVISOR_PREF, None);

    let builder_target = pick_primary_target(builder_provider);
    let reviewer_target = pick_primary_target(reviewer_provider);
    let advisor_target = pick_primary_target(advisor_provider);

    let roles = build_smart_roles(&builder_target, &reviewer_target, &advisor_target);
    let failover_chain = build_failover_chain(&builder_target.model, builder_provider);

    ModelsConfig {
        defaults: builder_target,
        roles,
        failover: FailoverConfig {
            chain: failover_chain,
        },
        tools: BTreeMap::new(),
        council: CouncilConfig::default(),
    }
}

fn build_smart_roles(
    builder_target: &RoleModelTarget,
    reviewer_target: &RoleModelTarget,
    advisor_target: &RoleModelTarget,
) -> BTreeMap<String, RoleModelTarget> {
    let mut roles = BTreeMap::new();
    roles.insert(
        "advisor".to_owned(),
        advisor_target
            .clone()
            .with_reasoning_effort(ReasoningEffort::Medium),
    );
    roles.insert(
        "coordinator".to_owned(),
        builder_target
            .clone()
            .with_reasoning_effort(ReasoningEffort::Low),
    );
    roles.insert(
        "mechanic".to_owned(),
        builder_target
            .clone()
            .with_reasoning_effort(ReasoningEffort::Low),
    );
    roles.insert(
        "spec-author".to_owned(),
        builder_target
            .clone()
            .with_reasoning_effort(ReasoningEffort::High),
    );
    roles.insert(
        "reviewer".to_owned(),
        reviewer_target
            .clone()
            .with_reasoning_effort(ReasoningEffort::High),
    );
    roles.insert(
        "visual-critic".to_owned(),
        reviewer_target
            .clone()
            .with_reasoning_effort(ReasoningEffort::Medium),
    );
    roles.insert(
        "scout".to_owned(),
        reviewer_target
            .clone()
            .with_reasoning_effort(ReasoningEffort::Medium),
    );
    roles
}

fn select_preferred_provider<'a>(
    ready: &[&'a DiscoveredProvider],
    preference: &[ProviderId],
    exclude_id: Option<ProviderId>,
) -> &'a DiscoveredProvider {
    // First pass: prefer providers that advertise at least one model.
    for &wanted in preference {
        if Some(wanted) == exclude_id {
            continue;
        }
        if let Some(found) = ready
            .iter()
            .copied()
            .find(|p| p.id == wanted && !p.models.is_empty())
        {
            return found;
        }
    }
    // Second pass: any ready provider matching preference (excluding `exclude_id`).
    for &wanted in preference {
        if Some(wanted) == exclude_id {
            continue;
        }
        if let Some(found) = ready.iter().copied().find(|p| p.id == wanted) {
            return found;
        }
    }
    // Fallback: any ready provider not matching `exclude_id`, else first ready.
    ready
        .iter()
        .copied()
        .find(|p| Some(p.id) != exclude_id)
        .unwrap_or(ready[0])
}

fn pick_primary_target(provider: &DiscoveredProvider) -> RoleModelTarget {
    if let Some(chosen) = choose_strongest_model(&provider.models) {
        let driver = if chosen.driver.trim().is_empty() {
            non_empty_or(&provider.driver, provider.id.default_driver())
        } else {
            chosen.driver.clone()
        };
        let command = if chosen.command.is_empty() {
            provider.id.default_command()
        } else {
            chosen.command.clone()
        };
        return RoleModelTarget {
            driver,
            provider: provider.id.as_str().to_owned(),
            model: chosen.id.clone(),
            command,
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        };
    }

    RoleModelTarget {
        driver: non_empty_or(&provider.driver, provider.id.default_driver()),
        provider: provider.id.as_str().to_owned(),
        model: provider.id.fallback_model().to_owned(),
        command: provider.id.default_command(),
        reasoning_effort: None,
        billing: None,
        fallbacks: Vec::new(),
    }
}

fn choose_strongest_model(models: &[DiscoveredModel]) -> Option<&DiscoveredModel> {
    const PRIORITY_SUBSTRINGS: &[&str] = &[
        "opus",
        "neon",
        "gpt-5.4",
        "gpt-5-codex",
        "gpt-5",
        "sonnet",
        "o3",
    ];

    let valid: Vec<&DiscoveredModel> = models.iter().filter(|m| !m.id.trim().is_empty()).collect();
    if valid.is_empty() {
        return None;
    }

    for needle in PRIORITY_SUBSTRINGS {
        if let Some(found) = valid
            .iter()
            .copied()
            .find(|m| m.id.to_ascii_lowercase().contains(needle))
        {
            return Some(found);
        }
    }
    Some(valid[0])
}

fn non_empty_or(candidate: &str, fallback: &str) -> String {
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Builds a deduplicated, same-provider failover chain restricted strictly to `defaults_provider`
/// so quota failover (`switch_model`, which preserves `driver` and `command`) never switches a
/// worker to a model belonging to a different harness.
fn build_failover_chain(
    primary_model: &str,
    defaults_provider: &DiscoveredProvider,
) -> Vec<String> {
    const MAX_CHAIN_LEN: usize = 12;
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();

    let primary = primary_model.trim();
    if !primary.is_empty() && seen.insert(primary.to_owned()) {
        chain.push(primary.to_owned());
    }

    for model in &defaults_provider.models {
        if chain.len() >= MAX_CHAIN_LEN {
            return chain;
        }
        let trimmed = model.id.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_owned()) {
            chain.push(trimmed.to_owned());
        }
    }
    chain
}

/// Expands a Windows CLI binary name into ordered executable filename candidates using `PATHEXT`.
///
/// - Trims whitespace; returns an empty `Vec` for empty or whitespace-only names.
/// - Splits `pathext` on `;`, trims whitespace, skips empty segments, and deduplicates
///   case-insensitively while preserving first-seen order. Defaults to
///   `[".EXE", ".CMD", ".BAT", ".COM"]` when `pathext` is `None` or has no valid entries.
/// - If `name` already ends with one of the effective executable extensions (matched
///   case-insensitively), returns `[trimmed_name]` without double-appending.
/// - Otherwise returns `[format!("{trimmed_name}{ext}") for ext in effective_exts]` in order,
///   omitting the bare extensionless name so Windows lookup never prefers npm bash shims.
pub fn windows_executable_candidates(name: &str, pathext: Option<&str>) -> Vec<String> {
    const DEFAULT_PATHEXT: [&str; 4] = [".EXE", ".CMD", ".BAT", ".COM"];

    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut effective_exts: Vec<String> = Vec::new();
    if let Some(raw_exts) = pathext {
        for seg in raw_exts.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let normalized = if seg.starts_with('.') {
                seg.to_owned()
            } else {
                format!(".{seg}")
            };
            if normalized.len() <= 1 {
                continue;
            }
            if !effective_exts
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&normalized))
            {
                effective_exts.push(normalized);
            }
        }
    }
    if effective_exts.is_empty() {
        effective_exts.extend(DEFAULT_PATHEXT.iter().map(|ext| (*ext).to_owned()));
    }

    let lower_name = trimmed.to_ascii_lowercase();
    let already_suffixed = effective_exts.iter().any(|ext| {
        let lower_ext = ext.to_ascii_lowercase();
        lower_name.len() > lower_ext.len() && lower_name.ends_with(&lower_ext)
    });
    if already_suffixed {
        return vec![trimmed.to_owned()];
    }

    effective_exts
        .into_iter()
        .map(|ext| format!("{trimmed}{ext}"))
        .collect()
}

/// Canonical model family used to enforce cross-family diversity between
/// a ticket `@reviewer` and the `whole-run-reviewer`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelFamily {
    Anthropic,
    Google,
    OpenAi,
    Other(String),
}

/// Selection outcome for a `whole-run-reviewer` relative to the ticket `@reviewer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WholeRunReviewerSelection {
    /// Chosen target, drawn strictly from configured and healthy candidates in [`ModelsConfig`].
    pub target: RoleModelTarget,
    /// Model family of the ticket `@reviewer`.
    pub ticket_reviewer_family: ModelFamily,
    /// Model family of the chosen `whole-run-reviewer`.
    pub selected_family: ModelFamily,
    /// `true` when `selected_family != ticket_reviewer_family`.
    pub cross_family: bool,
    /// Explicit note when only a single healthy model family was configured and the selector
    /// fell back to the same family instead of substituting an unavailable provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_note: Option<String>,
}

/// Classifies a `(provider, model)` pair into its canonical [`ModelFamily`].
///
/// Inspects the model identifier first (so multi-model harnesses like `omp`, `pi`, or `opencode`
/// map to the actual underlying model family), falling back to provider identity.
#[must_use]
pub fn classify_model_family(provider: &str, model: &str) -> ModelFamily {
    let m = model.trim().to_ascii_lowercase();
    let p = provider.trim().to_ascii_lowercase();

    let has_token = |tokens: &[&str]| {
        m.split(['/', '-', '_', ':', '.', ' '])
            .any(|seg| tokens.contains(&seg))
    };

    if m.contains("claude") || m.contains("anthropic") || has_token(&["opus", "sonnet", "haiku"]) {
        return ModelFamily::Anthropic;
    }
    if m.contains("gemini")
        || m.contains("google")
        || m.contains("antigravity")
        || has_token(&["neon", "carbon", "gemma"])
    {
        return ModelFamily::Google;
    }
    if m.contains("openai")
        || m.contains("gpt")
        || m.contains("codex")
        || m.contains("chatgpt")
        || has_token(&["o1", "o3", "o4"])
    {
        return ModelFamily::OpenAi;
    }

    match p.as_str() {
        "claude" | "anthropic" => ModelFamily::Anthropic,
        "antigravity" | "google" | "gemini" => ModelFamily::Google,
        "codex" | "openai" => ModelFamily::OpenAi,
        _ => ModelFamily::Other(if p.is_empty() { m } else { p }),
    }
}

/// Selects a `whole-run-reviewer` target from `config` that uses a distinct flagship
/// [`ModelFamily`] from `ticket_reviewer_model` whenever at least 2 healthy configured
/// provider families exist.
///
/// When `healthy_providers` is `Some(slice)`, only configured targets whose provider is in `slice`
/// are eligible; returns `Err` rather than substituting an unconfigured or unhealthy provider.
/// When only a single healthy family is configured, falls back cleanly to it with a non-empty
/// `fallback_note`.
///
/// # Errors
/// Returns [`CoreError::InvalidConfig`] when no configured target in `config` belongs to a healthy
/// provider.
pub fn select_whole_run_reviewer(
    config: &ModelsConfig,
    ticket_reviewer_model: &str,
    healthy_providers: Option<&[ProviderId]>,
) -> Result<WholeRunReviewerSelection, CoreError> {
    let rev_default = config.resolve(RoleId::Reviewer);
    let ticket_target = config
        .configured_target(&rev_default, ticket_reviewer_model)
        .or_else(|| {
            config
                .roles
                .values()
                .flat_map(|t| t.fallbacks.iter())
                .find(|t| t.model == ticket_reviewer_model)
        });
    let ticket_provider =
        ticket_target.map_or(rev_default.provider.as_str(), |t| t.provider.as_str());
    let ticket_reviewer_family = classify_model_family(ticket_provider, ticket_reviewer_model);

    let is_healthy = |candidate: &RoleModelTarget| -> bool {
        healthy_providers.is_none_or(|healthy| {
            healthy
                .iter()
                .any(|p| p.as_str().eq_ignore_ascii_case(candidate.provider.as_str()))
        })
    };

    // Ordered configured candidates: reviewer role first, then defaults, then remaining primary
    // role targets — strictly drawn from `config` targets resolvable by `configured_target` and
    // filtered by `healthy_providers`. Other roles' `fallbacks` are excluded because
    // `configured_target` does not resolve them at spawn/turn time.
    let mut candidates: Vec<&RoleModelTarget> = Vec::new();
    let raw_candidates = config
        .roles
        .get("reviewer")
        .into_iter()
        .chain(std::iter::once(&config.defaults))
        .chain(
            config
                .roles
                .iter()
                .filter(|(k, _)| k.as_str() != "reviewer")
                .map(|(_, v)| v),
        );

    for cand in raw_candidates {
        if !is_healthy(cand) {
            continue;
        }
        let already = candidates.iter().any(|existing| {
            existing.driver == cand.driver
                && existing.provider == cand.provider
                && existing.model == cand.model
        });
        if !already {
            candidates.push(cand);
        }
    }

    if candidates.is_empty() {
        return Err(CoreError::InvalidConfig(
            "no healthy configured provider target available for whole-run-reviewer".to_owned(),
        ));
    }

    if let Some(cross_target) = candidates
        .iter()
        .copied()
        .find(|cand| classify_model_family(&cand.provider, &cand.model) != ticket_reviewer_family)
    {
        let selected_family = classify_model_family(&cross_target.provider, &cross_target.model);
        return Ok(WholeRunReviewerSelection {
            target: cross_target.clone(),
            ticket_reviewer_family,
            selected_family,
            cross_family: true,
            fallback_note: None,
        });
    }

    let fallback_target = candidates[0];
    let selected_family = classify_model_family(&fallback_target.provider, &fallback_target.model);
    let fallback_note = format!(
        "Only a single healthy configured model family ({selected_family:?}) is available; reusing {}/{} for whole-run-reviewer instead of substituting an unavailable or unconfigured provider.",
        fallback_target.provider, fallback_target.model
    );
    Ok(WholeRunReviewerSelection {
        target: fallback_target.clone(),
        ticket_reviewer_family,
        selected_family,
        cross_family: false,
        fallback_note: Some(fallback_note),
    })
}

/// Selection outcome for a ticket `@reviewer` relative to `@spec-author`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecReviewerSelection {
    /// Chosen target, drawn strictly from configured and healthy candidates in [`ModelsConfig`].
    pub target: RoleModelTarget,
    /// Model family of `@spec-author`.
    pub spec_author_family: ModelFamily,
    /// Model family of the chosen `@reviewer`.
    pub selected_family: ModelFamily,
    /// `true` when `selected_family != spec_author_family`.
    pub cross_family: bool,
    /// Explicit note when only a single healthy model family was configured and the selector
    /// fell back to the same family instead of substituting an unavailable provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_note: Option<String>,
}

/// Selects a ticket `@reviewer` target from `config` that uses a distinct flagship
/// [`ModelFamily`] from `spec_author_target` whenever at least 2 healthy configured provider
/// families exist, reusing the same resolvable-target discipline as [`select_whole_run_reviewer`].
///
/// # Errors
/// Returns [`CoreError::InvalidConfig`] when no configured target in `config` belongs to a healthy
/// provider.
pub fn select_spec_reviewer(
    config: &ModelsConfig,
    spec_author_target: &RoleModelTarget,
    healthy_providers: Option<&[ProviderId]>,
) -> Result<SpecReviewerSelection, CoreError> {
    let spec_author_family =
        classify_model_family(&spec_author_target.provider, &spec_author_target.model);

    let is_healthy = |candidate: &RoleModelTarget| -> bool {
        healthy_providers.is_none_or(|healthy| {
            healthy
                .iter()
                .any(|p| p.as_str().eq_ignore_ascii_case(candidate.provider.as_str()))
        })
    };

    // Ordered configured candidates: reviewer role first, then defaults, then remaining primary
    // role targets — strictly drawn from `config` targets resolvable by `configured_target` and
    // filtered by `healthy_providers`. Other roles' `fallbacks` are excluded because
    // `configured_target` does not resolve them at spawn/turn time.
    let mut candidates: Vec<&RoleModelTarget> = Vec::new();
    let raw_candidates = config
        .roles
        .get("reviewer")
        .into_iter()
        .chain(std::iter::once(&config.defaults))
        .chain(
            config
                .roles
                .iter()
                .filter(|(k, _)| k.as_str() != "reviewer")
                .map(|(_, v)| v),
        );

    for cand in raw_candidates {
        if !is_healthy(cand) {
            continue;
        }
        let already = candidates.iter().any(|existing| {
            existing.driver == cand.driver
                && existing.provider == cand.provider
                && existing.model == cand.model
        });
        if !already {
            candidates.push(cand);
        }
    }

    if candidates.is_empty() {
        return Err(CoreError::InvalidConfig(
            "no healthy configured provider target available for ticket spec reviewer".to_owned(),
        ));
    }

    if let Some(cross_target) = candidates
        .iter()
        .copied()
        .find(|cand| classify_model_family(&cand.provider, &cand.model) != spec_author_family)
    {
        let selected_family = classify_model_family(&cross_target.provider, &cross_target.model);
        return Ok(SpecReviewerSelection {
            target: cross_target.clone(),
            spec_author_family,
            selected_family,
            cross_family: true,
            fallback_note: None,
        });
    }

    let fallback_target = candidates[0];
    let selected_family = classify_model_family(&fallback_target.provider, &fallback_target.model);
    let fallback_note = format!(
        "Only a single healthy configured model family ({selected_family:?}) is available; reusing {}/{} for ticket @reviewer instead of substituting an unavailable or unconfigured provider.",
        fallback_target.provider, fallback_target.model
    );
    Ok(SpecReviewerSelection {
        target: fallback_target.clone(),
        spec_author_family,
        selected_family,
        cross_family: false,
        fallback_note: Some(fallback_note),
    })
}

#[cfg(test)]
mod whole_run_reviewer_tests {
    use super::*;

    #[test]
    fn does_not_pick_cross_family_target_only_in_another_roles_fallbacks() -> Result<(), CoreError>
    {
        let opus = RoleModelTarget {
            driver: "claude".to_owned(),
            provider: "claude".to_owned(),
            model: "opus".to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        };
        let neon = RoleModelTarget {
            driver: "acp".to_owned(),
            provider: "antigravity".to_owned(),
            model: "neon".to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        };
        let builder_with_fallback = RoleModelTarget {
            driver: "claude".to_owned(),
            provider: "claude".to_owned(),
            model: "sonnet".to_owned(),
            command: Vec::new(),
            reasoning_effort: None,
            billing: None,
            fallbacks: vec![neon],
        };
        let mut roles = BTreeMap::new();
        roles.insert("reviewer".to_owned(), opus.clone());
        roles.insert("builder".to_owned(), builder_with_fallback);
        let cfg = ModelsConfig {
            defaults: opus,
            roles,
            failover: FailoverConfig::default(),
            tools: BTreeMap::new(),
            council: CouncilConfig::default(),
        };

        let rev_default = cfg.resolve(RoleId::Reviewer);
        assert!(
            cfg.configured_target(&rev_default, "neon").is_none(),
            "precondition: another role's fallback is not resolvable by configured_target"
        );

        let sel = select_whole_run_reviewer(
            &cfg,
            "opus",
            Some(&[ProviderId::Claude, ProviderId::Antigravity]),
        )?;
        assert_eq!(sel.target.provider, "claude");
        assert_eq!(sel.target.model, "opus");
        assert!(!sel.cross_family);
        assert!(sel.fallback_note.is_some());
        assert_eq!(
            cfg.configured_target(&rev_default, &sel.target.model)
                .map(|t| (t.driver.as_str(), t.provider.as_str(), t.model.as_str())),
            Some((
                sel.target.driver.as_str(),
                sel.target.provider.as_str(),
                sel.target.model.as_str(),
            )),
            "selected whole-run reviewer model must always resolve cleanly via configured_target"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "providers_tests.rs"]
mod tests;
