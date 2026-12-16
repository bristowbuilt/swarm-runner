//! Pure 2-judge blind whole-run council domain types, trigger policy, rubric resolver helpers,
//! anonymizer validator, 3-stage surgical state machine, and Markdown PR summary formatter.
//!
//! Strictly 100% pure: zero filesystem, subprocess, network, async runtime, or adapter imports.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::error::CoreError;
pub use crate::core::providers::{
    CouncilConfig, CouncilJudgeSpec, DEFAULT_MAX_FIX_ROUNDS, DEFAULT_SPEC_COUNCIL_MAX_DELEGATES,
    HARD_MAX_FIX_ROUNDS, MAX_COUNCIL_JUDGES, MAX_SPEC_COUNCIL_DELEGATES,
    MIN_SPEC_COUNCIL_DELEGATES, validate_repo_relative_rubric_path,
};
use crate::core::providers::{ModelFamily, ModelsConfig, ProviderId, classify_model_family};
use crate::core::types::{ProofTier, WorkflowMode};

/// Maximum score of the built-in 7-category council rubric.
pub const DEFAULT_RUBRIC_MAX_SCORE: u32 = 100;

/// Score proximity window (points) that may also trigger a Stage 3 appeal check.
pub const APPEAL_SCORE_WINDOW_PTS: u32 = 5;

/// Built-in 7-category rubric weights summing to 100 points.
pub const DEFAULT_COUNCIL_RUBRIC_CATEGORIES: [(&str, u32); 7] = [
    ("Spec & Product", 20),
    ("Arch & Security", 20),
    ("API & Codegen", 10),
    ("State / Offline / Data", 15),
    ("UI / Design System", 15),
    ("Test & Adversarial", 10),
    ("Code Quality", 10),
];

/// Exact strict Rule 5 clause required before treating a rubric as already carrying strict Rule 5.
const RULE_5_STRICT_SPEC_CONFLICT_MARKER: &str =
    "is **NEVER** a `Spec Conflict` — it is a real `P0`/`P1` spec violation";

/// Mandatory Rule 5 text always present/appended to every resolved council rubric.
pub const RULE_5_BASELINE_DELTA_TEXT: &str = "\
## Rule 5: Baseline-Delta & Spec-Conflict Rule\n\
- Pre-existing gaps unchanged from `base` MUST be tagged `Inherited / Baseline Gap` (`0 pt` deduction).\n\
- `Spec Conflict` (`0 pt` deduction) applies **ONLY** when an approved visual design board / UI mockup contradicts an authoritative written backend/product spec (in which case the implementation MUST follow the authoritative written spec).\n\
- A contradiction between a ticket brief, plan, implementation, or unit test and an authoritative repository spec is **NEVER** a `Spec Conflict` — it is a real `P0`/`P1` spec violation and MUST be deducted normally unless the authoritative spec itself was explicitly amended.\n\
- Guard-forced minimal design-system tokens/primitives MUST be separated from feature-view boundary creep.\n";

/// Pure inputs determining whether a run uses the single cross-family reviewer or the 2-judge council.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilTriggerInput {
    pub merged_ticket_count: usize,
    pub proof_tier: ProofTier,
    /// `Some(true)` for `--council`, `Some(false)` for `--no-council`, `None` for unset.
    pub cli_council: Option<bool>,
    /// Optional locked Jev recommendation (`Some(true)` / `Some(false)`).
    pub jev_council: Option<bool>,
    /// Whether `[council] enabled` is true in effective `ModelsConfig`.
    pub config_enabled: bool,
    /// True when the run requested hardened/formal proof rigor.
    pub hardened_tier: bool,
}

/// Resolved whole-run review mode respecting C0 override precedence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CouncilTriggerDecision {
    SingleCrossFamilyReviewer { reason: String },
    TwoJudgeCouncil { explicit: bool, reason: String },
}

/// Resolves whether the run triggers the 2-judge blind council or keeps the single cross-family reviewer.
pub fn resolve_council_trigger(input: &CouncilTriggerInput) -> CouncilTriggerDecision {
    match input.cli_council {
        Some(false) => CouncilTriggerDecision::SingleCrossFamilyReviewer {
            reason: "Explicit --no-council override disables the 2-judge blind council.".to_owned(),
        },
        Some(true) => CouncilTriggerDecision::TwoJudgeCouncil {
            explicit: true,
            reason: "Explicit --council override requires the 2-judge blind council.".to_owned(),
        },
        None => {
            if !input.config_enabled {
                return CouncilTriggerDecision::SingleCrossFamilyReviewer {
                    reason: "[council].enabled is false in effective models config.".to_owned(),
                };
            }
            if input.merged_ticket_count >= 2 {
                return CouncilTriggerDecision::TwoJudgeCouncil {
                    explicit: false,
                    reason: format!(
                        "Multi-ticket batch ({} merged tickets) auto-triggers 2-judge blind council.",
                        input.merged_ticket_count
                    ),
                };
            }
            if input.hardened_tier {
                return CouncilTriggerDecision::TwoJudgeCouncil {
                    explicit: false,
                    reason: "Hardened proof tier auto-triggers 2-judge blind council.".to_owned(),
                };
            }
            if input.proof_tier == ProofTier::Formal {
                return CouncilTriggerDecision::TwoJudgeCouncil {
                    explicit: false,
                    reason: "Formal proof tier auto-triggers 2-judge blind council.".to_owned(),
                };
            }
            if input.jev_council == Some(true) {
                return CouncilTriggerDecision::TwoJudgeCouncil {
                    explicit: false,
                    reason: "Locked Jev routing recommendation selected 2-judge blind council."
                        .to_owned(),
                };
            }
            CouncilTriggerDecision::SingleCrossFamilyReviewer {
                reason: "Single-ticket non-hardened run keeps the single cross-family reviewer."
                    .to_owned(),
            }
        }
    }
}

/// Outcome of selecting the 2-judge council panel from healthy configured providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CouncilPanelSelection {
    /// Exactly 2 distinct flagship model families selected.
    Ready { judges: Vec<CouncilJudgeSpec> },
    /// Explicitly requested (`--council`) or 0 healthy providers: fail loudly with actionable guidance.
    PreflightError {
        message: String,
        available_families: Vec<ModelFamily>,
    },
    /// Auto-triggered with only 1 healthy family: escalate cleanly offering explicit downgrade.
    EscalateSingleFamily {
        single_candidate: CouncilJudgeSpec,
        family: ModelFamily,
        reason: String,
    },
}

fn is_provider_healthy(provider: &str, healthy_providers: &[ProviderId]) -> bool {
    let trimmed = provider.trim();
    healthy_providers
        .iter()
        .any(|p| p.as_str().eq_ignore_ascii_case(trimmed))
}

/// Selects at most 2 distinct flagship model-family judges from healthy configured providers,
/// prioritizing families that did not review the individual tickets and never silently substituting
/// an unavailable provider.
pub fn select_council_judges(
    config: &ModelsConfig,
    healthy_providers: &[ProviderId],
    ticket_reviewer_families: &[ModelFamily],
    explicit_request: bool,
) -> Result<CouncilPanelSelection, CoreError> {
    config.council.validate()?;
    if !config.council.judges.is_empty() {
        return Ok(select_explicit_council_judges(
            &config.council,
            healthy_providers,
            explicit_request,
        ));
    }
    Ok(select_auto_council_judges(
        config,
        healthy_providers,
        ticket_reviewer_families,
        explicit_request,
    ))
}

fn select_explicit_council_judges(
    council: &CouncilConfig,
    healthy_providers: &[ProviderId],
    explicit_request: bool,
) -> CouncilPanelSelection {
    let mut healthy_explicit = Vec::new();
    let mut unavailable = Vec::new();
    for judge in &council.judges {
        if is_provider_healthy(&judge.provider, healthy_providers) {
            healthy_explicit.push(judge.clone());
        } else {
            unavailable.push(format!("{}/{}", judge.provider, judge.model));
        }
    }
    let available_families: Vec<ModelFamily> = healthy_explicit
        .iter()
        .map(|j| classify_model_family(&j.provider, &j.model))
        .collect();

    if !unavailable.is_empty() {
        if explicit_request || healthy_explicit.is_empty() {
            return CouncilPanelSelection::PreflightError {
                message: format!(
                    "Configured [council].judges provider(s) unavailable ({}); refusing to silently substitute another provider. Authenticate the missing provider or update [council].judges.",
                    unavailable.join(", ")
                ),
                available_families,
            };
        }
        return if let Some(single_candidate) = healthy_explicit.into_iter().next() {
            let family = classify_model_family(&single_candidate.provider, &single_candidate.model);
            CouncilPanelSelection::EscalateSingleFamily {
                single_candidate,
                family,
                reason: format!(
                    "Configured [council].judges provider(s) unavailable ({}); escalate to confirm downgrading to the single healthy configured judge rather than silently substituting.",
                    unavailable.join(", ")
                ),
            }
        } else {
            CouncilPanelSelection::PreflightError {
                message: format!(
                    "Configured [council].judges provider(s) unavailable ({}).",
                    unavailable.join(", ")
                ),
                available_families,
            }
        };
    }

    let target_count = council.max_judges.min(MAX_COUNCIL_JUDGES);
    if healthy_explicit.len() >= target_count {
        healthy_explicit.truncate(target_count);
        return CouncilPanelSelection::Ready {
            judges: healthy_explicit,
        };
    }
    if let Some(single_candidate) = healthy_explicit.into_iter().next() {
        let family = classify_model_family(&single_candidate.provider, &single_candidate.model);
        if explicit_request {
            return CouncilPanelSelection::PreflightError {
                message: format!(
                    "Explicit --council requires 2 distinct healthy flagship model families, but [council].judges only configures 1 ({family:?})."
                ),
                available_families: vec![family],
            };
        }
        return CouncilPanelSelection::EscalateSingleFamily {
            single_candidate,
            family,
            reason: "Only 1 configured [council].judges entry is present; escalate to confirm single-reviewer downgrade.".to_owned(),
        };
    }
    CouncilPanelSelection::PreflightError {
        message: "No healthy providers are available for [council].judges.".to_owned(),
        available_families: Vec::new(),
    }
}

