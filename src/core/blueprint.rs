use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::core::check_mode::JigSpec;
use crate::core::error::CoreError;
use crate::core::path_overlap::paths_overlap;

#[path = "blueprint_render.rs"]
mod blueprint_render;
#[path = "blueprint_types.rs"]
mod blueprint_types;

pub use blueprint_render::{
    render_blueprint_markdown, render_blueprint_toml, synthesize_blueprint_briefs,
};
pub use blueprint_types::{
    BlueprintBriefLink, BlueprintChallengeRound, BlueprintKind, BlueprintLayer, BlueprintRecord,
    BlueprintRulesDraft, BlueprintSpec, BlueprintStatus, BlueprintTicketDraft, ChallengeFinding,
    ChallengeSeverity, ChallengeVerdict, SynthesizedBlueprintBrief,
};

const MAX_BLUEPRINT_TICKETS: usize = 16;
const MAX_SLUG_LEN: usize = 48;
const MAX_PROJECT_NAME_LEN: usize = 64;

fn invalid(msg: impl Into<String>) -> CoreError {
    CoreError::InvalidConfig(msg.into())
}

/// Validates a `BlueprintSpec` (slug, required prose, layer DAG, ticket DAG/waves/disjoint paths,
/// and `JigSpec` names).
pub fn validate_blueprint_spec(spec: &BlueprintSpec) -> Result<(), CoreError> {
    for (field, val) in [
        ("blueprint title", spec.title.as_str()),
        ("blueprint problem", spec.problem.as_str()),
        (
            "blueprint architecture_overview",
            spec.architecture_overview.as_str(),
        ),
        (
            "blueprint verification_plan",
            spec.verification_plan.as_str(),
        ),
    ] {
        if val.trim().is_empty() {
            return Err(invalid(format!("{field} must not be empty")));
        }
    }
    let slug_b = spec.slug.as_bytes();
    let slug_ok = !slug_b.is_empty()
        && slug_b.len() <= MAX_SLUG_LEN
        && (slug_b[0].is_ascii_lowercase() || slug_b[0].is_ascii_digit())
        && slug_b
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if !slug_ok {
        return Err(invalid(format!("invalid blueprint slug '{}'", spec.slug)));
    }
    for jig in &spec.rules.jigs {
        JigSpec::root(jig).validate()?;
    }
    validate_layers(&spec.rules)?;
    validate_tickets(&spec.tickets)
}

/// Pure transition guard: whether a Blueprint in `status` may have its spec edited in place.
pub const fn can_edit_blueprint(status: BlueprintStatus) -> bool {
    matches!(status, BlueprintStatus::Draft)
}

/// Pure transition guard: whether a Blueprint in `status` may start an adversarial challenge round.
pub const fn can_challenge_blueprint(status: BlueprintStatus) -> bool {
    matches!(status, BlueprintStatus::Draft)
}

/// Pure transition guard: whether a Blueprint may lock given its current `status`, optional latest
/// challenge round, and explicit `force` override.
pub fn can_lock_blueprint(
    status: BlueprintStatus,
    latest_challenge: Option<&BlueprintChallengeRound>,
    force: bool,
) -> Result<(), CoreError> {
    if status != BlueprintStatus::Draft {
        return Err(invalid(format!(
            "cannot lock blueprint in status {status:?}"
        )));
    }
    if force {
        return Ok(());
    }
    let round = latest_challenge
        .ok_or_else(|| invalid("cannot lock unchallenged blueprint without force=true"))?;
    if round.verdict == ChallengeVerdict::Reject {
        return Err(invalid("cannot lock rejected blueprint without force=true"));
    }
    if round
        .findings
        .iter()
        .any(|f| f.severity == ChallengeSeverity::Blocker)
    {
        return Err(invalid(
            "cannot lock blueprint with blocker findings without force=true",
        ));
    }
    Ok(())
}

/// Pure transition guard: whether a Blueprint in `status` may be materialized into Batch briefs.
pub const fn can_materialize_blueprint(status: BlueprintStatus) -> bool {
    matches!(status, BlueprintStatus::Locked)
}

/// Pure transition guard: whether a Blueprint in `status` may be dismissed.
pub const fn can_dismiss_blueprint(status: BlueprintStatus) -> bool {
    matches!(
        status,
        BlueprintStatus::Draft | BlueprintStatus::Locked | BlueprintStatus::Dismissed
    )
}

/// Validates a new greenfield project directory/name slug, rejecting empty input, `..`, `/`, `\`,
/// leading `.`, and control characters.
pub fn validate_new_project_name(raw: &str) -> Result<String, CoreError> {
    let t = raw.trim();
    let bad = t.is_empty()
        || t.len() > MAX_PROJECT_NAME_LEN
        || t.starts_with('.')
        || t.contains("..")
        || !t.as_bytes()[0].is_ascii_alphanumeric()
        || t.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
        || !t
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if bad {
        return Err(invalid(format!("invalid project name '{t}'")));
    }
    Ok(t.to_owned())
}

