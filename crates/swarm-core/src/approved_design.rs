//! Owner-approved `astra-design/v1` scope and the pure checks that hold a run to it.
//!
//! The owner provisions an original source and a reviewed design. A run binds one immutable
//! [`ApprovedDesign`]; briefs, plans, evidence and changed files are compared to that record
//! and never to a coordinator's or worker's description of it.

mod operations;

pub use operations::{OperationDependencies, read_dependencies};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;

use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::CoreError;
use crate::paths::is_concrete_path;
use crate::rigour_contract::{ApprovalRef, valid_identifier};
use crate::scenario_trace::{ScenarioTestRef, normalize_text};
use crate::scheduler_types::{RunSnapshot, RunState};
use crate::spec_brief::{
    RunSpecBrief, SpecInvariant, SpecRequirement, normalize_spec_brief, validate_spec_brief,
};
use crate::ticket::{Ticket, TicketState};
use crate::types::Rigour;

/// Only accepted `design.schema`.
pub const APPROVED_DESIGN_SCHEMA: &str = "astra-design/v1";

/// Largest raw JSON entry (including any operation dependencies) accepted. Larger input is refused, not clipped.
pub const MAX_APPROVED_DESIGN_BYTES: usize = 65_536;

fn invalid(reason: impl fmt::Display) -> CoreError {
    CoreError::InvalidConfig(format!("approved design: {reason}"))
}

/// Deserializes a JSON object and refuses a repeated key, which serde maps silently overwrite.
pub fn unique_map<'de, D, K, V>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
where
    D: Deserializer<'de>,
    K: Deserialize<'de> + Ord,
    V: Deserialize<'de>,
{
    struct Unique<K, V>(PhantomData<(K, V)>);
    impl<'de, K: Deserialize<'de> + Ord, V: Deserialize<'de>> Visitor<'de> for Unique<K, V> {
        type Value = BTreeMap<K, V>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object with unique keys")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut out = BTreeMap::new();
            while let Some((key, value)) = map.next_entry()? {
                if out.insert(key, value).is_some() {
                    return Err(A::Error::custom("duplicate JSON key"));
                }
            }
            Ok(out)
        }
    }
    deserializer.deserialize_map(Unique(PhantomData))
}

/// One Linear issue in the approved batch: its key and exact requirement text by ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedIssue {
    pub key: String,
    #[serde(deserialize_with = "unique_map")]
    pub requirements: BTreeMap<String, String>,
}