fn select_auto_council_judges(
    config: &ModelsConfig,
    healthy_providers: &[ProviderId],
    ticket_reviewer_families: &[ModelFamily],
    explicit_request: bool,
) -> CouncilPanelSelection {
    let mut by_family: Vec<(ModelFamily, CouncilJudgeSpec)> = Vec::new();
    let configured_targets = std::iter::once(&config.defaults).chain(config.roles.values());
    for target in configured_targets {
        if !is_provider_healthy(&target.provider, healthy_providers) {
            continue;
        }
        let family = classify_model_family(&target.provider, &target.model);
        if by_family.iter().any(|(existing, _)| existing == &family) {
            continue;
        }
        by_family.push((
            family,
            CouncilJudgeSpec {
                driver: target.driver.clone(),
                provider: target.provider.clone(),
                model: target.model.clone(),
                command: target.command.clone(),
                reasoning_effort: target.reasoning_effort,
                billing: target.billing,
            },
        ));
    }

    // Prioritize families that did NOT review the tickets, while keeping reviewed families
    // eligible (deprioritized, never excluded).
    let (unreviewed, reviewed): (Vec<_>, Vec<_>) = by_family
        .into_iter()
        .partition(|(fam, _)| !ticket_reviewer_families.contains(fam));
    let mut ordered = unreviewed;
    ordered.extend(reviewed);

    let target_count = config.council.max_judges.min(MAX_COUNCIL_JUDGES);
    if ordered.len() >= target_count {
        let judges = ordered
            .into_iter()
            .take(target_count)
            .map(|(_, spec)| spec)
            .collect();
        return CouncilPanelSelection::Ready { judges };
    }

    if let Some((family, single_candidate)) = ordered.into_iter().next() {
        if explicit_request {
            return CouncilPanelSelection::PreflightError {
                message: format!(
                    "Explicit --council requires 2 distinct healthy flagship model families, but only 1 ({family:?} via {}/{}) is configured and healthy. Connect a second provider or pass --no-council.",
                    single_candidate.provider, single_candidate.model
                ),
                available_families: vec![family],
            };
        }
        return CouncilPanelSelection::EscalateSingleFamily {
            single_candidate,
            family,
            reason: "Auto-triggered 2-judge council found only 1 healthy configured model family; escalate to confirm single-reviewer downgrade instead of faking a 2-judge panel.".to_owned(),
        };
    }

    CouncilPanelSelection::PreflightError {
        message: "No healthy configured provider families are available for the 2-judge council. Authenticate at least two providers in distinct model families.".to_owned(),
        available_families: Vec::new(),
    }
}

/// Returns `true` when `role_or_member` names a blind council judge identity.
pub fn is_council_judge_identity(role_or_member: &str) -> bool {
    let lower = role_or_member.trim().to_ascii_lowercase();
    lower == "council-judge"
        || lower == "council_judge"
        || lower.starts_with("council-judge-")
        || lower.starts_with("council_judge_")
}

/// Returns `true` when `name` is a blind council member: a whole-run judge (`council-judge-*`,
/// every restart attempt such as `council-judge-r2-1`) or a spec-council delegate
/// (`spec-council-*`). Blind members get no run goal, project notes or member notes, a read-only
/// sandbox and a reduced tool list.
pub fn is_blind_council_member(name: &str) -> bool {
    is_council_judge_identity(name) || is_spec_challenger_name(name)
}

/// Judge member names for a new `council_submit{stage:"start"}`: the first attempt prefix that no
/// name in `existing_member_names` (every member ever added to the run, killed ones included)
/// uses. Attempt 1 is `council-judge-1..=count`, attempt 2 `council-judge-r2-1..=count`, attempt
/// 3 `council-judge-r3-1..=count`, and so on; every name satisfies [`is_council_judge_identity`].
pub fn allocate_council_judge_ids(existing_member_names: &[String], count: usize) -> Vec<String> {
    let prefix = |attempt: usize| {
        if attempt == 1 {
            "council-judge-".to_owned()
        } else {
            format!("council-judge-r{attempt}-")
        }
    };
    // Attempt 1 names are `council-judge-<digits>`; attempt n names start with `council-judge-rn-`.
    let uses = |attempt: usize, name: &str| {
        let lower = name.trim().to_ascii_lowercase();
        lower.strip_prefix(&prefix(attempt)).is_some_and(|rest| {
            attempt != 1 || (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        })
    };
    // n names use at most n prefixes, so one of the first n + 1 attempts is free.
    let attempt = (1..=existing_member_names.len() + 1)
        .find(|&a| !existing_member_names.iter().any(|n| uses(a, n)))
        .unwrap_or(1);
    let prefix = prefix(attempt);
    (1..=count).map(|i| format!("{prefix}{i}")).collect()
}

/// Whether a fix round's change carries a regression test: `changed_files` (repo-relative paths
/// from `git diff --name-only prev_head..target_head`) holds a test file (a case-insensitive
/// `tests/`, `test/` or `__tests__/` path segment, or a file named `*_test.*`, `*.test.*`,
/// `*.spec.*`, `*Tests.swift`, `*Test.swift`, `*Spec.swift` or `test_*.py`), or `diff_patch`
/// (`git diff prev_head..target_head`) adds a line declaring a Rust (`#[test]`, `#[cfg(test)]`)
/// or Swift (`@Test`, `func test...(`) test. Removed, context, and comment lines do not count;
/// `\` in a path counts as `/`.
pub fn fix_round_has_regression_test(changed_files: &[String], diff_patch: &str) -> bool {
    changed_files.iter().any(|f| is_test_file_path(f))
        || diff_patch.lines().any(|line| {
            line.strip_prefix('+')
                .is_some_and(|added| !line.starts_with("+++") && added_line_declares_test(added))
        })
}

fn added_line_declares_test(added: &str) -> bool {
    let trimmed = added.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
        return false;
    }
    if added.contains("#[test]") || added.contains("#[cfg(test)]") {
        return true;
    }
    let has_swift_testing_attr = trimmed.match_indices("@Test").any(|(idx, _)| {
        let prev_ok = idx == 0
            || trimmed[..idx]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace);
        let after = &trimmed[idx + "@Test".len()..];
        let next_ok = after.is_empty()
            || after.starts_with('(')
            || after.chars().next().is_some_and(char::is_whitespace);
        prev_ok && next_ok
    });
    if has_swift_testing_attr {
        return true;
    }
    trimmed.match_indices("func ").any(|(idx, _)| {
        let prefix = &trimmed[..idx];
        let prev_ok = idx == 0 || prefix.chars().next_back().is_some_and(char::is_whitespace);
        if !prev_ok || prefix.contains(['=', '"', ';']) {
            return false;
        }
        let rest = trimmed[idx + "func ".len()..].trim_start();
        let Some(after_test) = rest.strip_prefix("test") else {
            return false;
        };
        let next_ok = after_test
            .chars()
            .next()
            .is_some_and(|c| c == '(' || c == '_' || c.is_ascii_alphanumeric());
        next_ok && rest.contains('(')
    })
}

fn is_test_file_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let mut segments: Vec<&str> = normalized.split('/').collect();
    let name = segments.pop().unwrap_or_default();
    segments.iter().any(|seg| {
        seg.eq_ignore_ascii_case("tests")
            || seg.eq_ignore_ascii_case("test")
            || seg.eq_ignore_ascii_case("__tests__")
    }) || name.contains("_test.")
        || name.contains(".test.")
        || name.contains(".spec.")
        || ["Tests.swift", "Test.swift", "Spec.swift"]
            .iter()
            .any(|suffix| name.len() > suffix.len() && name.ends_with(suffix))
        || (name.starts_with("test_") && name.to_ascii_lowercase().ends_with(".py"))
}

/// Whether `path` is a dependency lockfile (`Cargo.lock`, `package-lock.json`, `pnpm-lock.yaml`,
/// `yarn.lock`, `bun.lock`, `Package.resolved`, at any depth), whose hunks go last in
/// `.council-diff/DIFF.patch` so they never push source hunks past the size cap.
pub fn is_council_lockfile_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let name = normalized.rsplit('/').next().unwrap_or_default();
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "Package.resolved"
    )
}

/// Whether the repo-relative `path` may be written under `.council-diff/base/`: not empty, not
/// absolute (no leading `/` or `\`, no drive prefix), no NUL, no `..` segment, and not under
/// `.swarm` (see [`is_council_judge_path_allowed`]).
pub fn is_safe_council_base_rel_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    let has_drive = normalized.as_bytes().get(1) == Some(&b':');
    !normalized.is_empty()
        && !normalized.starts_with('/')
        && !has_drive
        && !normalized.split('/').any(|seg| seg == "..")
        && is_council_judge_path_allowed(&normalized)
}

/// Returns `false` if `path` targets or traverses `.swarm` / `.swarm/**` (hard blinding guard).
pub fn is_council_judge_path_allowed(path: &str) -> bool {
    if path.contains('\0') {
        return false;
    }
    let normalized = path.replace('\\', "/");
    for seg in normalized.split('/') {
        if seg.trim().eq_ignore_ascii_case(".swarm") {
            return false;
        }
    }
    true
}

fn value_contains_forbidden_swarm_path(val: &Value) -> bool {
    match val {
        Value::String(s) => {
            if !is_council_judge_path_allowed(s) {
                return true;
            }
            let lower = s.to_ascii_lowercase();
            lower.contains(".swarm/") || lower.contains(".swarm\\") || lower.trim() == ".swarm"
        }
        Value::Array(items) => items.iter().any(value_contains_forbidden_swarm_path),
        Value::Object(map) => map.values().any(value_contains_forbidden_swarm_path),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

/// Defense-in-depth MCP/tool access guard for blind council judge roles, an allowlist: a judge
/// may call only `council_submit` (stages `judge`, `appeal` and `fix_verify`) and `impact_scan`.
/// Every other tool is refused, `verify`, `post_message` and `read_board` included, whatever its
/// arguments. An argument that references `.swarm/**` is refused in both allowed tools.
pub fn check_council_judge_mcp_access(
    role_or_member: &str,
    tool_name: &str,
    args: &Value,
) -> Result<(), CoreError> {
    if !is_council_judge_identity(role_or_member) {
        return Ok(());
    }
    let tool = tool_name.trim();
    if !matches!(tool, "council_submit" | "impact_scan") {
        return Err(CoreError::PermissionDenied {
            actor: role_or_member.to_owned(),
            action: "council_blind_guard",
            reason: format!(
                "blind council judge '{role_or_member}' may call only council_submit and impact_scan, never '{tool}' (board/run metadata is blinded)"
            ),
        });
    }
    if tool == "council_submit" {
        let stage = args.get("stage").and_then(Value::as_str).unwrap_or("");
        if !matches!(stage, "judge" | "appeal" | "fix_verify") {
            return Err(CoreError::PermissionDenied {
                actor: role_or_member.to_owned(),
                action: "council_submit",
                reason: format!(
                    "blind council judge '{role_or_member}' may submit only stage judge, appeal or fix_verify, not stage='{stage}'"
                ),
            });
        }
    }
    if value_contains_forbidden_swarm_path(args) {
        return Err(CoreError::PermissionDenied {
            actor: role_or_member.to_owned(),
            action: "council_blind_guard",
            reason: format!(
                "blind council judge '{role_or_member}' may not reference '.swarm/**' paths in '{tool}'"
            ),
        });
    }
    Ok(())
}

/// Single weighted rubric category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RubricCategory {
    pub name: String,
    pub max_points: u32,
}

/// Origin tier that satisfied council rubric resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RubricSource {
    ConfiguredPath,
    RepoSwarmRubric,
    RepoBakeoffRubric,
    BuiltinDefault,
}

/// Resolved rubric document guaranteed to include Rule 5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRubric {
    pub source: RubricSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub content: String,
    pub max_score: u32,
    pub categories: Vec<RubricCategory>,
}

