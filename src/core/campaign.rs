use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

#[path = "campaign_append.rs"]
mod campaign_append;

pub use crate::core::path_overlap::{extract_brief_owned_paths, paths_overlap};
pub use campaign_append::{
    AddTicketRefusal, BatchRunPhase, ExistingTicketContext, RunningBatchContext,
    format_mid_run_ticket_notice, validate_add_ticket_to_batch,
};

use crate::core::advisor::BriefProposal;
use crate::core::error::CoreError;
use crate::core::ticket::Ticket;
use crate::core::types::{ChannelName, ProofTier, RoleId, WorkflowMode};

/// Minimum number of briefs required to form a Batch campaign.
pub const MIN_CAMPAIGN_TICKETS: usize = 1;

/// Maximum number of briefs allowed in a single Batch campaign.
pub const MAX_CAMPAIGN_TICKETS: usize = 16;

/// A validated, deterministically indexed ticket inside a multi-ticket campaign.
///
/// Contracts:
/// - `ticket_id` is `"t1"`..`"tn"` preserving input brief order.
/// - `channel` is `"t1-<slug>"`..`"tn-<slug>"`, always valid per `ChannelName::parse`
///   (`a-z0-9_-`, `<= 32` chars) and pairwise unique across the campaign.
/// - `spec_id` is non-empty, deterministic, ASCII identifier-safe (`a-z0-9_-`), and pairwise unique.
/// - `depends_on` holds the resolved dependency `ticket_id`s (`"t1"`..`"tn"`) mapped from the
///   input `brief_id -> Vec<dep_brief_id>` DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CampaignTicket {
    pub ticket_id: String,
    pub brief_id: String,
    pub title: String,
    pub goal: String,
    #[serde(default)]
    pub locked_decisions: Vec<String>,
    pub channel: String,
    pub spec_id: String,
    pub proof_tier: ProofTier,
    #[serde(default)]
    pub workflow_mode: WorkflowMode,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

impl CampaignTicket {
    /// Converts this campaign ticket into the broker's persisted `Ticket` record.
    pub fn to_run_ticket(&self) -> Ticket {
        Ticket::new(
            &self.ticket_id,
            &self.title,
            self.workflow_mode,
            self.depends_on.clone(),
        )
    }
}

/// Validated Batch campaign (1..=16 tickets) ready for atomic launch by the Hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatedCampaign {
    pub title: String,
    pub proof_tier: ProofTier,
    pub tickets: Vec<CampaignTicket>,
    pub composed_goal: String,
}

impl ValidatedCampaign {
    pub fn workflow_mode(&self) -> WorkflowMode {
        shared_workflow_mode(&self.tickets)
    }

    /// The run's ticket records, one per brief, with no workers yet.
    pub fn run_tickets(&self) -> Vec<Ticket> {
        self.tickets
            .iter()
            .map(CampaignTicket::to_run_ticket)
            .collect()
    }
}

/// Builds a single validated `CampaignTicket` at 1-based `ordinal` (`t1`..`tn`).
pub fn build_campaign_ticket(
    ordinal: usize,
    brief: &BriefProposal,
    depends_on: Vec<String>,
) -> Result<CampaignTicket, CoreError> {
    if ordinal == 0 {
        return Err(CoreError::InvalidConfig(
            "ticket ordinal must be >= 1".into(),
        ));
    }
    let (brief_id, title, goal) = (brief.id.trim(), brief.title.trim(), brief.goal.trim());
    if brief_id.is_empty() {
        return Err(CoreError::InvalidConfig(
            "brief has an empty brief_id".into(),
        ));
    }
    if title.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "brief '{brief_id}' has an empty title"
        )));
    }
    if goal.is_empty() {
        return Err(CoreError::InvalidConfig(format!(
            "brief '{brief_id}' has an empty goal"
        )));
    }
    let ticket_id = format!("t{ordinal}");
    let channel = build_ticket_channel(&ticket_id, title)?;
    let spec_id = format!("campaign-{channel}");
    Ok(CampaignTicket {
        ticket_id,
        brief_id: brief_id.to_owned(),
        title: title.to_owned(),
        goal: goal.to_owned(),
        locked_decisions: brief.locked_decisions.clone(),
        channel,
        spec_id,
        proof_tier: brief.proof_tier,
        workflow_mode: brief.workflow_mode,
        depends_on,
    })
}

/// One run has one mode: the tickets' shared mode, else `standard`.
fn shared_workflow_mode(tickets: &[CampaignTicket]) -> WorkflowMode {
    match tickets.split_first() {
        Some((first, rest)) if rest.iter().all(|t| t.workflow_mode == first.workflow_mode) => {
            first.workflow_mode
        }
        _ => WorkflowMode::Standard,
    }
}