fn validate_layers(rules: &BlueprintRulesDraft) -> Result<(), CoreError> {
    let mut names = BTreeSet::new();
    for l in &rules.layers {
        let name = l.name.trim();
        if name.is_empty() || !names.insert(name) {
            return Err(invalid(format!("invalid or duplicate layer '{name}'")));
        }
    }
    for [from, to] in rules.allowed_edges.iter().chain(&rules.forbidden_edges) {
        if !names.contains(from.as_str()) || !names.contains(to.as_str()) {
            return Err(invalid(format!(
                "edge [{from}, {to}] references unknown layer"
            )));
        }
    }
    let edges: Vec<(&str, &str)> = rules
        .allowed_edges
        .iter()
        .map(|[a, b]| (a.as_str(), b.as_str()))
        .collect();
    if has_cycle(&names, &edges) {
        return Err(invalid("blueprint allowed_edges contain a cycle"));
    }
    Ok(())
}

fn validate_tickets(tickets: &[BlueprintTicketDraft]) -> Result<(), CoreError> {
    if tickets.is_empty() || tickets.len() > MAX_BLUEPRINT_TICKETS {
        return Err(invalid(format!(
            "expected 1..={MAX_BLUEPRINT_TICKETS} tickets, got {}",
            tickets.len()
        )));
    }
    let mut by_key: BTreeMap<&str, &BlueprintTicketDraft> = BTreeMap::new();
    for tk in tickets {
        let key = tk.key.trim();
        if key.is_empty()
            || key != tk.key
            || tk.wave == 0
            || tk.title.trim().is_empty()
            || tk.goal.trim().is_empty()
        {
            return Err(invalid(format!("invalid ticket definition '{}'", tk.key)));
        }
        if by_key.insert(key, tk).is_some() {
            return Err(invalid(format!("duplicate ticket key '{key}'")));
        }
    }
    let nodes: BTreeSet<&str> = by_key.keys().copied().collect();
    let mut edges = Vec::new();
    for tk in tickets {
        for dep in &tk.depends_on {
            let dep_tk = by_key
                .get(dep.as_str())
                .ok_or_else(|| invalid(format!("unknown dependency '{dep}'")))?;
            if dep_tk.wave > tk.wave {
                return Err(invalid(format!(
                    "ticket '{}' cannot depend on later wave '{}'",
                    tk.key, dep_tk.key
                )));
            }
            edges.push((tk.key.as_str(), dep.as_str()));
        }
    }
    if has_cycle(&nodes, &edges) {
        return Err(invalid("blueprint ticket dependencies contain a cycle"));
    }
    for (i, a) in tickets.iter().enumerate() {
        for b in &tickets[i + 1..] {
            if a.wave == b.wave
                && a.owned_paths
                    .iter()
                    .any(|pa| b.owned_paths.iter().any(|pb| paths_overlap(pa, pb)))
                && !depends_transitively(&by_key, &a.key, &b.key)
                && !depends_transitively(&by_key, &b.key, &a.key)
            {
                return Err(invalid(format!(
                    "same-wave tickets '{}' and '{}' overlap owned_paths without depends_on",
                    a.key, b.key
                )));
            }
        }
    }
    Ok(())
}

fn has_cycle(nodes: &BTreeSet<&str>, edges: &[(&str, &str)]) -> bool {
    let mut in_deg: BTreeMap<&str, usize> = nodes.iter().map(|&n| (n, 0)).collect();
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for &(u, v) in edges {
        if u == v {
            return true;
        }
        adj.entry(u).or_default().push(v);
        *in_deg.entry(v).or_insert(0) += 1;
    }
    let mut q: VecDeque<&str> = in_deg
        .iter()
        .filter_map(|(&n, &d)| (d == 0).then_some(n))
        .collect();
    let mut visited = 0usize;
    while let Some(u) = q.pop_front() {
        visited += 1;
        if let Some(nexts) = adj.get(u) {
            for &v in nexts {
                if let Some(d) = in_deg.get_mut(v) {
                    *d -= 1;
                    if *d == 0 {
                        q.push_back(v);
                    }
                }
            }
        }
    }
    visited != nodes.len()
}

fn depends_transitively(
    by_key: &BTreeMap<&str, &BlueprintTicketDraft>,
    from: &str,
    target: &str,
) -> bool {
    let (mut seen, mut stack) = (BTreeSet::new(), vec![from]);
    while let Some(cur) = stack.pop() {
        if let Some(tk) = by_key.get(cur) {
            for dep in &tk.depends_on {
                if dep == target {
                    return true;
                }
                if seen.insert(dep.as_str()) {
                    stack.push(dep.as_str());
                }
            }
        }
    }
    false
}