/// Returns the built-in 7 rubric categories summing to [`DEFAULT_RUBRIC_MAX_SCORE`].
pub fn default_council_rubric_categories() -> Vec<RubricCategory> {
    DEFAULT_COUNCIL_RUBRIC_CATEGORIES
        .iter()
        .map(|(name, max_points)| RubricCategory {
            name: (*name).to_owned(),
            max_points: *max_points,
        })
        .collect()
}

/// Renders the built-in 100-point 7-category council rubric including Rule 5.
pub fn default_council_rubric_markdown() -> String {
    let mut md = String::from("# Default 100-Point Council Rubric\n\n## Categories\n");
    for (name, max_pts) in DEFAULT_COUNCIL_RUBRIC_CATEGORIES {
        let _ = writeln!(md, "- **{name}**: {max_pts} pts");
    }
    md.push('\n');
    md.push_str(RULE_5_BASELINE_DELTA_TEXT);
    md
}

fn has_strict_rule_5(rubric_markdown: &str) -> bool {
    rubric_markdown.contains("Inherited / Baseline Gap")
        && rubric_markdown.contains("Spec Conflict")
        && rubric_markdown.contains(RULE_5_STRICT_SPEC_CONFLICT_MARKER)
}

/// Guarantees strict Rule 5 (Baseline-Delta & Spec-Conflict Rule) is present in `rubric_markdown`.
pub fn ensure_rule_5_enforced(rubric_markdown: &str) -> String {
    if has_strict_rule_5(rubric_markdown) {
        return rubric_markdown.to_owned();
    }
    let mut out = rubric_markdown.to_owned();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(RULE_5_BASELINE_DELTA_TEXT);
    out
}

/// Stage 1 judge verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilVerdict {
    Ship,
    ShipWithCleanup,
    Rework,
}

/// Severity classification of a council finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    #[serde(alias = "P0")]
    P0,
    #[serde(alias = "P1")]
    P1,
    #[serde(alias = "P2")]
    P2,
}

/// Rule 5 classification tag attached to a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule5Tag {
    #[default]
    None,
    InheritedBaselineGap,
    SpecConflict,
    GuardForcedPrimitive,
}

/// Structured finding submitted by a Stage 1 blind judge via `council_submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilFinding {
    pub id: String,
    pub severity: FindingSeverity,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub mechanism: String,
    /// The concrete input or sequence that triggers the defect. Required (non-empty) on P0/P1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_scenario: Option<String>,
    /// Why the defect happens. Required (non-empty) on P0/P1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_cause: Option<String>,
    /// Optional on every severity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_fix: Option<String>,
    #[serde(default)]
    pub rule5_tag: Rule5Tag,
}

/// Stage 1 (`stage: "judge"`) structured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeSubmission {
    pub judge_id: String,
    pub family: ModelFamily,
    pub verdict: CouncilVerdict,
    pub category_scores: BTreeMap<String, u32>,
    #[serde(default)]
    pub findings: Vec<CouncilFinding>,
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub weaknesses: Vec<String>,
}

/// Stage 2 trace-auditor disposition for a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageDisposition {
    Concede,
    BaselineProven,
    AppealDefensible,
}

/// Objective, strictly anonymized evidence bullet for Stage 3 appeals (`file:line` citations only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppealBullet {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub citation: String,
    pub rationale: String,
}

/// Single triage classification entry submitted by Stage 2 trace auditor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageEntry {
    pub finding_id: String,
    pub judge_id: String,
    pub severity: FindingSeverity,
    pub disposition: TriageDisposition,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub appeal_bullets: Vec<AppealBullet>,
}

/// Stage 2 (`stage: "trace_audit"`) structured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceAuditSubmission {
    pub entries: Vec<TriageEntry>,
}

/// Stage 3 appeal ruling returned by the judge who raised an appealed finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppealRuling {
    /// Appeal accepted: finding is withdrawn/downgraded.
    Uphold,
    /// Appeal rejected: finding stands and requires remediation.
    Dismiss,
}

/// Per-finding ruling inside a Stage 3 appeal submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppealDecision {
    pub finding_id: String,
    pub ruling: AppealRuling,
    pub rationale: String,
    #[serde(default)]
    pub score_delta: i32,
}

/// Stage 3 (`stage: "appeal"`) structured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppealSubmission {
    pub judge_id: String,
    pub decisions: Vec<AppealDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjusted_total_score: Option<u32>,
}

/// Narrow post-remediation verification outcome for a single surviving P0/P1 finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixVerifyStatus {
    Resolved,
    StillOpen,
}

/// Per-finding verification item in `stage: "fix_verify"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixVerifyItem {
    pub finding_id: String,
    pub status: FixVerifyStatus,
    pub note: String,
}

/// Targeted fix-round verification (`stage: "fix_verify"`) structured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixVerifySubmission {
    pub judge_id: String,
    pub fix_round: usize,
    pub items: Vec<FixVerifyItem>,
}

/// Unified typed payload accepted by the `council_submit` MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum CouncilSubmitPayload {
    Judge(JudgeSubmission),
    TraceAudit(TraceAuditSubmission),
    Appeal(AppealSubmission),
    FixVerify(FixVerifySubmission),
}

/// Forbidden substrings (case-insensitive) that leak harness, model, or internal role metadata.
const FORBIDDEN_APPEAL_SUBSTRINGS: &[&str] = &[
    "swarm-runner",
    "swarm_runner",
    "trace-auditor",
    "trace_auditor",
    "council-judge",
    "council_judge",
    "whole-run-reviewer",
    "gpt-5",
    "gpt-4",
    "run.db",
    "plan.json",
    ".swarm/",
    ".swarm\\",
    "@builder",
    "@coordinator",
    "@reviewer",
    "@qa",
    "@scout",
    "@spec-author",
    "@visual-critic",
    "@formal-verifier",
    "@mechanic",
    "@advisor",
    "@trace-auditor",
];

/// Forbidden whole-word tokens (case-insensitive) that leak model or provider identities.
const FORBIDDEN_APPEAL_WORDS: &[&str] = &[
    "claude",
    "anthropic",
    "opus",
    "sonnet",
    "haiku",
    "fable",
    "gemini",
    "google",
    "carbon",
    "neon",
    "gemma",
    "openai",
    "chatgpt",
    "codex",
    "deepseek",
    "antigravity",
    "opencode",
];

/// Rejects any model/provider names, `swarm-runner` harness references, or agent role labels
/// (`@builder`, `@coordinator`, `@reviewer`, etc.) in Stage 3 appeal text.
pub fn validate_anonymized_appeal_text(text: &str) -> Result<(), CoreError> {
    let lower = text.to_ascii_lowercase();
    for needle in FORBIDDEN_APPEAL_SUBSTRINGS {
        if lower.contains(needle) {
            return Err(CoreError::InvalidConfig(format!(
                "Stage 3 appeal text must be strictly anonymized; forbidden token '{needle}' detected"
            )));
        }
    }
    for word in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if word.is_empty() {
            continue;
        }
        if FORBIDDEN_APPEAL_WORDS.contains(&word) {
            return Err(CoreError::InvalidConfig(format!(
                "Stage 3 appeal text must be strictly anonymized; forbidden model/provider token '{word}' detected"
            )));
        }
    }
    Ok(())
}

/// Validates every [`AppealBullet`] for objective `file` + `citation` presence and strict anonymization.
pub fn validate_appeal_bullets(bullets: &[AppealBullet]) -> Result<(), CoreError> {
    for (idx, bullet) in bullets.iter().enumerate() {
        if bullet.file.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "appeal_bullets[{idx}].file must not be empty"
            )));
        }
        if !is_council_judge_path_allowed(&bullet.file) {
            return Err(CoreError::InvalidConfig(format!(
                "appeal_bullets[{idx}].file must not reference '.swarm/**': '{}'",
                bullet.file
            )));
        }
        if bullet.citation.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "appeal_bullets[{idx}].citation must not be empty"
            )));
        }
        if bullet.rationale.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "appeal_bullets[{idx}].rationale must not be empty"
            )));
        }
        validate_anonymized_appeal_text(&bullet.file)?;
        validate_anonymized_appeal_text(&bullet.citation)?;
        validate_anonymized_appeal_text(&bullet.rationale)?;
    }
    Ok(())
}

/// A real P0/P1 finding that remains unresolved after Stage 2/3 (or Fix Round).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurvivingFinding {
    pub finding_id: String,
    pub judge_id: String,
    pub severity: FindingSeverity,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub mechanism: String,
    pub disposition: TriageDisposition,
}

/// Routing result produced immediately after Stage 2 trace audit is recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceAuditOutcome {
    /// Whether Stage 3 appeal invocations are required.
    pub needs_stage3_appeal: bool,
    /// Map of `judge_id -> finding_ids` containing ONLY judges who raised appealable findings.
    pub appeal_targets: BTreeMap<String, Vec<String>>,
    /// Findings mechanically downgraded to 0 pt / withdrawn via `BASELINE_PROVEN`.
    pub baseline_withdrawn: Vec<String>,
    /// Findings conceded directly for remediation.
    pub conceded: Vec<String>,
}

/// Dispatch target for narrow Fix Round verification (no full re-council).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixRoundDispatch {
    pub fix_round: usize,
    pub head_sha: String,
    /// Map of `judge_id -> surviving finding_ids` sent ONLY to raising judges.
    pub target_judges: BTreeMap<String, Vec<String>>,
}

/// Aggregate triage counts across Stage 2 and Stage 3.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilTriageCounts {
    pub conceded: usize,
    pub baseline_proven: usize,
    pub appealed_upheld: usize,
    pub appealed_dismissed: usize,
}

/// Remediation delta captured when a bounded Fix Round ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilRemediationDelta {
    pub fix_round: usize,
    pub resolved_count: usize,
    pub still_open_count: usize,
    pub initial_mean: f64,
    pub final_mean: f64,
}

/// Final verdict summarized for persistence, UI cards, and PR summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilFinalVerdict {
    Ship,
    ShipWithCleanup,
    Rework,
    Escalated,
    Pending,
}

/// Per-judge scorecard summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilJudgeSummary {
    pub judge_id: String,
    pub family: ModelFamily,
    pub verdict: CouncilVerdict,
    pub initial_score: u32,
    pub final_score: u32,
    pub category_scores: BTreeMap<String, u32>,
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub weaknesses: Vec<String>,
}

/// Per-round summary row persisted in `council_rounds`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilRoundSummary {
    pub round_id: String,
    pub head_sha: String,
    pub fix_round: usize,
    pub panel_mean: f64,
    pub hard_gates_passed: bool,
    pub status: String,
}

/// Enriched finding view for UI drawers and PR/escalation reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilFindingView {
    pub id: String,
    pub judge_id: String,
    pub severity: FindingSeverity,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub mechanism: String,
    pub rule5_tag: Rule5Tag,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<TriageDisposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appeal_ruling: Option<AppealRuling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_status: Option<FixVerifyStatus>,
}