/// Validates a group of briefs and their dependency graph, producing a deterministic
/// `ValidatedCampaign` with collision-free channels, elevated `proof_tier`, and composed goal.
///
/// `depends_on` keys and dependency values are `brief_id`s referencing `briefs`.
pub fn validate_and_build_campaign(
    briefs: &[BriefProposal],
    title_override: Option<&str>,
    depends_on: &BTreeMap<String, Vec<String>>,
) -> Result<ValidatedCampaign, CoreError> {
    if !(MIN_CAMPAIGN_TICKETS..=MAX_CAMPAIGN_TICKETS).contains(&briefs.len()) {
        return Err(CoreError::InvalidConfig(format!(
            "campaign requires between {MIN_CAMPAIGN_TICKETS} and {MAX_CAMPAIGN_TICKETS} briefs, got {}",
            briefs.len()
        )));
    }

    let mut brief_to_idx: BTreeMap<&str, usize> = BTreeMap::new();
    for (idx, brief) in briefs.iter().enumerate() {
        let brief_id = brief.id.trim();
        if brief_id.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "brief at index {idx} has an empty brief_id"
            )));
        }
        if brief_to_idx.insert(brief_id, idx).is_some() {
            return Err(CoreError::InvalidConfig(format!(
                "duplicate brief_id '{brief_id}' in campaign"
            )));
        }
    }

    let resolved_adj = validate_dependency_dag(briefs.len(), &brief_to_idx, depends_on)?;

    let proof_tier = briefs
        .iter()
        .fold(ProofTier::None, |acc, brief| acc.max(brief.proof_tier));

    let mut tickets = Vec::with_capacity(briefs.len());
    for (idx, brief) in briefs.iter().enumerate() {
        let ticket_deps = resolved_adj
            .get(idx)
            .map(|deps| {
                deps.iter()
                    .map(|&dep_idx| format!("t{}", dep_idx + 1))
                    .collect()
            })
            .unwrap_or_default();
        tickets.push(build_campaign_ticket(idx + 1, brief, ticket_deps)?);
    }

    let first_title = tickets.first().map_or("", |t| t.title.as_str());
    let title = match title_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => custom.to_owned(),
        None if tickets.len() == 1 => first_title.to_owned(),
        None => format!(
            "Batch ({} tickets): {first_title} + {} more",
            tickets.len(),
            tickets.len().saturating_sub(1)
        ),
    };

    let composed_goal = compose_campaign_goal(&title, &tickets);

    Ok(ValidatedCampaign {
        title,
        proof_tier,
        tickets,
        composed_goal,
    })
}

