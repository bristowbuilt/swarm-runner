use std::collections::BTreeSet;
use std::fmt::{self, Write as _};

use serde::{Deserialize, Serialize};

use super::{CampaignTicket, MAX_CAMPAIGN_TICKETS, build_ticket_channel};
use crate::core::advisor::{BriefProposal, BriefStatus};
use crate::core::pdd::matches_simple_glob;
use crate::core::types::{ChannelName, ProofTier, WorkflowMode};

/// Lifecycle phase of a running Batch relevant to mid-run ticket additions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchRunPhase {
    /// Active ticket work is underway; compatible tickets may still be appended.
    Active,
    /// Final whole-run review / seam-review has started; new tickets must be refused.
    FinalReview,
    /// The run is closing, completed, stopped, paused, or otherwise no longer running.
    ClosingOrEnded,
}

/// Snapshot of one existing ticket inside a running Batch for mid-run refusal guards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExistingTicketContext {
    pub ticket_id: String,
    #[serde(default)]
    pub brief_id: Option<String>,
    pub title: String,
    #[serde(default)]
    pub channel: Option<String>,
    /// True once the ticket's work is merged into the base branch.
    pub merged: bool,
    /// Repo-relative owned path globs across builders assigned to this ticket.
    #[serde(default)]
    pub owned_paths: Vec<String>,
}

/// Live state of a running Batch validated by [`validate_add_ticket_to_batch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningBatchContext {
    pub run_id: String,
    pub proof_tier: ProofTier,
    pub workflow_mode: WorkflowMode,
    pub phase: BatchRunPhase,
    pub existing_tickets: Vec<ExistingTicketContext>,
    /// Existing channel names on the live broker (used to guarantee collision-free channels).
    #[serde(default)]
    pub existing_channels: Vec<String>,
}

/// Structured refusal reason when a candidate brief cannot be appended to a running Batch.
///
/// Every variant's [`Self::plain_words_message`] (and `Display`) produces a plain-English
/// explanation naming the cause and noting the option to queue the brief for the next run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AddTicketRefusal {
    /// Guard 1: The running Batch already has `>= MAX_CAMPAIGN_TICKETS` (16) tickets.
    TicketCapReached {
        current_count: usize,
        max_count: usize,
    },
    /// Guard 2: The running Batch is already in final whole-run review or closing/ended.
    RunInFinalReviewOrLater { phase: BatchRunPhase },
    /// Guard 3a: The brief's `workflow_mode` does not match the running Batch's `workflow_mode`.
    WorkflowModeMismatch {
        brief_mode: WorkflowMode,
        run_mode: WorkflowMode,
    },
    /// Guard 3b: The brief's `proof_tier` does not fit the running Batch's `proof_tier`.
    ProofTierMismatch {
        brief_tier: ProofTier,
        run_tier: ProofTier,
    },
    /// Guard 4: The brief's owned paths overlap an unmerged ticket's `owned_paths`.
    OwnedPathOverlap {
        conflicting_ticket_id: String,
        conflicting_path: String,
        candidate_path: String,
    },
    /// Guard 5a: The candidate brief is not `Pending` (`Launched` or `Dismissed`).
    BriefNotPending {
        brief_id: String,
        status: BriefStatus,
    },
    /// Guard 5b: A dependency entry is empty, self-referential, or matches no existing ticket/brief ID.
    UnknownDependency { dependency: String },
    /// Guard 5c: The candidate brief has blank required fields or is already in this Batch.
    InvalidBrief { reason: String },
}

const QUEUE_HINT: &str = "You can queue this brief for the next run instead.";

impl AddTicketRefusal {
    /// True when this refusal represents a running-Batch state conflict (`409 Conflict`)
    /// rather than an invalid brief/request input (`400 Bad Request`).
    pub const fn is_conflict(&self) -> bool {
        matches!(
            self,
            Self::TicketCapReached { .. }
                | Self::RunInFinalReviewOrLater { .. }
                | Self::WorkflowModeMismatch { .. }
                | Self::ProofTierMismatch { .. }
                | Self::OwnedPathOverlap { .. }
        )
    }

