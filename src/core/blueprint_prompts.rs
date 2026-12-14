use crate::core::blueprint::{BlueprintChallengeRound, BlueprintSpec};

/// Concise Blueprint Workshop rule woven into Advisor boot prompts.
pub const BLUEPRINT_WORKSHOP_ADVISOR_RULE: &str = "";

/// Formats the adversarial, history-free prompt sent to the independent Architecture Challenger.
pub fn format_architecture_challenger_prompt(
    _repo_name: &str,
    _spec: &BlueprintSpec,
    _prior_rounds: &[BlueprintChallengeRound],
    _repo_context: Option<&str>,
) -> String {
    todo!("format_architecture_challenger_prompt")
}

/// Formats the focused Advisor revision prompt to address Challenger findings in place.
pub fn format_address_blueprint_findings_prompt(
    _blueprint_id: &str,
    _spec: &BlueprintSpec,
    _latest_round: &BlueprintChallengeRound,
    _extra_note: Option<&str>,
) -> String {
    todo!("format_address_blueprint_findings_prompt")
}