/// Deterministically synthesizes the unified Coordinator boot goal for any Batch run (1..=16 tickets).
pub fn compose_campaign_goal(title: &str, tickets: &[CampaignTicket]) -> String {
    let clean_title = title.trim();
    // The rules below name only roles and steps the run's mode has.
    let mode = shared_workflow_mode(tickets);
    let specs = mode.gates().pdd_specs;
    let review = if specs {
        "PDD verification"
    } else {
        "independent review"
    };
    let mut out = String::new();
    let _ = writeln!(out, "# Campaign: {clean_title}\n");
    if tickets.len() == 1 {
        let _ = writeln!(
            out,
            "Coordinate the 1 ticket in this Batch run: kept in its own worktree, with {review}, merged into the root's branch through the merge queue (additional tickets may be added mid-run in parallel).\n"
        );
    } else {
        let _ = writeln!(
            out,
            "Coordinate all {} tickets in this Batch run: in parallel, kept separate, with {review}, merged into the root's branch one at a time.\n",
            tickets.len()
        );
    }
    let _ = writeln!(out, "## Tickets");

    for ticket in tickets {
        let display_id = ticket.ticket_id.to_ascii_uppercase();
        let deps = if ticket.depends_on.is_empty() {
            "none".to_owned()
        } else {
            ticket.depends_on.join(", ")
        };
        let _ = writeln!(
            out,
            "### {display_id} — {}\n\
             - Ticket ID: `{}` (brief_id: `{}`)\n\
             - Channel: `#{}`\n\
             - Spec ID: `{}`\n\
             - Proof Tier: `{}`\n\
             - Mode: `{}`\n\
             - Depends On: {deps}\n\
             - Goal: {}",
            ticket.title.trim(),
            ticket.ticket_id,
            ticket.brief_id,
            ticket.channel,
            ticket.spec_id,
            proof_tier_label(ticket.proof_tier),
            ticket.workflow_mode.as_str(),
            ticket.goal.trim(),
        );

        let decisions: Vec<&str> = ticket
            .locked_decisions
            .iter()
            .map(|d| d.trim())
            .filter(|d| !d.is_empty())
            .collect();
        if decisions.is_empty() {
            let _ = writeln!(out, "- Locked Decisions: none\n");
        } else {
            let _ = writeln!(out, "- Locked Decisions:");
            for decision in decisions {
                let _ = writeln!(out, "  - {decision}");
            }
            let _ = writeln!(out);
        }
    }

    let (rule2, rule3) = if specs {
        (
            "2. Keep each ticket's posts in its channel (`#t1-...` to `#tn-...`). Add one `@reviewer` per ticket with the same `ticket`: it audits that ticket's spec, which locks once it approves (a `@spec-challenger` is optional and never holds up the lock), and it signs off only that ticket's builders.",
            "3. Keep the `tracks` in `plan.json` current as tickets move through `spec` -> `signoff` -> `building` -> `reviewing` -> `merged` or `blocked`.",
        )
    } else {
        (
            "2. Keep each ticket's posts in its channel (`#t1-...` to `#tn-...`). This mode has no spec step. Add one `@reviewer` per ticket with the same `ticket`: it reviews and signs off only that ticket's builders.",
            "3. Keep the `tracks` in `plan.json` current as tickets move through `building` -> `reviewing` -> `merged` or `blocked`.",
        )
    };
    let auditor = if mode.allowed_roles().contains(&RoleId::SeamReviewer) {
        "@seam-reviewer"
    } else {
        "@reviewer"
    };
    let _ = writeln!(
        out,
        "## Campaign rules\n\
         1. Run `impact_scan` across all tickets first and give the builders disjoint `owned_paths`. Add one builder per ticket with `swarm{{action:\"add\", ticket:\"<id>\", ...}}`, in a `workspace:\"share\"` worktree; it owns that ticket's code, tests and rebases (no extra small builders, `integrator` or `test-fixer` workers). Tickets run in parallel, respecting `depends_on`.\n\
         {rule2}\n\
         {rule3}\n\
         4. Tickets land one at a time through the merge queue: a reviewer's approval of a builder's commit merges exactly that commit, after the tickets it depends on. Never merge by hand. On a conflict the queue tells the builder to rebase and get signed off again; `swarm{{action:\"merge\"}}` shows what is merged, waiting or failed.\n\
         5. Once every ticket is merged, add one `{auditor}` + `@qa` audit of the whole campaign over `base..HEAD` (no `ticket`; they sign with `whole_run:true`), then run `run_check{{mode:\"full\"}}` on the final HEAD before the final `[done]`. The broker refuses `[done]` without that whole-run approval at HEAD."
    );

    out
}

fn validate_dependency_dag(
    node_count: usize,
    brief_to_idx: &BTreeMap<&str, usize>,
    depends_on: &BTreeMap<String, Vec<String>>,
) -> Result<Vec<BTreeSet<usize>>, CoreError> {
    let mut adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); node_count];

    for (raw_src, raw_targets) in depends_on {
        let src_key = raw_src.trim();
        let Some(&src_idx) = brief_to_idx.get(src_key) else {
            return Err(CoreError::InvalidConfig(format!(
                "depends_on references unknown brief_id '{raw_src}'"
            )));
        };

        for raw_dst in raw_targets {
            let dst_key = raw_dst.trim();
            let Some(&dst_idx) = brief_to_idx.get(dst_key) else {
                return Err(CoreError::InvalidConfig(format!(
                    "depends_on for '{src_key}' references unknown dependency brief_id '{raw_dst}'"
                )));
            };
            if src_idx == dst_idx {
                return Err(CoreError::InvalidConfig(format!(
                    "brief '{src_key}' cannot depend on itself"
                )));
            }
            if let Some(slot) = adj.get_mut(src_idx) {
                slot.insert(dst_idx);
            }
        }
    }

    // Deterministic 3-color DFS cycle detection (0 = unvisited, 1 = visiting, 2 = visited).
    let mut color = vec![0u8; node_count];
    for start in 0..node_count {
        if color.get(start).copied() == Some(0) && has_cycle_dfs(start, &adj, &mut color) {
            return Err(CoreError::InvalidConfig(
                "campaign depends_on graph contains a cycle".to_owned(),
            ));
        }
    }

    Ok(adj)
}

fn has_cycle_dfs(node: usize, adj: &[BTreeSet<usize>], color: &mut [u8]) -> bool {
    if let Some(slot) = color.get_mut(node) {
        *slot = 1;
    }
    if let Some(neighbors) = adj.get(node) {
        for &next in neighbors {
            match color.get(next).copied() {
                Some(1) => return true,
                Some(0) if has_cycle_dfs(next, adj, color) => return true,
                _ => {}
            }
        }
    }
    if let Some(slot) = color.get_mut(node) {
        *slot = 2;
    }
    false
}