    /// Plain-words refusal explanation naming the reason and noting the option to queue for the next run.
    pub fn plain_words_message(&self) -> String {
        match self {
            Self::TicketCapReached {
                current_count,
                max_count,
            } => format!(
                "This running batch already has {current_count} tickets (the limit is {max_count}), so another ticket cannot be added right now. {QUEUE_HINT}"
            ),
            Self::RunInFinalReviewOrLater { phase } => format!(
                "This batch is {}, so new tickets cannot be added. {QUEUE_HINT}",
                match phase {
                    BatchRunPhase::FinalReview => "already in final whole-run review",
                    BatchRunPhase::ClosingOrEnded => "already closing or has stopped",
                    BatchRunPhase::Active => "no longer accepting new tickets",
                }
            ),
            Self::WorkflowModeMismatch {
                brief_mode,
                run_mode,
            } => format!(
                "This brief uses the '{}' workflow mode, which does not match the running batch's '{}' workflow mode. {QUEUE_HINT}",
                brief_mode.as_str(),
                run_mode.as_str()
            ),
            Self::ProofTierMismatch {
                brief_tier,
                run_tier,
            } => format!(
                "This brief requires the '{}' proof tier, which does not fit the running batch's '{}' proof tier. {QUEUE_HINT}",
                tier_str(*brief_tier),
                tier_str(*run_tier)
            ),
            Self::OwnedPathOverlap {
                conflicting_ticket_id: tid,
                conflicting_path: ex,
                candidate_path: cp,
            } if ex == cp => format!(
                "This brief touches '{cp}', which overlaps with unmerged ticket {tid}. Wait for {tid} to merge or queue this brief for the next run instead."
            ),
            Self::OwnedPathOverlap {
                conflicting_ticket_id: tid,
                conflicting_path: ex,
                candidate_path: cp,
            } => format!(
                "This brief touches '{cp}', which overlaps with '{ex}' owned by unmerged ticket {tid}. Wait for {tid} to merge or queue this brief for the next run instead."
            ),
            Self::BriefNotPending { brief_id, status } => format!(
                "Brief '{brief_id}' is already {} and cannot be added to this batch. You can queue a pending brief for the next run instead.",
                match status {
                    BriefStatus::Pending => "pending",
                    BriefStatus::Launched => "launched",
                    BriefStatus::Dismissed => "dismissed",
                }
            ),
            Self::UnknownDependency { dependency } => match dependency.trim() {
                "" => format!(
                    "A dependency entry is blank and does not match any ticket in this batch. Fix the dependency or {QUEUE_HINT}"
                ),
                dep => format!(
                    "Dependency '{dep}' does not match any existing ticket in this batch. Fix the dependency or {QUEUE_HINT}"
                ),
            },
            Self::InvalidBrief { reason } => {
                format!("This brief cannot be added to the running batch: {reason}. {QUEUE_HINT}")
            }
        }
    }
}

impl fmt::Display for AddTicketRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.plain_words_message())
    }
}

impl std::error::Error for AddTicketRefusal {}

/// Extracts normalized repo-relative file/glob paths referenced in a brief's `goal` and
/// `locked_decisions`, ignoring URLs, absolute `/api/...` routes, `..` traversal, and prose ratios.
// ponytail: BriefProposal has no dedicated `owned_paths` field yet, so guard 4 extracts paths/globs
// mentioned in `goal` and `locked_decisions`; a brief that names no files cannot trigger an overlap.
pub fn extract_brief_owned_paths(brief: &BriefProposal) -> Vec<String> {
    let mut out = Vec::new();
    for text in std::iter::once(brief.goal.as_str())
        .chain(brief.locked_decisions.iter().map(String::as_str))
    {
        for raw in text.split_whitespace() {
            if let Some(norm) = extract_repo_path_token(raw)
                && !out.contains(&norm)
            {
                out.push(norm);
            }
        }
    }
    out
}