/// The owner's original inputs, retained independently of the design that quotes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedSource {
    pub batch: String,
    pub repo: String,
    pub base: String,
    pub spec_revision: String,
    pub policy_revision: String,
    pub minimum_mode: Rigour,
    pub allowed_paths: Vec<String>,
    /// Issues keyed by canonical UUID.
    #[serde(deserialize_with = "unique_map")]
    pub issues: BTreeMap<String, ApprovedIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedInfrastructure {
    pub addition: String,
    pub consumer: String,
    pub alternative: String,
    pub gap: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedStep {
    pub owner: String,
    pub paths: Vec<String>,
    pub requires: Vec<String>,
    pub change: String,
}

impl ApprovedStep {
    /// A step whose `change` starts with "Review only" reads its paths and assigns no writer.
    #[must_use]
    pub fn is_review_only(&self) -> bool {
        self.change
            .trim_start()
            .get(.."review only".len())
            .is_some_and(|start| start.eq_ignore_ascii_case("review only"))
    }

    fn assigns(&self, id: &str, path: &str) -> bool {
        self.requires.iter().any(|r| r == id) && self.paths.iter().any(|p| p == path)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedProof {
    pub invariant: String,
    pub before: String,
    pub check: String,
    pub expected: String,
    pub recovery: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedFormal {
    pub proof: String,
    pub red_test: String,
    pub counterexample: String,
    pub route: String,
    /// Requirement ID to the implementation test symbol that must prove it.
    #[serde(deserialize_with = "unique_map")]
    pub binding: BTreeMap<String, String>,
}

/// A reviewed `astra-design/v1` proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AstraDesign {
    pub schema: String,
    pub source: ApprovedSource,
    pub mode: Rigour,
    pub rationale: String,
    pub scope: Vec<String>,
    pub reuse: Vec<String>,
    pub complexity: String,
    pub infrastructure: Vec<ApprovedInfrastructure>,
    pub non_goals: Vec<String>,
    pub steps: Vec<ApprovedStep>,
    #[serde(deserialize_with = "unique_map")]
    pub proofs: BTreeMap<String, ApprovedProof>,
    pub review: String,
    pub stop: Vec<String>,
    pub rollback: String,
    /// `null` for Standard. The key itself is required, so an omission cannot pass as Standard.
    #[serde(deserialize_with = "Option::deserialize")]
    pub formal: Option<ApprovedFormal>,
}

fn filled(name: &str, value: &str) -> Result<(), CoreError> {
    if value.trim().is_empty() {
        return Err(invalid(format_args!("missing or empty {name}")));
    }
    Ok(())
}

fn filled_list(name: &str, values: &[String]) -> Result<(), CoreError> {
    if values.is_empty() {
        return Err(invalid(format_args!("missing or empty {name}")));
    }
    values.iter().try_for_each(|v| filled(name, v))
}

fn is_canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
}

impl ApprovedSource {
    fn requirements(&self) -> impl Iterator<Item = (&ApprovedIssue, &String, &String)> {
        self.issues.values().flat_map(|issue| {
            issue
                .requirements
                .iter()
                .map(move |(id, text)| (issue, id, text))
        })
    }

    fn validate(&self) -> Result<(), CoreError> {
        for (name, value) in [
            ("batch", &self.batch),
            ("repo", &self.repo),
            ("spec_revision", &self.spec_revision),
            ("policy_revision", &self.policy_revision),
        ] {
            filled(name, value)?;
        }
        if !matches!(self.base.len(), 40 | 64)
            || !self
                .base
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid("need a full base SHA"));
        }
        filled_list("allowed_paths", &self.allowed_paths)?;
        if let Some(path) = self.allowed_paths.iter().find(|p| !is_concrete_path(p)) {
            return Err(invalid(format_args!(
                "'{path}' is not a concrete repo-relative path"
            )));
        }
        if self.issues.is_empty() {
            return Err(invalid("missing issue map"));
        }
        let (mut keys, mut ids) = (BTreeSet::new(), BTreeSet::new());
        for (uuid, issue) in &self.issues {
            if !is_canonical_uuid(uuid) {
                return Err(invalid(format_args!("'{uuid}' is not a canonical UUID")));
            }
            filled("issue key", &issue.key)?;
            if !keys.insert(&issue.key) {
                return Err(invalid(format_args!("duplicate issue key '{}'", issue.key)));
            }
            if issue.requirements.is_empty() {
                return Err(invalid(format_args!("'{}' has no requirements", issue.key)));
            }
            for (id, text) in &issue.requirements {
                filled("requirement text", text)?;
                if id.is_empty() || id.trim() != id {
                    return Err(invalid(format_args!("blank or padded requirement '{id}'")));
                }
                if !ids.insert(id) {
                    return Err(invalid(format_args!("duplicate requirement '{id}'")));
                }
            }
        }
        Ok(())
    }
}