pub fn build_ticket_channel(ticket_id: &str, title: &str) -> Result<String, CoreError> {
    let prefix = format!("{ticket_id}-");
    let max_slug_len = ChannelName::MAX_LEN.saturating_sub(prefix.len());
    let slug = slugify_ascii(title, max_slug_len);
    let candidate = format!("{prefix}{slug}");
    let validated = ChannelName::parse(&candidate)?;
    Ok(validated.as_str().to_owned())
}

fn slugify_ascii(input: &str, max_len: usize) -> String {
    let mut slug = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.len() > max_len {
        slug.truncate(max_len);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    if slug.is_empty() {
        let mut fallback = "ticket".to_owned();
        fallback.truncate(max_len);
        fallback
    } else {
        slug
    }
}

const fn proof_tier_label(tier: ProofTier) -> &'static str {
    match tier {
        ProofTier::None => "none",
        ProofTier::Contract => "contract",
        ProofTier::Stateful => "stateful",
        ProofTier::Formal => "formal",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::advisor::BriefStatus;

    fn sample_brief(id: &str, title: &str, goal: &str, tier: ProofTier) -> BriefProposal {
        BriefProposal {
            id: id.to_owned(),
            title: title.to_owned(),
            goal: goal.to_owned(),
            locked_decisions: vec![format!("Rule for {id}")],
            proof_tier: tier,
            workflow_mode: crate::core::types::WorkflowMode::Standard,
            status: BriefStatus::Pending,
            launched_run_id: None,
            created_at_utc: "2026-12-01T00:00:00Z".to_owned(),
        }
    }

    #[test]
    fn builds_valid_campaign_with_dag_elevation_and_slugs() -> Result<(), CoreError> {
        let briefs = [
            sample_brief("b1", "!!! ???", "Core", ProofTier::Contract),
            sample_brief("b2", "API Routes & Auth", "Routes", ProofTier::Formal),
            sample_brief("b3", "API Routes & Auth", "UI", ProofTier::None),
        ];
        let deps = BTreeMap::from([
            ("b2".into(), vec!["b1".into()]),
            ("b3".into(), vec!["b2".into(), "b1".into(), "b1".into()]),
        ]);

        let c = validate_and_build_campaign(&briefs, None, &deps)?;
        assert_eq!(c.title, "Batch (3 tickets): !!! ??? + 2 more");
        assert_eq!(c.proof_tier, ProofTier::Formal);
        let channels: Vec<&str> = c.tickets.iter().map(|t| t.channel.as_str()).collect();
        assert_eq!(
            channels,
            vec!["t1-ticket", "t2-api-routes-auth", "t3-api-routes-auth"]
        );
        assert_eq!(c.tickets[0].depends_on, Vec::<String>::new());
        assert_eq!(c.tickets[1].depends_on, vec!["t1"]);
        assert_eq!(c.tickets[2].depends_on, vec!["t1", "t2"]);
        assert_eq!(c.composed_goal, compose_campaign_goal(&c.title, &c.tickets));
        Ok(())
    }

    #[test]
    fn rejects_invalid_counts_duplicates_blank_fields_and_cycles() -> Result<(), CoreError> {
        let empty = BTreeMap::new();
        assert!(validate_and_build_campaign(&[], None, &empty).is_err());

        let one = [sample_brief("b1", "  Solo  ", "Goal", ProofTier::Contract)];
        let solo = validate_and_build_campaign(&one, None, &empty)?;
        assert_eq!(solo.title, "Solo");
        assert_eq!(solo.tickets[0].channel, "t1-solo");
        assert!(!solo.composed_goal.contains("1 tickets"));

        let over: Vec<_> = (1..=17)
            .map(|i| sample_brief(&format!("b{i}"), "T", "G", ProofTier::Contract))
            .collect();
        assert!(validate_and_build_campaign(&over, None, &empty).is_err());

        let blank_id = [sample_brief("  ", "One", "Goal", ProofTier::Contract)];
        assert!(validate_and_build_campaign(&blank_id, None, &empty).is_err());

        let pair = [
            sample_brief("b1", "One", "G1", ProofTier::Contract),
            sample_brief("b2", "Two", "G2", ProofTier::Stateful),
        ];
        let cycle = BTreeMap::from([
            ("b1".into(), vec!["b2".into()]),
            ("b2".into(), vec!["b1".into()]),
        ]);
        assert!(validate_and_build_campaign(&pair, None, &cycle).is_err());
        let self_loop = BTreeMap::from([("b1".into(), vec!["b1".into()])]);
        assert!(validate_and_build_campaign(&pair, None, &self_loop).is_err());
        Ok(())
    }
}