/// Returns `true` when two repo-relative file paths or glob patterns overlap.
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let (na, nb) = (normalize_owned_path(a), normalize_owned_path(b));
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb || matches_simple_glob(&na, &nb) || matches_simple_glob(&nb, &na) {
        return true;
    }
    let (segs_a, segs_b) = (pattern_segments(&na), pattern_segments(&nb));
    wildcard_overlap(
        &segs_a,
        &segs_b,
        |s| *s == "**",
        |sa, sb| {
            wildcard_overlap(
                sa.as_bytes(),
                sb.as_bytes(),
                |c| *c == b'*',
                |ca, cb| *ca == b'?' || *cb == b'?' || ca == cb,
            )
        },
    )
}

/// Validates a candidate `BriefProposal` + optional `depends_on` (accepting existing `ticket_id` or
/// `brief_id` entries) against a running Batch's live state, enforcing all 5 refusal guards and
/// returning the next deterministic `CampaignTicket` (`t<N+1>`, collision-free `t<N+1>-<slug>`,
/// and `campaign-<channel>` spec ID).
pub fn validate_add_ticket_to_batch(
    ctx: &RunningBatchContext,
    brief: &BriefProposal,
    depends_on: &[String],
    candidate_owned_paths: &[String],
) -> Result<CampaignTicket, AddTicketRefusal> {
    if ctx.phase != BatchRunPhase::Active {
        return Err(AddTicketRefusal::RunInFinalReviewOrLater { phase: ctx.phase });
    }
    if ctx.existing_tickets.len() >= MAX_CAMPAIGN_TICKETS {
        return Err(AddTicketRefusal::TicketCapReached {
            current_count: ctx.existing_tickets.len(),
            max_count: MAX_CAMPAIGN_TICKETS,
        });
    }
    if brief.status != BriefStatus::Pending {
        return Err(AddTicketRefusal::BriefNotPending {
            brief_id: brief.id.clone(),
            status: brief.status,
        });
    }
    let (brief_id, title, goal) = (brief.id.trim(), brief.title.trim(), brief.goal.trim());
    if brief_id.is_empty() || title.is_empty() || goal.is_empty() {
        return Err(AddTicketRefusal::InvalidBrief {
            reason: "brief id, title, and goal must not be blank".to_owned(),
        });
    }
    if ctx
        .existing_tickets
        .iter()
        .any(|t| t.brief_id.as_deref() == Some(brief_id))
    {
        return Err(AddTicketRefusal::InvalidBrief {
            reason: format!("brief '{brief_id}' is already part of this batch"),
        });
    }
    if brief.workflow_mode != ctx.workflow_mode {
        return Err(AddTicketRefusal::WorkflowModeMismatch {
            brief_mode: brief.workflow_mode,
            run_mode: ctx.workflow_mode,
        });
    }
    if brief.proof_tier > ctx.proof_tier {
        return Err(AddTicketRefusal::ProofTierMismatch {
            brief_tier: brief.proof_tier,
            run_tier: ctx.proof_tier,
        });
    }

    let resolved_deps = resolve_mid_run_dependencies(ctx, brief_id, depends_on)?;
    check_unmerged_owned_path_overlaps(ctx, brief, candidate_owned_paths)?;

    let ticket_id = format!("t{}", next_ticket_ordinal(&ctx.existing_tickets));
    let channel = build_collision_free_channel(&ticket_id, title, ctx)?;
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
        depends_on: resolved_deps,
    })
}