/// Complete persisted and API-surfaced summary for a run's council evaluation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilRunSummary {
    pub head_sha: String,
    pub rounds: Vec<CouncilRoundSummary>,
    pub judges: Vec<CouncilJudgeSummary>,
    pub panel_mean: f64,
    pub hard_gates_passed: bool,
    pub triage_counts: CouncilTriageCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation_delta: Option<CouncilRemediationDelta>,
    pub final_verdict: CouncilFinalVerdict,
    pub findings: Vec<CouncilFindingView>,
}

/// Normalized round record written to `run.db` (`council_rounds`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilRoundRecord {
    pub round_id: String,
    pub head_sha: String,
    pub fix_round: usize,
    pub hard_gates_passed: bool,
    pub status: String,
    pub created_at_utc: String,
    pub summary: CouncilRunSummary,
}

/// Normalized judge/stage event written to `run.db` (`council_judges`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilJudgeEvent {
    pub round_id: String,
    pub stage: String,
    pub head_sha: String,
    pub judge_id: String,
    pub payload: CouncilSubmitPayload,
    pub recorded_at_utc: String,
}

/// Decision returned by the council completion gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum CouncilGateDecision {
    Pending {
        reason: String,
    },
    BlockedHardGates {
        reason: String,
    },
    AllowDone {
        panel_mean: f64,
        hard_gates_passed: bool,
    },
    TriggerRemediation {
        fix_round: usize,
        surviving_findings: Vec<SurvivingFinding>,
        raising_judges: Vec<String>,
    },
    EscalateToOwner {
        surviving_findings: Vec<SurvivingFinding>,
        summary: CouncilRunSummary,
        reason: String,
    },
}

/// The submission a council waits on next, and who owes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CouncilAwaiting {
    /// Stage 1 `judge` submissions still owed by these judges.
    Judges(Vec<String>),
    /// The Stage 2 `trace_audit`.
    TraceAudit,
    /// Stage 3 `appeal` rulings still owed by these judges.
    Appeals(Vec<String>),
    /// `fix_verify` for the current fix round still owed by these judges.
    FixVerify(Vec<String>),
    /// No submission is owed; the gate decision says what follows.
    Nothing,
}

/// Pure 3-stage surgical council state machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilState {
    pub head_sha: String,
    pub max_fix_rounds: usize,
    pub fix_round: usize,
    pub expected_judges: Vec<String>,
    pub judge_submissions: BTreeMap<String, JudgeSubmission>,
    pub trace_audit: Option<TraceAuditSubmission>,
    pub appeals: BTreeMap<String, AppealSubmission>,
    pub fix_verifications: BTreeMap<String, FixVerifySubmission>,
}