impl AstraDesign {
    /// Checks the whole design against the owner's independently retained `source`.
    pub fn validate(&self, source: &ApprovedSource) -> Result<(), CoreError> {
        source.validate()?;
        if self.schema != APPROVED_DESIGN_SCHEMA {
            return Err(invalid("unsupported schema"));
        }
        if &self.source != source {
            return Err(invalid(
                "the design's source differs from the approved source",
            ));
        }
        let modes = [Rigour::Standard, Rigour::Formal];
        if !modes.contains(&self.mode) || !modes.contains(&source.minimum_mode) {
            return Err(invalid("mode must be standard or formal"));
        }
        if self.mode < source.minimum_mode {
            return Err(invalid("mode downgrade"));
        }
        for (name, value) in [
            ("rationale", &self.rationale),
            ("complexity", &self.complexity),
            ("review", &self.review),
            ("rollback", &self.rollback),
        ] {
            filled(name, value)?;
        }
        filled_list("reuse", &self.reuse)?;
        filled_list("non_goals", &self.non_goals)?;
        filled_list("stop", &self.stop)?;
        for item in &self.infrastructure {
            for value in [&item.addition, &item.consumer, &item.alternative, &item.gap] {
                filled("infrastructure field", value)?;
            }
        }
        let ids: BTreeSet<&String> = source.requirements().map(|(_, id, _)| id).collect();
        self.validate_steps(&ids)?;
        if self.proofs.keys().collect::<BTreeSet<_>>() != ids {
            return Err(invalid("proof IDs differ from the approved requirements"));
        }
        for proof in self.proofs.values() {
            for value in [
                &proof.invariant,
                &proof.before,
                &proof.check,
                &proof.expected,
                &proof.recovery,
            ] {
                filled("proof field", value)?;
            }
        }
        match (&self.formal, self.mode) {
            (None, Rigour::Standard) => Ok(()),
            (Some(formal), Rigour::Formal) => {
                for value in [
                    &formal.proof,
                    &formal.red_test,
                    &formal.counterexample,
                    &formal.route,
                ] {
                    filled("formal field", value)?;
                }
                if formal.binding.is_empty()
                    || formal.binding.keys().any(|id| !ids.contains(id))
                    || formal.binding.values().any(|test| test.trim().is_empty())
                {
                    return Err(invalid("invalid requirement-to-test mapping"));
                }
                Ok(())
            }
            _ => Err(invalid("unexpected or missing formal field")),
        }
    }

    fn validate_steps(&self, ids: &BTreeSet<&String>) -> Result<(), CoreError> {
        filled_list("scope", &self.scope)?;
        let scope: BTreeSet<&String> = self.scope.iter().collect();
        if let Some(path) = scope
            .iter()
            .find(|p| !self.source.allowed_paths.contains(p))
        {
            return Err(invalid(format_args!(
                "scope path '{path}' exceeds the approved paths"
            )));
        }
        if self.steps.is_empty() {
            return Err(invalid("missing or empty steps"));
        }
        let (mut paths, mut covered) = (BTreeSet::new(), BTreeSet::new());
        let (mut built, mut implemented) = (BTreeSet::new(), BTreeSet::new());
        for step in &self.steps {
            filled("step owner", &step.owner)?;
            filled("step change", &step.change)?;
            filled_list("step paths", &step.paths)?;
            filled_list("step requires", &step.requires)?;
            paths.extend(&step.paths);
            covered.extend(&step.requires);
            if !step.is_review_only() {
                built.extend(&step.paths);
                implemented.extend(&step.requires);
            }
        }
        if paths != scope {
            return Err(invalid("step paths differ from the scope"));
        }
        if &covered != ids {
            return Err(invalid("step requirements differ from the approved source"));
        }
        if built != scope || &implemented != ids {
            return Err(invalid(
                "every scope path and requirement needs a step that is not review only",
            ));
        }
        Ok(())
    }
}

/// The immutable approval a run is bound to, addressed by its approval and design revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovedDesign {
    pub approval_ref: ApprovalRef,
    pub design_revision: String,
    pub design: AstraDesign,
    /// Owner-approved constraints outside the v1 proposal. Omitted for legacy designs.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_dependencies"
    )]
    pub operation_dependencies: Option<OperationDependencies>,
}