/// Formats the `@coordinator` board notice posted on `#main` when a ticket is appended mid-run,
/// containing its ticket ID, brief ID, `#channel`, spec ID, dependencies, goal, and locked decisions.
pub fn format_mid_run_ticket_notice(ticket: &CampaignTicket) -> String {
    let deps = if ticket.depends_on.is_empty() {
        "none".to_owned()
    } else {
        ticket.depends_on.join(", ")
    };
    let mut out = String::new();
    let _ = writeln!(
        out,
        "@coordinator New ticket added mid-run ({id} — {title}):\n\
         - Ticket ID: `{id}` (brief_id: `{bid}`)\n\
         - Channel: #{ch}\n\
         - Spec ID: `{spec}`\n\
         - Proof Tier: `{tier}`\n\
         - Mode: `{mode}`\n\
         - Depends On: {deps}\n\
         - Goal: {goal}",
        id = ticket.ticket_id,
        title = ticket.title.trim(),
        bid = ticket.brief_id,
        ch = ticket.channel,
        spec = ticket.spec_id,
        tier = tier_str(ticket.proof_tier),
        mode = ticket.workflow_mode.as_str(),
        goal = ticket.goal.trim(),
    );
    let decisions: Vec<&str> = ticket
        .locked_decisions
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .collect();
    if decisions.is_empty() {
        let _ = writeln!(out, "- Locked Decisions: none");
    } else {
        let _ = writeln!(out, "- Locked Decisions:");
        for d in decisions {
            let _ = writeln!(out, "  - {d}");
        }
    }
    let _ = write!(
        out,
        "Spawn workers for `{}` in #{} while existing tickets continue uninterrupted.",
        ticket.ticket_id, ticket.channel
    );
    out
}

fn check_unmerged_owned_path_overlaps(
    ctx: &RunningBatchContext,
    brief: &BriefProposal,
    candidate_owned_paths: &[String],
) -> Result<(), AddTicketRefusal> {
    let mut cand_paths = extract_brief_owned_paths(brief);
    for norm in candidate_owned_paths
        .iter()
        .map(|p| normalize_owned_path(p))
    {
        if !norm.is_empty() && !cand_paths.contains(&norm) {
            cand_paths.push(norm);
        }
    }
    for ex in ctx.existing_tickets.iter().filter(|t| !t.merged) {
        for cp in &cand_paths {
            if let Some(ep) = ex.owned_paths.iter().find(|ep| paths_overlap(cp, ep)) {
                return Err(AddTicketRefusal::OwnedPathOverlap {
                    conflicting_ticket_id: ex.ticket_id.clone(),
                    conflicting_path: ep.clone(),
                    candidate_path: cp.clone(),
                });
            }
        }
    }
    Ok(())
}

fn resolve_mid_run_dependencies(
    ctx: &RunningBatchContext,
    candidate_brief_id: &str,
    depends_on: &[String],
) -> Result<Vec<String>, AddTicketRefusal> {
    let (mut resolved, mut seen) = (Vec::new(), BTreeSet::new());
    for raw in depends_on {
        let dep = raw.trim();
        let matched = (!dep.is_empty() && dep != candidate_brief_id).then(|| {
            ctx.existing_tickets
                .iter()
                .find(|t| t.ticket_id == dep || t.brief_id.as_deref() == Some(dep))
        });
        let Some(Some(tk)) = matched else {
            return Err(AddTicketRefusal::UnknownDependency {
                dependency: if dep.is_empty() {
                    raw.clone()
                } else {
                    dep.to_owned()
                },
            });
        };
        if seen.insert(tk.ticket_id.clone()) {
            resolved.push(tk.ticket_id.clone());
        }
    }
    Ok(resolved)
}

fn next_ticket_ordinal(existing: &[ExistingTicketContext]) -> usize {
    let max_num = existing
        .iter()
        .filter_map(|t| t.ticket_id.strip_prefix('t')?.parse::<usize>().ok())
        .max()
        .unwrap_or(0);
    existing.len().max(max_num) + 1
}