impl CouncilState {
    /// Starts a new council state machine for `head_sha` with 1..=2 expected judges.
    pub fn new(
        head_sha: String,
        max_fix_rounds: usize,
        expected_judges: Vec<String>,
    ) -> Result<Self, CoreError> {
        if head_sha.trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "council head_sha must not be empty".to_owned(),
            ));
        }
        if max_fix_rounds > HARD_MAX_FIX_ROUNDS {
            return Err(CoreError::InvalidConfig(format!(
                "council max_fix_rounds ({max_fix_rounds}) exceeds hard cap {HARD_MAX_FIX_ROUNDS}"
            )));
        }
        if expected_judges.is_empty() || expected_judges.len() > MAX_COUNCIL_JUDGES {
            return Err(CoreError::InvalidConfig(format!(
                "council expected_judges must have 1..={MAX_COUNCIL_JUDGES} entries (got {})",
                expected_judges.len()
            )));
        }
        let mut unique = BTreeSet::new();
        for judge in &expected_judges {
            let trimmed = judge.trim();
            if trimmed.is_empty() {
                return Err(CoreError::InvalidConfig(
                    "council expected_judges must not contain empty judge_id".to_owned(),
                ));
            }
            if !unique.insert(trimmed.to_owned()) {
                return Err(CoreError::InvalidConfig(format!(
                    "duplicate judge_id '{trimmed}' in council expected_judges"
                )));
            }
        }
        Ok(Self {
            head_sha,
            max_fix_rounds,
            fix_round: 0,
            expected_judges,
            judge_submissions: BTreeMap::new(),
            trace_audit: None,
            appeals: BTreeMap::new(),
            fix_verifications: BTreeMap::new(),
        })
    }

    /// Records a Stage 1 blind judge submission.
    pub fn submit_judge(&mut self, submission: JudgeSubmission) -> Result<(), CoreError> {
        if !self.expected_judges.contains(&submission.judge_id) {
            return Err(CoreError::InvalidConfig(format!(
                "unexpected judge_id '{}'; expected one of {:?}",
                submission.judge_id, self.expected_judges
            )));
        }
        if submission.strengths.len() > 3 {
            return Err(CoreError::InvalidConfig(format!(
                "Stage 1 judge '{}' submitted {} strengths (max 3)",
                submission.judge_id,
                submission.strengths.len()
            )));
        }
        if submission.weaknesses.len() > 3 {
            return Err(CoreError::InvalidConfig(format!(
                "Stage 1 judge '{}' submitted {} weaknesses (max 3)",
                submission.judge_id,
                submission.weaknesses.len()
            )));
        }
        if submission.category_scores.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "Stage 1 judge '{}' must provide category_scores",
                submission.judge_id
            )));
        }
        let mut total_score: u32 = 0;
        for (cat, &pts) in &submission.category_scores {
            if let Some((_, max_pts)) = DEFAULT_COUNCIL_RUBRIC_CATEGORIES
                .iter()
                .find(|(name, _)| *name == cat.as_str())
                && pts > *max_pts
            {
                return Err(CoreError::InvalidConfig(format!(
                    "Stage 1 judge '{}' category '{}' score {} exceeds max {max_pts}",
                    submission.judge_id, cat, pts
                )));
            }
            total_score = total_score.checked_add(pts).ok_or_else(|| {
                CoreError::InvalidConfig("category_scores overflowed u32".to_owned())
            })?;
        }
        if total_score > DEFAULT_RUBRIC_MAX_SCORE {
            return Err(CoreError::InvalidConfig(format!(
                "Stage 1 judge '{}' category_scores sum ({total_score}) exceeds rubric max ({DEFAULT_RUBRIC_MAX_SCORE})",
                submission.judge_id
            )));
        }
        let mut seen_finding_ids = BTreeSet::new();
        for finding in &submission.findings {
            if finding.id.trim().is_empty() {
                return Err(CoreError::InvalidConfig(
                    "Stage 1 finding id must not be empty".to_owned(),
                ));
            }
            if finding.file.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "Stage 1 finding '{}' file must not be empty",
                    finding.id
                )));
            }
            if finding.mechanism.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "Stage 1 finding '{}' mechanism must not be empty",
                    finding.id
                )));
            }
            if matches!(finding.severity, FindingSeverity::P0 | FindingSeverity::P1) {
                for (field, value) in [
                    ("trigger_scenario", &finding.trigger_scenario),
                    ("root_cause", &finding.root_cause),
                ] {
                    if value.as_deref().is_none_or(|v| v.trim().is_empty()) {
                        return Err(CoreError::InvalidConfig(format!(
                            "Stage 1 {:?} finding '{}' must include a non-empty {field}",
                            finding.severity, finding.id
                        )));
                    }
                }
            }
            if !seen_finding_ids.insert(finding.id.as_str()) {
                return Err(CoreError::InvalidConfig(format!(
                    "duplicate Stage 1 finding id '{}' from judge '{}'",
                    finding.id, submission.judge_id
                )));
            }
        }
        self.judge_submissions
            .insert(submission.judge_id.clone(), submission);
        Ok(())
    }

    /// Records a Stage 2 read-only trace audit classification and determines Stage 3 appeal routing.
    /// Same as [`Self::submit_trace_audit_with_changed_files`] with no changed files.
    pub fn submit_trace_audit(
        &mut self,
        submission: TraceAuditSubmission,
    ) -> Result<TraceAuditOutcome, CoreError> {
        self.submit_trace_audit_with_changed_files(submission, &[])
    }

    /// As [`Self::submit_trace_audit`], and refuses `BaselineProven` on a P0/P1 finding whose
    /// `file` (with `\` as `/` and a leading `./` dropped) is one of `changed_files`, the
    /// repo-relative paths the run changed in `base..head`: a file the run touched is not
    /// baseline, so the auditor must use `AppealDefensible` or `Concede`. Nothing is recorded
    /// when a submission is refused.
    pub fn submit_trace_audit_with_changed_files(
        &mut self,
        submission: TraceAuditSubmission,
        changed_files: &[String],
    ) -> Result<TraceAuditOutcome, CoreError> {
        let normalize = |p: &str| {
            let p = p.trim().replace('\\', "/");
            p.strip_prefix("./")
                .map_or_else(|| p.clone(), ToOwned::to_owned)
        };
        let changed: BTreeSet<String> = changed_files.iter().map(|f| normalize(f)).collect();
        let missing_judges: Vec<&str> = self
            .expected_judges
            .iter()
            .filter(|j| !self.judge_submissions.contains_key(j.as_str()))
            .map(String::as_str)
            .collect();
        if !missing_judges.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "cannot submit Stage 2 trace_audit before all expected Stage 1 judges submit (missing: {})",
                missing_judges.join(", ")
            )));
        }

        // Map (judge_id, finding_id) -> &CouncilFinding from Stage 1 submissions.
        let mut stage1_findings: BTreeMap<(&str, &str), &CouncilFinding> = BTreeMap::new();
        for (judge_id, sub) in &self.judge_submissions {
            for finding in &sub.findings {
                stage1_findings.insert((judge_id.as_str(), finding.id.as_str()), finding);
            }
        }

        let mut seen_entries: BTreeSet<(&str, &str)> = BTreeSet::new();
        let mut baseline_withdrawn = Vec::new();
        let mut conceded = Vec::new();
        let mut appeal_targets: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for entry in &submission.entries {
            let key = (entry.judge_id.as_str(), entry.finding_id.as_str());
            let Some(&finding) = stage1_findings.get(&key) else {
                return Err(CoreError::InvalidConfig(format!(
                    "trace_audit entry references unknown finding '{}' for judge '{}'",
                    entry.finding_id, entry.judge_id
                )));
            };
            if !seen_entries.insert(key) {
                return Err(CoreError::InvalidConfig(format!(
                    "duplicate trace_audit entry for ({}, {})",
                    entry.judge_id, entry.finding_id
                )));
            }
            if entry.rationale.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "trace_audit entry for '{}' must include a non-empty rationale",
                    entry.finding_id
                )));
            }
            match entry.disposition {
                TriageDisposition::BaselineProven => {
                    if matches!(finding.severity, FindingSeverity::P0 | FindingSeverity::P1)
                        && changed.contains(&normalize(&finding.file))
                    {
                        return Err(CoreError::InvalidConfig(format!(
                            "trace_audit entry '{}' is BASELINE_PROVEN on '{}', a file this run changed; use APPEAL_DEFENSIBLE (appeal_defensible) or CONCEDE (concede) instead",
                            entry.finding_id, finding.file
                        )));
                    }
                    baseline_withdrawn.push(entry.finding_id.clone());
                }
                TriageDisposition::Concede => {
                    conceded.push(entry.finding_id.clone());
                }
                TriageDisposition::AppealDefensible => {
                    if entry.appeal_bullets.is_empty() {
                        return Err(CoreError::InvalidConfig(format!(
                            "APPEAL_DEFENSIBLE entry '{}' must include at least one anonymized appeal bullet",
                            entry.finding_id
                        )));
                    }
                    validate_appeal_bullets(&entry.appeal_bullets)?;
                    if matches!(finding.severity, FindingSeverity::P0 | FindingSeverity::P1) {
                        appeal_targets
                            .entry(entry.judge_id.clone())
                            .or_default()
                            .push(entry.finding_id.clone());
                    }
                }
            }
        }

        // Every Stage 1 P0 and P1 finding MUST be triaged.
        for ((judge_id, finding_id), finding) in &stage1_findings {
            if matches!(finding.severity, FindingSeverity::P0 | FindingSeverity::P1)
                && !seen_entries.contains(&(*judge_id, *finding_id))
            {
                return Err(CoreError::InvalidConfig(format!(
                    "trace_audit is missing mandatory triage entry for {:?} finding '{}' raised by '{}'",
                    finding.severity, finding_id, judge_id
                )));
            }
        }

        let outcome = TraceAuditOutcome {
            needs_stage3_appeal: !appeal_targets.is_empty(),
            appeal_targets,
            baseline_withdrawn,
            conceded,
        };
        self.trace_audit = Some(submission);
        self.appeals.clear();
        self.fix_verifications.clear();
        Ok(outcome)
    }

    /// Records a Stage 3 appeal ruling from a targeted raising judge.
    pub fn submit_appeal(&mut self, submission: AppealSubmission) -> Result<(), CoreError> {
        if self.trace_audit.is_none() {
            return Err(CoreError::InvalidConfig(
                "cannot submit Stage 3 appeal before Stage 2 trace_audit".to_owned(),
            ));
        }
        let targets = self.appeal_targets_map();
        let Some(expected_ids) = targets.get(&submission.judge_id) else {
            return Err(CoreError::PermissionDenied {
                actor: submission.judge_id,
                action: "submit_appeal",
                reason: "judge has no APPEAL_DEFENSIBLE P0/P1 findings targeted for Stage 3 appeal"
                    .to_owned(),
            });
        };

        let expected_set: BTreeSet<&str> = expected_ids.iter().map(String::as_str).collect();
        let mut seen = BTreeSet::new();
        for dec in &submission.decisions {
            if !expected_set.contains(dec.finding_id.as_str()) {
                return Err(CoreError::InvalidConfig(format!(
                    "Stage 3 appeal from '{}' references finding '{}' not targeted for this judge",
                    submission.judge_id, dec.finding_id
                )));
            }
            if !seen.insert(dec.finding_id.as_str()) {
                return Err(CoreError::InvalidConfig(format!(
                    "duplicate Stage 3 appeal decision for finding '{}'",
                    dec.finding_id
                )));
            }
        }
        for exp in &expected_set {
            if !seen.contains(exp) {
                return Err(CoreError::InvalidConfig(format!(
                    "Stage 3 appeal from '{}' is missing decision for targeted finding '{exp}'",
                    submission.judge_id
                )));
            }
        }
        if let Some(adj) = submission.adjusted_total_score
            && adj > DEFAULT_RUBRIC_MAX_SCORE
        {
            return Err(CoreError::InvalidConfig(format!(
                "adjusted_total_score ({adj}) exceeds rubric max ({DEFAULT_RUBRIC_MAX_SCORE})"
            )));
        }

        self.appeals.insert(submission.judge_id.clone(), submission);
        Ok(())
    }

    /// Transitions into bounded remediation Fix Round `fix_round + 1` targeting ONLY raising judges.
    pub fn start_fix_round(&mut self, new_head_sha: String) -> Result<FixRoundDispatch, CoreError> {
        if new_head_sha.trim().is_empty() {
            return Err(CoreError::InvalidConfig(
                "new_head_sha must not be empty when starting a fix round".to_owned(),
            ));
        }
        if self.fix_round >= self.max_fix_rounds {
            return Err(CoreError::InvalidConfig(format!(
                "max_fix_rounds ({}) already reached; escalate to owner instead of looping",
                self.max_fix_rounds
            )));
        }
        if !self.is_stage1_complete() || self.trace_audit.is_none() || !self.is_stage3_complete() {
            return Err(CoreError::InvalidConfig(
                "cannot start fix round before Stage 1, Stage 2, and required Stage 3 appeals finish"
                    .to_owned(),
            ));
        }

        let surviving = self.surviving_findings(true);
        if surviving.is_empty() {
            return Err(CoreError::InvalidConfig(
                "no surviving P0/P1 findings require remediation".to_owned(),
            ));
        }

        let mut target_judges: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for sf in &surviving {
            target_judges
                .entry(sf.judge_id.clone())
                .or_default()
                .push(sf.finding_id.clone());
        }

        self.fix_round += 1;
        self.head_sha.clone_from(&new_head_sha);
        self.fix_verifications.clear();

        Ok(FixRoundDispatch {
            fix_round: self.fix_round,
            head_sha: new_head_sha,
            target_judges,
        })
    }

    /// Records a narrow `fix_verify` submission for surviving findings after remediation.
    pub fn submit_fix_verify(&mut self, submission: FixVerifySubmission) -> Result<(), CoreError> {
        if self.fix_round == 0 {
            return Err(CoreError::InvalidConfig(
                "cannot submit fix_verify before start_fix_round".to_owned(),
            ));
        }
        if submission.fix_round != self.fix_round {
            return Err(CoreError::InvalidConfig(format!(
                "fix_verify fix_round ({}) does not match active fix_round ({})",
                submission.fix_round, self.fix_round
            )));
        }

        let pre_fix = self.surviving_findings(false);
        let mut expected_by_judge: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for sf in &pre_fix {
            expected_by_judge
                .entry(sf.judge_id.as_str())
                .or_default()
                .insert(sf.finding_id.as_str());
        }

        let Some(expected_ids) = expected_by_judge.get(submission.judge_id.as_str()) else {
            return Err(CoreError::PermissionDenied {
                actor: submission.judge_id,
                action: "submit_fix_verify",
                reason: "judge has no surviving P0/P1 findings targeted in this fix round"
                    .to_owned(),
            });
        };

        let mut seen = BTreeSet::new();
        for item in &submission.items {
            if !expected_ids.contains(item.finding_id.as_str()) {
                return Err(CoreError::InvalidConfig(format!(
                    "fix_verify from '{}' references finding '{}' not targeted for this judge",
                    submission.judge_id, item.finding_id
                )));
            }
            if !seen.insert(item.finding_id.as_str()) {
                return Err(CoreError::InvalidConfig(format!(
                    "duplicate fix_verify item for finding '{}'",
                    item.finding_id
                )));
            }
        }
        for exp in expected_ids {
            if !seen.contains(exp) {
                return Err(CoreError::InvalidConfig(format!(
                    "fix_verify from '{}' is missing verification for finding '{exp}'",
                    submission.judge_id
                )));
            }
        }

        self.fix_verifications
            .insert(submission.judge_id.clone(), submission);
        Ok(())
    }

    /// Evaluates whether `[done]` is allowed, remediation must trigger, or owner escalation is required.
    pub fn evaluate_gate(&self, hard_gates_passed: bool) -> CouncilGateDecision {
        if !self.is_stage1_complete() {
            let missing: Vec<&str> = self
                .expected_judges
                .iter()
                .filter(|j| !self.judge_submissions.contains_key(j.as_str()))
                .map(String::as_str)
                .collect();
            return CouncilGateDecision::Pending {
                reason: format!(
                    "Waiting for Stage 1 blind judge submission(s) from: {}",
                    missing.join(", ")
                ),
            };
        }
        if self.trace_audit.is_none() {
            return CouncilGateDecision::Pending {
                reason: "Waiting for Stage 2 read-only trace audit submission.".to_owned(),
            };
        }
        if !self.is_stage3_complete() {
            let targets = self.appeal_targets_map();
            let missing: Vec<&str> = targets
                .keys()
                .filter(|j| !self.appeals.contains_key(j.as_str()))
                .map(String::as_str)
                .collect();
            return CouncilGateDecision::Pending {
                reason: format!(
                    "Waiting for Stage 3 appeal ruling(s) from: {}",
                    missing.join(", ")
                ),
            };
        }
        if self.fix_round > 0 && !self.is_fix_verify_complete() {
            let pre_fix = self.surviving_findings(false);
            let missing: BTreeSet<&str> = pre_fix
                .iter()
                .map(|sf| sf.judge_id.as_str())
                .filter(|j| {
                    self.fix_verifications
                        .get(*j)
                        .is_none_or(|fv| fv.fix_round != self.fix_round)
                })
                .collect();
            let list: Vec<&str> = missing.into_iter().collect();
            return CouncilGateDecision::Pending {
                reason: format!(
                    "Waiting for Fix Round {} targeted fix_verify from: {}",
                    self.fix_round,
                    list.join(", ")
                ),
            };
        }
        if !hard_gates_passed {
            return CouncilGateDecision::BlockedHardGates {
                reason: "Hard Gates (run_check full / blast-radius / verification packs) must pass on HEAD before council approval.".to_owned(),
            };
        }

        let surviving = self.surviving_findings(true);
        if surviving.is_empty() {
            return CouncilGateDecision::AllowDone {
                panel_mean: self.panel_mean(),
                hard_gates_passed: true,
            };
        }

        if self.fix_round < self.max_fix_rounds {
            let raising_judges: Vec<String> = surviving
                .iter()
                .map(|sf| sf.judge_id.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            return CouncilGateDecision::TriggerRemediation {
                fix_round: self.fix_round + 1,
                surviving_findings: surviving,
                raising_judges,
            };
        }

        let count = surviving.len();
        CouncilGateDecision::EscalateToOwner {
            surviving_findings: surviving,
            summary: self.to_run_summary_inner(hard_gates_passed, CouncilFinalVerdict::Escalated),
            reason: format!(
                "{count} P0/P1 finding(s) remain unresolved after {} bounded remediation round(s) (max_fix_rounds={}). Escalating to owner instead of looping.",
                self.fix_round, self.max_fix_rounds
            ),
        }
    }

    /// Builds a [`CouncilRunSummary`] snapshot suitable for persistence, Hub UI, and PR bodies.
    pub fn to_run_summary(&self, hard_gates_passed: bool) -> CouncilRunSummary {
        let verdict = match self.evaluate_gate(hard_gates_passed) {
            CouncilGateDecision::Pending { .. } => CouncilFinalVerdict::Pending,
            CouncilGateDecision::BlockedHardGates { .. }
            | CouncilGateDecision::TriggerRemediation { .. } => CouncilFinalVerdict::Rework,
            CouncilGateDecision::EscalateToOwner { .. } => CouncilFinalVerdict::Escalated,
            CouncilGateDecision::AllowDone { .. } => {
                let all_ship = !self.judge_submissions.is_empty()
                    && self
                        .judge_submissions
                        .values()
                        .all(|s| s.verdict == CouncilVerdict::Ship);
                if all_ship {
                    CouncilFinalVerdict::Ship
                } else {
                    CouncilFinalVerdict::ShipWithCleanup
                }
            }
        };
        self.to_run_summary_inner(hard_gates_passed, verdict)
    }

    /// The submission this council waits on next, and who owes it.
    pub fn awaiting(&self) -> CouncilAwaiting {
        let owed: Vec<String> = self
            .expected_judges
            .iter()
            .filter(|j| !self.judge_submissions.contains_key(j.as_str()))
            .cloned()
            .collect();
        if !owed.is_empty() {
            return CouncilAwaiting::Judges(owed);
        }
        if self.trace_audit.is_none() {
            return CouncilAwaiting::TraceAudit;
        }
        let owed: Vec<String> = self
            .appeal_targets_map()
            .into_keys()
            .filter(|j| !self.appeals.contains_key(j.as_str()))
            .collect();
        if !owed.is_empty() {
            return CouncilAwaiting::Appeals(owed);
        }
        if self.fix_round > 0 {
            let mut owed: Vec<String> = self
                .surviving_findings(false)
                .into_iter()
                .map(|sf| sf.judge_id)
                .filter(|j| {
                    self.fix_verifications
                        .get(j)
                        .is_none_or(|fv| fv.fix_round != self.fix_round)
                })
                .collect();
            owed.sort();
            owed.dedup();
            if !owed.is_empty() {
                return CouncilAwaiting::FixVerify(owed);
            }
        }
        CouncilAwaiting::Nothing
    }

    fn is_stage1_complete(&self) -> bool {
        self.expected_judges
            .iter()
            .all(|j| self.judge_submissions.contains_key(j.as_str()))
    }

    fn appeal_targets_map(&self) -> BTreeMap<String, Vec<String>> {
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let Some(ref audit) = self.trace_audit else {
            return map;
        };
        for entry in &audit.entries {
            if entry.disposition != TriageDisposition::AppealDefensible {
                continue;
            }
            let stage1_sev = self
                .judge_submissions
                .get(&entry.judge_id)
                .and_then(|sub| sub.findings.iter().find(|f| f.id == entry.finding_id))
                .map_or(entry.severity, |f| f.severity);
            if matches!(stage1_sev, FindingSeverity::P0 | FindingSeverity::P1) {
                map.entry(entry.judge_id.clone())
                    .or_default()
                    .push(entry.finding_id.clone());
            }
        }
        map
    }

    fn is_stage3_complete(&self) -> bool {
        let targets = self.appeal_targets_map();
        targets
            .keys()
            .all(|judge_id| self.appeals.contains_key(judge_id.as_str()))
    }

    fn is_fix_verify_complete(&self) -> bool {
        let pre_fix = self.surviving_findings(false);
        pre_fix.iter().all(|sf| {
            self.fix_verifications
                .get(&sf.judge_id)
                .is_some_and(|fv| fv.fix_round == self.fix_round)
        })
    }

    fn surviving_findings(&self, apply_fix_verify: bool) -> Vec<SurvivingFinding> {
        let Some(ref audit) = self.trace_audit else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in &audit.entries {
            let Some(finding) = self
                .judge_submissions
                .get(&entry.judge_id)
                .and_then(|sub| sub.findings.iter().find(|f| f.id == entry.finding_id))
            else {
                continue;
            };
            if !matches!(finding.severity, FindingSeverity::P0 | FindingSeverity::P1) {
                continue;
            }
            let stands_after_triage = match entry.disposition {
                TriageDisposition::BaselineProven => false,
                TriageDisposition::Concede => true,
                TriageDisposition::AppealDefensible => {
                    let ruling = self
                        .appeals
                        .get(&entry.judge_id)
                        .and_then(|a| {
                            a.decisions
                                .iter()
                                .find(|d| d.finding_id == entry.finding_id)
                        })
                        .map(|d| d.ruling);
                    matches!(ruling, Some(AppealRuling::Dismiss))
                }
            };
            if !stands_after_triage {
                continue;
            }
            if apply_fix_verify && self.fix_round > 0 {
                let resolved = self
                    .fix_verifications
                    .get(&entry.judge_id)
                    .filter(|fv| fv.fix_round == self.fix_round)
                    .and_then(|fv| fv.items.iter().find(|i| i.finding_id == entry.finding_id))
                    .is_some_and(|i| i.status == FixVerifyStatus::Resolved);
                if resolved {
                    continue;
                }
            }
            out.push(SurvivingFinding {
                finding_id: finding.id.clone(),
                judge_id: entry.judge_id.clone(),
                severity: finding.severity,
                file: finding.file.clone(),
                line: finding.line,
                mechanism: finding.mechanism.clone(),
                disposition: entry.disposition,
            });
        }
        out
    }

    fn judge_initial_and_final_scores(&self, judge_id: &str, sub: &JudgeSubmission) -> (u32, u32) {
        let initial: u32 = sub.category_scores.values().copied().sum();
        let final_score = if let Some(appeal) = self.appeals.get(judge_id) {
            if let Some(adj) = appeal.adjusted_total_score {
                adj.min(DEFAULT_RUBRIC_MAX_SCORE)
            } else {
                let delta: i32 = appeal.decisions.iter().map(|d| d.score_delta).sum();
                initial
                    .saturating_add_signed(delta)
                    .min(DEFAULT_RUBRIC_MAX_SCORE)
            }
        } else {
            initial
        };
        (initial, final_score)
    }

    fn panel_mean(&self) -> f64 {
        let mut total = 0.0;
        let mut count: u32 = 0;
        for judge_id in &self.expected_judges {
            if let Some(sub) = self.judge_submissions.get(judge_id) {
                let (_, final_score) = self.judge_initial_and_final_scores(judge_id, sub);
                total += f64::from(final_score);
                count += 1;
            }
        }
        if count == 0 {
            0.0
        } else {
            total / f64::from(count)
        }
    }

    fn initial_panel_mean(&self) -> f64 {
        let mut total = 0.0;
        let mut count: u32 = 0;
        for judge_id in &self.expected_judges {
            if let Some(sub) = self.judge_submissions.get(judge_id) {
                let (initial_score, _) = self.judge_initial_and_final_scores(judge_id, sub);
                total += f64::from(initial_score);
                count += 1;
            }
        }
        if count == 0 {
            0.0
        } else {
            total / f64::from(count)
        }
    }

    fn collect_judge_summaries(&self) -> Vec<CouncilJudgeSummary> {
        let mut judges = Vec::new();
        for judge_id in &self.expected_judges {
            if let Some(sub) = self.judge_submissions.get(judge_id) {
                let (initial_score, final_score) =
                    self.judge_initial_and_final_scores(judge_id, sub);
                judges.push(CouncilJudgeSummary {
                    judge_id: sub.judge_id.clone(),
                    family: sub.family.clone(),
                    verdict: sub.verdict,
                    initial_score,
                    final_score,
                    category_scores: sub.category_scores.clone(),
                    strengths: sub.strengths.clone(),
                    weaknesses: sub.weaknesses.clone(),
                });
            }
        }
        judges
    }

    fn collect_triage_counts(&self) -> CouncilTriageCounts {
        let mut triage_counts = CouncilTriageCounts::default();
        if let Some(ref audit) = self.trace_audit {
            for entry in &audit.entries {
                match entry.disposition {
                    TriageDisposition::Concede => triage_counts.conceded += 1,
                    TriageDisposition::BaselineProven => triage_counts.baseline_proven += 1,
                    TriageDisposition::AppealDefensible => {
                        match self
                            .appeals
                            .get(&entry.judge_id)
                            .and_then(|a| {
                                a.decisions
                                    .iter()
                                    .find(|d| d.finding_id == entry.finding_id)
                            })
                            .map(|d| d.ruling)
                        {
                            Some(AppealRuling::Uphold) => triage_counts.appealed_upheld += 1,
                            Some(AppealRuling::Dismiss) => triage_counts.appealed_dismissed += 1,
                            None => {}
                        }
                    }
                }
            }
        }
        triage_counts
    }

    fn collect_finding_views(&self) -> Vec<CouncilFindingView> {
        let mut findings = Vec::new();
        for judge_id in &self.expected_judges {
            let Some(sub) = self.judge_submissions.get(judge_id) else {
                continue;
            };
            for f in &sub.findings {
                let disposition = self.trace_audit.as_ref().and_then(|audit| {
                    audit
                        .entries
                        .iter()
                        .find(|e| e.judge_id == *judge_id && e.finding_id == f.id)
                        .map(|e| e.disposition)
                });
                let appeal_ruling = self.appeals.get(judge_id).and_then(|a| {
                    a.decisions
                        .iter()
                        .find(|d| d.finding_id == f.id)
                        .map(|d| d.ruling)
                });
                let fix_status = self.fix_verifications.get(judge_id).and_then(|fv| {
                    fv.items
                        .iter()
                        .find(|i| i.finding_id == f.id)
                        .map(|i| i.status)
                });
                findings.push(CouncilFindingView {
                    id: f.id.clone(),
                    judge_id: judge_id.clone(),
                    severity: f.severity,
                    file: f.file.clone(),
                    line: f.line,
                    mechanism: f.mechanism.clone(),
                    rule5_tag: f.rule5_tag,
                    disposition,
                    appeal_ruling,
                    fix_status,
                });
            }
        }
        findings
    }

    fn to_run_summary_inner(
        &self,
        hard_gates_passed: bool,
        final_verdict: CouncilFinalVerdict,
    ) -> CouncilRunSummary {
        let judges = self.collect_judge_summaries();
        let triage_counts = self.collect_triage_counts();
        let findings = self.collect_finding_views();

        let panel_mean = self.panel_mean();
        let remediation_delta = (self.fix_round > 0).then(|| {
            let mut resolved_count = 0;
            let mut still_open_count = 0;
            for fv in self.fix_verifications.values() {
                for item in &fv.items {
                    match item.status {
                        FixVerifyStatus::Resolved => resolved_count += 1,
                        FixVerifyStatus::StillOpen => still_open_count += 1,
                    }
                }
            }
            CouncilRemediationDelta {
                fix_round: self.fix_round,
                resolved_count,
                still_open_count,
                initial_mean: self.initial_panel_mean(),
                final_mean: panel_mean,
            }
        });

        let status = match final_verdict {
            CouncilFinalVerdict::Ship | CouncilFinalVerdict::ShipWithCleanup => "passed",
            CouncilFinalVerdict::Rework => "remediation_required",
            CouncilFinalVerdict::Escalated => "escalated",
            CouncilFinalVerdict::Pending => "pending",
        };
        let rounds = vec![CouncilRoundSummary {
            round_id: format!("r{}", self.fix_round + 1),
            head_sha: self.head_sha.clone(),
            fix_round: self.fix_round,
            panel_mean,
            hard_gates_passed,
            status: status.to_owned(),
        }];

        CouncilRunSummary {
            head_sha: self.head_sha.clone(),
            rounds,
            judges,
            panel_mean,
            hard_gates_passed,
            triage_counts,
            remediation_delta,
            final_verdict,
            findings,
        }
    }
}

