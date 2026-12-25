//! Select instructions from embedded packs before appending any task or repository text.
use swarm_checks::JigSource;
use swarm_core::types::{RoleId, VerifierLens};

use crate::error::EngineError;
use crate::prompts::PromptInput;

#[derive(Debug, Clone, Copy)]
pub(crate) enum CoordinatorStage {
    Grounding,
    Planning,
    Exception,
}

#[derive(Debug, Clone)]
pub(crate) struct JigPromptHint {
    pub source: JigSource,
    pub body: String,
}

const STAGES: [&str; 3] = [
    "## Stage 1 (Grounding & Architecture)",
    "## Stage 2 (Ticket Decomposition)",
    "## Runtime Exceptions",
];
const LENSES: [&str; 5] = [
    "## Plan Review",
    "## Spec Review",
    "## Diff Review",
    "## Blind Judge",
    "## Trace Audit",
];

pub(crate) fn slice_role_prompt(
    body: &str,
    input: &PromptInput<'_>,
) -> Result<String, EngineError> {
    match input.role {
        RoleId::Coordinator => {
            let active = match input.coordinator_stage {
                Some(CoordinatorStage::Grounding) => STAGES[0],
                Some(CoordinatorStage::Planning) => STAGES[1],
                Some(CoordinatorStage::Exception) => STAGES[2],
                None => {
                    return Err(EngineError::InvalidInput(
                        "missing coordinator stage".into(),
                    ));
                }
            };
            select(body, STAGES, Some(active))
        }
        RoleId::Verifier => {
            let active = match input.lens {
                Some(VerifierLens::PlanReview) => LENSES[0],
                Some(VerifierLens::SpecReview) => LENSES[1],
                Some(VerifierLens::DiffReview) => LENSES[2],
                Some(VerifierLens::BlindJudge) => LENSES[3],
                Some(VerifierLens::TraceAudit) => LENSES[4],
                None => return Err(EngineError::InvalidInput("missing verifier lens".into())),
            };
            select(body, LENSES, Some(active))
        }
        RoleId::Builder if input.builder_preamble_only => {
            select(body, ["## Ticket Implementation"], None)
        }
        RoleId::Builder | RoleId::SpecAuthor => Ok(body.to_owned()),
    }
}

fn select<const N: usize>(
    body: &str,
    markers: [&str; N],
    active: Option<&str>,
) -> Result<String, EngineError> {
    let mut seen = [false; N];
    let mut keep = true;
    let mut out = String::new();
    for line in body.split_inclusive('\n') {
        let heading = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        if let Some(i) = markers.iter().position(|&m| m == heading) {
            if seen[i] {
                return Err(EngineError::InvalidInput(format!(
                    "duplicate marker {heading}"
                )));
            }
            seen[i] = true;
            keep = active == Some(heading);
        }
        if keep {
            out.push_str(line);
        }
    }
    for (marker, found) in markers.into_iter().zip(seen) {
        if !found {
            return Err(EngineError::InvalidInput(format!(
                "missing marker {marker}"
            )));
        }
    }
    Ok(out)
}

pub(crate) fn filter_jig_hint(hint: &JigPromptHint, input: &PromptInput<'_>) -> Option<String> {
    let builder = input.role == RoleId::Builder;
    let author = input.role == RoleId::SpecAuthor;
    let mut keep =
        hint.source == JigSource::BuiltIn || input.lens != Some(VerifierLens::BlindJudge);
    let mut lines = Vec::new();
    for line in hint.body.lines() {
        match line {
            "#### Checks only" => keep = builder || author,
            "#### Build only" => keep = builder,
            "#### Formal tests only" => keep = author || (builder && input.has_locked_spec),
            _ if keep => lines.push(line),
            _ => {}
        }
    }
    let text = lines.join("\n");
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