impl ApprovedDesign {
    /// Binds a reviewed `design` after checking it against the independent `source`.
    pub fn new(
        approval_ref: ApprovalRef,
        design_revision: String,
        source: &ApprovedSource,
        design: AstraDesign,
    ) -> Result<Self, CoreError> {
        Self::with_dependencies(approval_ref, design_revision, source, design, None)
    }

    /// Bind any required operation order from the owner's catalog alongside the reviewed design.
    pub fn with_dependencies(
        approval_ref: ApprovalRef,
        design_revision: String,
        source: &ApprovedSource,
        design: AstraDesign,
        operation_dependencies: Option<OperationDependencies>,
    ) -> Result<Self, CoreError> {
        design.validate(source)?;
        let bound = Self {
            approval_ref,
            design_revision,
            design,
            operation_dependencies,
        };
        bound.validate()?;
        Ok(bound)
    }

    /// Checks a persisted record is still a complete, self-consistent approval.
    pub fn validate(&self) -> Result<(), CoreError> {
        if !valid_identifier(&self.design_revision) {
            return Err(invalid("invalid design revision"));
        }
        self.design.validate(&self.design.source)?;
        self.validate_operations()?;
        // The brief limit is the smaller one. Reaching it later would strand a launched run.
        validate_spec_brief(&self.brief())
    }

    #[must_use]
    pub fn source(&self) -> &ApprovedSource {
        &self.design.source
    }

    /// Requirement IDs by issue UUID, exactly as approved.
    #[must_use]
    pub fn issue_requirements(&self) -> BTreeMap<&str, Vec<&str>> {
        self.source()
            .issues
            .iter()
            .map(|(uuid, issue)| {
                let ids = issue.requirements.keys().map(String::as_str).collect();
                (uuid.as_str(), ids)
            })
            .collect()
    }

    /// Public delivery coverage and the planning brief must describe exactly
    /// the same approved work, even when a caller supplied only one issue ID.
    #[must_use]
    pub fn matches_delivery(&self, scope: &crate::delivery::DeliveryScope) -> bool {
        let source = self.source();
        if let crate::delivery::Verification::Extraction { tests } = &scope.verification
            && tests.keys().any(|path| {
                self.design
                    .scope
                    .iter()
                    .any(|owned| crate::paths::paths_overlap(owned, path))
            })
        {
            return false;
        }
        source.base == scope.base_sha.as_str()
            && source.policy_revision == scope.policy_version
            && self.design_revision == scope.design_revision
            && source.issues.len() == scope.issues.len()
            && source.issues.iter().all(|(issue, spec)| {
                scope.issues.get(issue).is_some_and(|ids| {
                    let names = ids.iter().collect::<BTreeSet<_>>();
                    names.len() == ids.len() && names == spec.requirements.keys().collect()
                })
            })
    }

    /// The only planning brief this approval permits, before cited repository patterns.
    #[must_use]
    pub fn brief(&self) -> RunSpecBrief {
        let mut brief = RunSpecBrief::default();
        for item in &self.design.non_goals {
            if !brief.non_goals.iter().any(|n| n.trim() == item.trim()) {
                brief.non_goals.push(item.clone());
            }
        }
        for (issue, id, text) in self.source().requirements() {
            brief.requirements.push(SpecRequirement {
                id: id.clone(),
                summary: text.clone(),
                source: issue.key.clone(),
            });
            if let Some(proof) = self.design.proofs.get(id) {
                brief.invariants.push(SpecInvariant {
                    id: id.clone(),
                    rule: proof.invariant.clone(),
                    source: issue.key.clone(),
                });
            }
        }
        brief
    }