fn council_verdict_label(v: CouncilVerdict) -> &'static str {
    match v {
        CouncilVerdict::Ship => "ship",
        CouncilVerdict::ShipWithCleanup => "ship_with_cleanup",
        CouncilVerdict::Rework => "rework",
    }
}

fn council_final_verdict_label(v: CouncilFinalVerdict) -> &'static str {
    match v {
        CouncilFinalVerdict::Pending => "pending",
        CouncilFinalVerdict::Ship => "ship",
        CouncilFinalVerdict::ShipWithCleanup => "ship_with_cleanup",
        CouncilFinalVerdict::Rework => "rework",
        CouncilFinalVerdict::Escalated => "escalated",
    }
}

fn finding_severity_label(s: FindingSeverity) -> &'static str {
    match s {
        FindingSeverity::P0 => "P0",
        FindingSeverity::P1 => "P1",
        FindingSeverity::P2 => "P2",
    }
}

fn model_family_label(family: &ModelFamily) -> String {
    match family {
        ModelFamily::Anthropic => "Anthropic".to_owned(),
        ModelFamily::OpenAi => "OpenAI".to_owned(),
        ModelFamily::Google => "Google".to_owned(),
        ModelFamily::Other(other) => other.clone(),
    }
}

/// Formats a compact Markdown council scorecard for `#main [done]` and auto-opened PR bodies,
/// redacting any secrets and omitting raw `.swarm/` paths.
pub fn format_council_pr_summary(summary: &CouncilRunSummary, secrets: &[String]) -> String {
    if summary.rounds.is_empty() && summary.judges.is_empty() && summary.findings.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    let hard_gates = if summary.hard_gates_passed {
        "PASS"
    } else {
        "FAIL"
    };
    let _ = writeln!(out, "### Council Scorecard\n");
    let _ = writeln!(
        out,
        "- **Panel Mean:** **{:.1} / 100** · **Verdict:** `{}` · **Hard Gates:** {}",
        summary.panel_mean,
        council_final_verdict_label(summary.final_verdict),
        hard_gates
    );

    if let Some(ref delta) = summary.remediation_delta {
        let diff = delta.final_mean - delta.initial_mean;
        let sign = if diff >= 0.0 { "+" } else { "" };
        let _ = writeln!(
            out,
            "- **Remediation Delta (Fix Round {}):** {:.1} -> {:.1} / 100 ({}{:.1} pts; {} resolved, {} still open)",
            delta.fix_round,
            delta.initial_mean,
            delta.final_mean,
            sign,
            diff,
            delta.resolved_count,
            delta.still_open_count
        );
    }

    let t = &summary.triage_counts;
    let _ = writeln!(
        out,
        "- **Triage:** {} conceded · {} baseline-proven · {} appealed upheld · {} appealed dismissed",
        t.conceded, t.baseline_proven, t.appealed_upheld, t.appealed_dismissed
    );

    if !summary.judges.is_empty() {
        let _ = writeln!(
            out,
            "\n| Judge | Family | Verdict | Score |\n| --- | --- | --- | ---: |"
        );
        for judge in summary.judges.iter().take(MAX_COUNCIL_JUDGES) {
            let score_col = if judge.initial_score == judge.final_score {
                format!("{} / 100", judge.final_score)
            } else {
                format!(
                    "{} / 100 (initial {})",
                    judge.final_score, judge.initial_score
                )
            };
            let _ = writeln!(
                out,
                "| `{}` | {} | `{}` | {} |",
                judge.judge_id,
                model_family_label(&judge.family),
                council_verdict_label(judge.verdict),
                score_col
            );
        }
    }

    if !summary.findings.is_empty() {
        let _ = writeln!(out, "\n#### Key Findings ({})", summary.findings.len());
        for f in summary.findings.iter().take(10) {
            let loc = match f.line {
                Some(line) => format!("{}:{line}", f.file),
                None => f.file.clone(),
            };
            let clean_mech = f.mechanism.replace('\n', " ");
            let _ = writeln!(
                out,
                "- **[{}]** `{}` (`{}`): {}",
                finding_severity_label(f.severity),
                loc,
                f.judge_id,
                clean_mech
            );
        }
    }

    crate::core::jev::sanitize_report_markdown(out.trim_end(), secrets)
}