fn build_collision_free_channel(
    ticket_id: &str,
    title: &str,
    ctx: &RunningBatchContext,
) -> Result<String, AddTicketRefusal> {
    let base =
        build_ticket_channel(ticket_id, title).map_err(|err| AddTicketRefusal::InvalidBrief {
            reason: err.to_string(),
        })?;
    let occupied: BTreeSet<String> = ctx
        .existing_channels
        .iter()
        .map(String::as_str)
        .chain(
            ctx.existing_tickets
                .iter()
                .filter_map(|t| t.channel.as_deref()),
        )
        .map(|c| c.trim().to_ascii_lowercase())
        .collect();
    if !occupied.contains(&base) {
        return Ok(base);
    }
    for n in 2usize..=999 {
        let suffix = format!("-{n}");
        let max_stem = ChannelName::MAX_LEN.saturating_sub(suffix.len());
        let stem = base[..base.len().min(max_stem)].trim_end_matches('-');
        let candidate = format!("{stem}{suffix}");
        if !occupied.contains(&candidate) && ChannelName::parse(&candidate).is_ok() {
            return Ok(candidate);
        }
    }
    Err(AddTicketRefusal::InvalidBrief {
        reason: format!("could not allocate a unique channel name for ticket '{ticket_id}'"),
    })
}

fn normalize_owned_path(raw: &str) -> String {
    let mut norm = raw.trim().replace('\\', "/");
    while let Some(rest) = norm.strip_prefix("./") {
        norm = rest.to_owned();
    }
    norm
}

fn extract_repo_path_token(raw: &str) -> Option<String> {
    let mut tok = raw.trim_start_matches(['`', '\'', '"', '(', '[', '<', '{']);
    loop {
        let next =
            tok.trim_end_matches(['`', '\'', '"', ')', ']', '>', '}', ',', ';', ':', '!', '?']);
        let next = if next.ends_with('.') && !next.ends_with("..") {
            &next[..next.len() - 1]
        } else {
            next
        };
        if next.len() == tok.len() {
            break;
        }
        tok = next;
    }
    if tok.is_empty()
        || tok.contains("://")
        || tok.starts_with(['/', '\\'])
        || tok.contains("..")
        || tok.contains("//")
        || tok
            .chars()
            .any(|c| matches!(c, '{' | '}' | '?' | '#' | '@' | ':'))
    {
        return None;
    }
    let norm = normalize_owned_path(tok);
    let trailing_slash = norm.ends_with('/');
    let segs: Vec<&str> = norm.trim_end_matches('/').split('/').collect();
    if !norm.contains('/')
        || !segs.first()?.chars().any(|c| c.is_ascii_alphabetic())
        || !segs.iter().all(|s| {
            !s.is_empty()
                && *s != "."
                && *s != ".."
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*'))
        })
    {
        return None;
    }
    let has_ext = segs.last()?.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && (1..=10).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
    });
    (trailing_slash || norm.contains('*') || has_ext).then_some(norm)
}

fn pattern_segments(pattern: &str) -> Vec<&str> {
    if let Some(dir) = pattern.strip_suffix('/') {
        let mut segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
        segs.push("**");
        segs
    } else {
        pattern.split('/').filter(|s| !s.is_empty()).collect()
    }
}

fn wildcard_overlap<T>(
    a: &[T],
    b: &[T],
    is_wild: impl Fn(&T) -> bool,
    eq_elem: impl Fn(&T, &T) -> bool,
) -> bool {
    let (m, n) = (a.len(), b.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[m][n] = true;
    for i in (0..=m).rev() {
        for j in (0..=n).rev() {
            let mut ok = dp[i][j];
            if i < m && is_wild(&a[i]) {
                ok = ok || dp[i + 1][j] || (j < n && dp[i][j + 1]);
            }
            if j < n && is_wild(&b[j]) {
                ok = ok || dp[i][j + 1] || (i < m && dp[i + 1][j]);
            }
            if !ok && i < m && j < n && !is_wild(&a[i]) && !is_wild(&b[j]) && eq_elem(&a[i], &b[j])
            {
                ok = dp[i + 1][j + 1];
            }
            dp[i][j] = ok;
        }
    }
    dp[0][0]
}

const fn tier_str(tier: ProofTier) -> &'static str {
    match tier {
        ProofTier::None => "none",
        ProofTier::Contract => "contract",
        ProofTier::Stateful => "stateful",
        ProofTier::Formal => "formal",
    }
}