    /// Accepts a proposed brief only when its obligations equal the approved ones, then
    /// returns the approved text itself. Surrounding whitespace and order are not compared.
    pub fn accept_brief(&self, proposed: RunSpecBrief) -> Result<RunSpecBrief, CoreError> {
        let approved = self.brief();
        let requirement =
            |r: &SpecRequirement| (r.id.clone(), [r.summary.clone(), r.source.clone()]);
        let invariant = |i: &SpecInvariant| (i.id.clone(), [i.rule.clone(), i.source.clone()]);
        let non_goal = |n: &String| (n.trim().to_owned(), [String::new(), String::new()]);
        let mut errors = compare(
            "requirement",
            approved.requirements.iter().map(requirement),
            proposed.requirements.iter().map(requirement),
        );
        errors.extend(compare(
            "invariant",
            approved.invariants.iter().map(invariant),
            proposed.invariants.iter().map(invariant),
        ));
        errors.extend(compare(
            "non-goal",
            approved.non_goals.iter().map(non_goal),
            proposed.non_goals.iter().map(non_goal),
        ));
        if !errors.is_empty() {
            return Err(invalid(format_args!(
                "the brief differs from it: {}",
                errors.join("; ")
            )));
        }
        let existing_patterns = normalize_spec_brief(proposed)?.existing_patterns;
        let accepted = RunSpecBrief {
            existing_patterns,
            ..approved
        };
        validate_spec_brief(&accepted)?;
        Ok(accepted)
    }

    /// The acceptance scenario and must-have every ticket covering `id` has to carry.
    #[must_use]
    pub fn evidence_lines(&self, id: &str) -> Option<(String, String)> {
        let proof = self.design.proofs.get(id)?;
        Some((
            format!("{id}: {}", proof.expected.trim()),
            format!("{id}: {}", proof.invariant.trim()),
        ))
    }

    fn building_steps(&self) -> impl Iterator<Item = &ApprovedStep> {
        self.design.steps.iter().filter(|s| !s.is_review_only())
    }

    /// Checks every live ticket stays inside the approved scope and ownership, and that
    /// together they still carry every approved assignment. Reports all differences at once.
    pub fn check_plan(&self, tickets: &[Ticket]) -> Result<(), CoreError> {
        let live: Vec<&Ticket> = tickets
            .iter()
            .filter(|t| t.state != TicketState::Cancelled)
            .collect();
        let mut errors = Vec::new();
        for ticket in &live {
            self.check_ticket(ticket, &mut errors);
        }
        let mut dropped = BTreeSet::new();
        for step in self.building_steps() {
            for id in &step.requires {
                for path in &step.paths {
                    if !live
                        .iter()
                        .any(|t| t.covers_requirements.contains(id) && t.owned_paths.contains(path))
                    {
                        dropped.insert(format!(
                            "no ticket covers '{id}' while owning '{path}', as step '{}' requires",
                            step.owner.trim()
                        ));
                    }
                }
            }
        }
        errors.extend(dropped);
        self.check_operations(tickets, &live, &mut errors);
        if errors.is_empty() {
            return Ok(());
        }
        Err(invalid(format_args!(
            "the plan differs from it: {}",
            errors.join("; ")
        )))
    }

    fn check_ticket(&self, ticket: &Ticket, errors: &mut Vec<String>) {
        let name = &ticket.id;
        if ticket.covers_requirements.is_empty() {
            errors.push(format!("ticket '{name}' covers no approved requirement"));
        }
        let covers = |id: &String| ticket.covers_requirements.contains(id);
        for path in &ticket.owned_paths {
            if !self.design.scope.contains(path) {
                errors.push(format!("ticket '{name}' owns unapproved path '{path}'"));
            } else if !self
                .building_steps()
                .any(|s| s.paths.contains(path) && s.requires.iter().any(covers))
            {
                errors.push(format!(
                    "ticket '{name}' owns '{path}', which is approved for other requirements"
                ));
            }
        }
        for id in &ticket.covers_requirements {
            let Some((scenario, must_have)) = self.evidence_lines(id) else {
                errors.push(format!(
                    "ticket '{name}' covers unapproved requirement '{id}'"
                ));
                continue;
            };
            if !self
                .building_steps()
                .any(|s| ticket.owned_paths.iter().any(|path| s.assigns(id, path)))
            {
                errors.push(format!(
                    "ticket '{name}' covers '{id}' but owns none of its approved paths"
                ));
            }
            for (field, lines, line) in [
                (
                    "acceptance_scenarios",
                    &ticket.acceptance_scenarios,
                    scenario,
                ),
                ("must_haves", &ticket.must_haves, must_have),
            ] {
                if !lines.iter().any(|l| l.trim() == line) {
                    errors.push(format!(
                        "ticket '{name}' {field} lacks the exact line \"{line}\""
                    ));
                }
            }
        }
    }