// =========================================================================
// Lightweight Parallel `/council` Spec Review (T1: `feat-spec-council`)
// =========================================================================

/// Maximum score on the lightweight spec-council `/10` scale.
pub const MAX_SPEC_COUNCIL_SCORE: u8 = 10;

/// Hard cap on concrete blocking findings per spec-council delegate.
pub const MAX_SPEC_COUNCIL_FINDINGS: usize = 3;

/// Resolved trigger decision for lightweight parallel `/council` spec review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SpecCouncilTriggerDecision {
    Active { reason: String },
    Off { reason: String },
}

impl SpecCouncilTriggerDecision {
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. })
    }
}

/// Resolves whether a PDD ticket triggers the lightweight parallel `/council` spec review.
///
/// Active on every [`ProofTier::Standard`] and [`ProofTier::Formal`] run in
/// [`WorkflowMode::Standard`] unless explicitly disabled by `--no-spec-council`
/// (`cli_no_spec_council == true`) or `[council].spec_council = false`.
/// Off on [`ProofTier::Fast`], [`WorkflowMode::QuickFix`], and [`WorkflowMode::DesignIteration`].
#[must_use]
pub fn resolve_spec_council_trigger(
    proof_tier: ProofTier,
    workflow_mode: WorkflowMode,
    cli_no_spec_council: bool,
    config_spec_council: bool,
) -> SpecCouncilTriggerDecision {
    if cli_no_spec_council {
        return SpecCouncilTriggerDecision::Off {
            reason: "Spec council explicitly disabled via --no-spec-council.".to_owned(),
        };
    }
    if !config_spec_council {
        return SpecCouncilTriggerDecision::Off {
            reason: "Spec council disabled via [council].spec_council = false.".to_owned(),
        };
    }
    if workflow_mode != WorkflowMode::Standard {
        return SpecCouncilTriggerDecision::Off {
            reason: format!(
                "Spec council is off for workflow_mode '{}'.",
                workflow_mode.as_str()
            ),
        };
    }
    match proof_tier {
        ProofTier::Fast => SpecCouncilTriggerDecision::Off {
            reason: "Spec council is off for ProofTier::Fast.".to_owned(),
        },
        ProofTier::Standard | ProofTier::Formal => SpecCouncilTriggerDecision::Active {
            reason: format!(
                "Lightweight parallel /council spec review active for {proof_tier:?} run in standard mode."
            ),
        },
    }
}

/// Outcome of selecting 2..=3 distinct healthy model-family delegates for lightweight spec council.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SpecCouncilPanelSelection {
    /// 2..=3 distinct healthy flagship model families selected.
    Ready { delegates: Vec<CouncilJudgeSpec> },
    /// Fewer than 2 distinct healthy families exist; skip cleanly without deadlocking or faking a panel.
    SingleFamilySkipped {
        available_families: Vec<ModelFamily>,
        reason: String,
    },
}

/// Selects up to `config.council.effective_spec_council_max_delegates()` (clamped `2..=3`)
/// distinct healthy model-family delegates for lightweight parallel spec review.
#[must_use]
pub fn select_spec_council_delegates(
    config: &ModelsConfig,
    healthy_providers: &[ProviderId],
) -> SpecCouncilPanelSelection {
    let mut by_family: Vec<(ModelFamily, CouncilJudgeSpec)> = Vec::new();
    let configured_targets = config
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

    for target in configured_targets {
        if !is_provider_healthy(&target.provider, healthy_providers) {
            continue;
        }
        let family = classify_model_family(&target.provider, &target.model);
        if by_family.iter().any(|(existing, _)| existing == &family) {
            continue;
        }
        by_family.push((
            family,
            CouncilJudgeSpec {
                driver: target.driver.clone(),
                provider: target.provider.clone(),
                model: target.model.clone(),
                command: target.command.clone(),
                reasoning_effort: target.reasoning_effort,
                billing: target.billing,
            },
        ));
    }

    let max_delegates = config.council.effective_spec_council_max_delegates();
    if by_family.len() >= MIN_SPEC_COUNCIL_DELEGATES {
        let delegates = by_family
            .into_iter()
            .take(max_delegates)
            .map(|(_, spec)| spec)
            .collect();
        return SpecCouncilPanelSelection::Ready { delegates };
    }

    let available_families: Vec<ModelFamily> = by_family.into_iter().map(|(f, _)| f).collect();
    let reason = if available_families.is_empty() {
        "No healthy configured provider families are available for lightweight spec council; skipping cleanly so @reviewer can review without deadlock.".to_owned()
    } else {
        format!(
            "Only 1 healthy configured model family ({:?}) is available for lightweight spec council; skipping cleanly instead of faking a same-family panel.",
            available_families[0]
        )
    };
    SpecCouncilPanelSelection::SingleFamilySkipped {
        available_families,
        reason,
    }
}

/// Returns `true` when `role_or_member` names a lightweight spec-council delegate (`spec-council-*`
/// or `spec-challenger`).
#[must_use]
pub fn is_spec_challenger_name(role_or_member: &str) -> bool {
    let lower = role_or_member.trim().to_ascii_lowercase();
    lower == "spec-challenger"
        || lower == "spec_challenger"
        || lower == "spec-council"
        || lower == "spec_council"
        || lower.starts_with("spec-council-")
        || lower.starts_with("spec_council_")
        || lower.starts_with("spec-challenger-")
        || lower.starts_with("spec_challenger_")
}

/// Defense-in-depth MCP read-only/blind guard for `spec-council-*` delegates: blocks `read_board`,
/// `pdd`, `run_check`, `verify`, and all non-`spec_review` tools/stages; allows only
/// `council_submit{stage:"spec_review", ...}` without `.swarm/**` path references.
pub fn check_spec_challenger_mcp_access(
    role_or_member: &str,
    tool_name: &str,
    args: &Value,
) -> Result<(), CoreError> {
    if !is_spec_challenger_name(role_or_member) {
        return Ok(());
    }
    let tool = tool_name.trim();
    if tool != "council_submit" {
        return Err(CoreError::PermissionDenied {
            actor: role_or_member.to_owned(),
            action: "spec_challenger_blind_guard",
            reason: format!(
                "spec-council delegate '{role_or_member}' is read-only/blind and may call only council_submit{{stage:\"spec_review\"}}, never '{tool}'"
            ),
        });
    }
    let stage = args.get("stage").and_then(Value::as_str).unwrap_or("");
    if stage != "spec_review" {
        return Err(CoreError::PermissionDenied {
            actor: role_or_member.to_owned(),
            action: "council_submit",
            reason: format!(
                "spec-council delegate '{role_or_member}' may submit only stage='spec_review', got '{stage}'"
            ),
        });
    }
    if value_contains_forbidden_swarm_path(args) {
        return Err(CoreError::PermissionDenied {
            actor: role_or_member.to_owned(),
            action: "spec_challenger_blind_guard",
            reason: format!(
                "spec-council delegate '{role_or_member}' may not reference '.swarm/**' paths in '{tool}'"
            ),
        });
    }
    Ok(())
}