    /// Checks each requirement the ticket covers is traced to its approved test symbol.
    pub fn check_evidence(
        &self,
        ticket: &Ticket,
        refs: &[ScenarioTestRef],
    ) -> Result<(), Vec<String>> {
        let Some(formal) = &self.design.formal else {
            return Ok(());
        };
        let mut errors = Vec::new();
        for (id, symbol) in &formal.binding {
            if !ticket.covers_requirements.contains(id) {
                continue;
            }
            let symbol = symbol.trim();
            let traced = self.evidence_lines(id).is_some_and(|(scenario, _)| {
                refs.iter().any(|r| {
                    normalize_text(&r.scenario) == normalize_text(&scenario)
                        && names_test(r.test.trim(), symbol)
                })
            });
            if !traced {
                errors.push(format!(
                    "approved requirement '{id}' must map its \"{id}: …\" scenario to test '{symbol}'"
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Checks files a candidate actually changed. A directory entry approves nothing below it.
    pub fn check_changed_paths(&self, changed: &[String]) -> Result<(), Vec<String>> {
        let errors: Vec<String> = changed
            .iter()
            .filter(|path| !self.design.scope.contains(path))
            .map(|path| {
                format!(
                    "'{path}' is outside approved design '{}'",
                    self.design_revision
                )
            })
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Checks a run's persisted brief and tickets. A cancelled run no longer claims coverage.
    pub fn check_snapshot(&self, snapshot: &RunSnapshot) -> Result<(), CoreError> {
        if snapshot.state == RunState::Cancelled {
            return Ok(());
        }
        if let Some(brief) = &snapshot.spec_brief {
            self.accept_brief(brief.clone())?;
        }
        if snapshot.tickets.is_empty() && snapshot.stage() == RunState::Planning {
            return Ok(());
        }
        if snapshot.spec_brief.is_none() {
            return Err(invalid("the run has a plan but no approved brief"));
        }
        self.check_plan(&snapshot.tickets)
    }
}

fn names_test(reported: &str, symbol: &str) -> bool {
    reported.strip_suffix(symbol).is_some_and(|prefix| {
        prefix.is_empty()
            || ["::", ".", "/", " > "]
                .iter()
                .any(|sep| prefix.ends_with(sep))
    })
}

/// Differences between two keyed lists, ignoring order. Only exact IDs match.
fn compare(
    kind: &str,
    approved: impl Iterator<Item = (String, [String; 2])>,
    proposed: impl Iterator<Item = (String, [String; 2])>,
) -> Vec<String> {
    let mut missing: BTreeMap<String, [String; 2]> = approved.collect();
    let known: BTreeSet<String> = missing.keys().cloned().collect();
    let mut errors = Vec::new();
    for (id, [text, source]) in proposed {
        match missing.remove(&id) {
            Some([want, from]) if want.trim() != text.trim() => {
                errors.push(format!(
                    "{kind} '{id}' text changed from {from}'s approved text"
                ));
            }
            Some([_, from]) if from.trim() != source.trim() => {
                errors.push(format!("{kind} '{id}' belongs to '{from}', not '{source}'"));
            }
            Some(_) => {}
            None if known.contains(&id) => errors.push(format!("{kind} '{id}' is repeated")),
            None => errors.push(format!("{kind} '{id}' is not approved")),
        }
    }
    errors.extend(missing.keys().map(|id| format!("{kind} '{id}' is missing")));
    errors
}