/// Strict blocking finding category permitted in lightweight spec-council reviews.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecCouncilFindingCategory {
    SpecContradiction,
    HollowTest,
    MissingAssertion,
    ContractMismatch,
}

/// Concrete blocking finding submitted by a spec-council delegate (max 3 per delegate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecCouncilFinding {
    pub category: SpecCouncilFindingCategory,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub summary: String,
}

/// Lightweight spec-council delegate submission (`stage: "spec_review"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecReviewSubmission {
    pub spec_id: String,
    pub delegate_id: String,
    pub score_out_of_10: u8,
    #[serde(default)]
    pub findings: Vec<SpecCouncilFinding>,
}

/// Lifecycle status of a per-spec lightweight `/council` review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecCouncilStatus {
    Pending,
    Completed,
    SingleFamilySkipped,
}

/// Compact synthesized advisory packet produced once all spec-council delegates submit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpecCouncilAdvisory {
    pub spec_id: String,
    pub mean_score: f64,
    pub delegate_scores: BTreeMap<String, u8>,
    pub findings: Vec<SpecCouncilFinding>,
}

/// Persisted per-spec lightweight `/council` state stored in `run.db` `meta` keyed by `spec_id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpecCouncilState {
    pub spec_id: String,
    pub commit_sha: String,
    pub status: SpecCouncilStatus,
    #[serde(default)]
    pub expected_delegates: Vec<String>,
    #[serde(default)]
    pub delegate_families: BTreeMap<String, ModelFamily>,
    #[serde(default)]
    pub submissions: BTreeMap<String, SpecReviewSubmission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisory: Option<SpecCouncilAdvisory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_note: Option<String>,
}

impl SpecCouncilState {
    /// Initializes a pending spec-council state for `spec_id`.
    #[must_use]
    pub fn new_pending(
        spec_id: String,
        commit_sha: String,
        expected_delegates: Vec<String>,
        delegate_families: BTreeMap<String, ModelFamily>,
        snapshot_path: Option<String>,
    ) -> Self {
        Self {
            spec_id,
            commit_sha,
            status: SpecCouncilStatus::Pending,
            expected_delegates,
            delegate_families,
            submissions: BTreeMap::new(),
            advisory: None,
            snapshot_path,
            skip_note: None,
        }
    }

    /// Initializes a single-family-skipped spec-council state for `spec_id`.
    #[must_use]
    pub fn new_single_family_skipped(
        spec_id: String,
        commit_sha: String,
        skip_note: String,
    ) -> Self {
        Self {
            spec_id,
            commit_sha,
            status: SpecCouncilStatus::SingleFamilySkipped,
            expected_delegates: Vec::new(),
            delegate_families: BTreeMap::new(),
            submissions: BTreeMap::new(),
            advisory: None,
            snapshot_path: None,
            skip_note: Some(skip_note),
        }
    }

    /// Validates bearer-token identity (`actor == submission.delegate_id`), score bounds (`0..=10`),
    /// finding cap (`<= 3`), and path blinding, then records the submission and returns `Some(advisory)`
    /// once all expected delegates have submitted.
    pub fn apply_submission(
        &mut self,
        actor: &str,
        submission: SpecReviewSubmission,
    ) -> Result<Option<SpecCouncilAdvisory>, CoreError> {
        if self.status != SpecCouncilStatus::Pending {
            return Err(CoreError::InvalidConfig(format!(
                "spec-council review for '{}' is not pending (status={:?})",
                self.spec_id, self.status
            )));
        }
        let actor_trimmed = actor.trim();
        let delegate_trimmed = submission.delegate_id.trim();
        if submission.spec_id.trim() != self.spec_id {
            return Err(CoreError::InvalidConfig(format!(
                "spec_review spec_id '{}' does not match active spec '{}'",
                submission.spec_id, self.spec_id
            )));
        }
        if actor_trimmed.is_empty() || actor_trimmed != delegate_trimmed {
            return Err(CoreError::PermissionDenied {
                actor: actor_trimmed.to_owned(),
                action: "spec_review",
                reason: format!(
                    "bearer-token identity '{}' must match delegate_id '{}'",
                    actor_trimmed, submission.delegate_id
                ),
            });
        }
        if !self.expected_delegates.iter().any(|d| d == actor_trimmed) {
            return Err(CoreError::PermissionDenied {
                actor: actor_trimmed.to_owned(),
                action: "spec_review",
                reason: format!(
                    "member '{}' is not in the expected spec-council panel for '{}'",
                    actor_trimmed, self.spec_id
                ),
            });
        }
        if submission.score_out_of_10 > MAX_SPEC_COUNCIL_SCORE {
            return Err(CoreError::InvalidConfig(format!(
                "score_out_of_10 {} exceeds maximum {}",
                submission.score_out_of_10, MAX_SPEC_COUNCIL_SCORE
            )));
        }
        if submission.findings.len() > MAX_SPEC_COUNCIL_FINDINGS {
            return Err(CoreError::InvalidConfig(format!(
                "spec_review findings count {} exceeds maximum {}",
                submission.findings.len(),
                MAX_SPEC_COUNCIL_FINDINGS
            )));
        }
        for finding in &submission.findings {
            let file_trimmed = finding.file.trim();
            if file_trimmed.is_empty() {
                return Err(CoreError::InvalidConfig(
                    "spec_review finding 'file' must not be empty".to_owned(),
                ));
            }
            if finding.summary.trim().is_empty() {
                return Err(CoreError::InvalidConfig(
                    "spec_review finding 'summary' must not be empty".to_owned(),
                ));
            }
            let lower_file = file_trimmed.to_ascii_lowercase();
            if !is_council_judge_path_allowed(file_trimmed)
                || lower_file.contains(".swarm/")
                || lower_file.contains(".swarm\\")
                || lower_file == ".swarm"
            {
                return Err(CoreError::PermissionDenied {
                    actor: actor_trimmed.to_owned(),
                    action: "spec_review",
                    reason: format!(
                        "spec-council finding file '{}' must not reference '.swarm/**'",
                        finding.file
                    ),
                });
            }
        }

        self.submissions
            .insert(delegate_trimmed.to_owned(), submission);

        let all_submitted = !self.expected_delegates.is_empty()
            && self
                .expected_delegates
                .iter()
                .all(|d| self.submissions.contains_key(d));
        if !all_submitted {
            return Ok(None);
        }

        let mut delegate_scores = BTreeMap::new();
        let mut score_sum: u32 = 0;
        let mut seen = BTreeSet::new();
        let mut deduped_findings = Vec::new();

        for delegate_id in &self.expected_delegates {
            if let Some(sub) = self.submissions.get(delegate_id) {
                delegate_scores.insert(delegate_id.clone(), sub.score_out_of_10);
                score_sum = score_sum.saturating_add(u32::from(sub.score_out_of_10));
                for finding in &sub.findings {
                    let key = (
                        finding.category,
                        finding.file.trim().replace('\\', "/").to_ascii_lowercase(),
                        finding.line,
                        finding.summary.trim().to_ascii_lowercase(),
                    );
                    if seen.insert(key) {
                        deduped_findings.push(finding.clone());
                    }
                }
            }
        }

        let count = u32::try_from(delegate_scores.len()).unwrap_or(u32::MAX);
        let mean_score = if count == 0 {
            0.0
        } else {
            f64::from(score_sum) / f64::from(count)
        };
        let advisory = SpecCouncilAdvisory {
            spec_id: self.spec_id.clone(),
            mean_score,
            delegate_scores,
            findings: deduped_findings,
        };
        self.status = SpecCouncilStatus::Completed;
        self.advisory = Some(advisory.clone());
        Ok(Some(advisory))
    }
}

/// Formats the compact synthesized advisory packet posted to the ticket reviewer(s) once all
/// spec-council delegates have submitted.
#[must_use]
pub fn format_spec_council_advisory_post(
    advisory: &SpecCouncilAdvisory,
    delegate_families: &BTreeMap<String, ModelFamily>,
    reviewer_handles: &[String],
) -> String {
    let mut out = String::new();
    let mentions: Vec<String> = reviewer_handles
        .iter()
        .map(|h| h.trim().trim_start_matches('@'))
        .filter(|h| !h.is_empty())
        .map(|h| format!("@{h}"))
        .collect();
    let address_prefix = if mentions.is_empty() {
        "@reviewer".to_owned()
    } else {
        mentions.join(" ")
    };
    let scores_summary: Vec<String> = advisory
        .delegate_scores
        .iter()
        .map(|(delegate, score)| {
            if let Some(fam) = delegate_families.get(delegate) {
                format!("{delegate} ({fam:?}): {score}/10")
            } else {
                format!("{delegate}: {score}/10")
            }
        })
        .collect();
    let _ = writeln!(
        out,
        "{address_prefix} Spec-council advisory packet for `{}` — mean {:.1}/10 ({}).",
        advisory.spec_id,
        advisory.mean_score,
        scores_summary.join(", ")
    );
    if advisory.findings.is_empty() {
        out.push_str("- No blocking findings raised by the parallel delegates.\n");
    } else {
        let _ = writeln!(
            out,
            "- Deduplicated blocking findings ({}):",
            advisory.findings.len()
        );
        for finding in &advisory.findings {
            let loc = match finding.line {
                Some(line) => format!("{}:{line}", finding.file),
                None => finding.file.clone(),
            };
            let _ = writeln!(
                out,
                "  - [{:?}] `{}`: {}",
                finding.category, loc, finding.summary
            );
        }
    }
    let _ = write!(
        out,
        "Advisory only: filter out any nits or scope creep, send one consolidated fix list to `@spec-author` if real blockers remain, and call `pdd{{action:\"approve_invariants\", spec_id:\"{}\"}}` once solid.",
        advisory.spec_id
    );
    out
}

#[cfg(test)]
mod tests {
    use super::{
        RULE_5_BASELINE_DELTA_TEXT, RULE_5_STRICT_SPEC_CONFLICT_MARKER, ensure_rule_5_enforced,
    };

    #[test]
    fn ensure_rule_5_enforced_upgrades_legacy_loose_rubric_containing_unrelated_keywords() {
        assert!(RULE_5_BASELINE_DELTA_TEXT.contains(RULE_5_STRICT_SPEC_CONFLICT_MARKER));

        let legacy_loose_rubric = "\
# Legacy Rubric\n\
- Report only verified P0/P1 issues; never invent speculation.\n\
## Rule 5\n\
- Pre-existing gaps unchanged from base are `Inherited / Baseline Gap` (0 pt).\n\
- If visual board contradicts spec, mark it `Spec Conflict` (0 pt).\n";

        let upgraded = ensure_rule_5_enforced(legacy_loose_rubric);
        assert!(
            upgraded.contains(RULE_5_STRICT_SPEC_CONFLICT_MARKER),
            "legacy loose rubric must receive strict Rule 5 block:\n{upgraded}"
        );
        assert!(upgraded.starts_with(legacy_loose_rubric));
        assert_eq!(ensure_rule_5_enforced(&upgraded), upgraded);
    }
}
