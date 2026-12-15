//! Blueprint board-card helpers, pending Blueprint counting, and startup reconciliation for
//! `Challenging` Blueprints interrupted by a Hub restart.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::hub::types::{HubBoardCard, RegisteredRepo, RunRecord, truncate_chars};
use crate::core::advisor::{BriefProposal, InterviewCard};
use crate::core::blueprint::{
    BlueprintBriefLink, BlueprintRecord, BlueprintStatus, ChallengeVerdict,
};
use crate::core::escalation::SwarmEscalation;

#[derive(Default)]
pub(super) struct RepoBoardSnapshot {
    pub interviews: Vec<InterviewCard>,
    pub briefs: Vec<BriefProposal>,
    pub blueprints: Vec<BlueprintRecord>,
    pub blueprint_links: Vec<BlueprintBriefLink>,
    pub runs: Vec<RunRecord>,
    pub escalations: Vec<SwarmEscalation>,
}

pub(super) fn load_repo_board_snapshot(store: &AdvisorStore) -> RepoBoardSnapshot {
    RepoBoardSnapshot {
        interviews: store.list_interview_cards().unwrap_or_default(),
        briefs: store.list_brief_proposals().unwrap_or_default(),
        blueprints: store.list_blueprints().unwrap_or_default(),
        blueprint_links: store.list_blueprint_brief_links(None).unwrap_or_default(),
        runs: store.list_run_records().unwrap_or_default(),
        escalations: store.list_escalations().unwrap_or_default(),
    }
}

pub(super) fn count_pending_blueprints(blueprints: &[BlueprintRecord]) -> usize {
    blueprints
        .iter()
        .filter(|b| {
            !matches!(
                b.status,
                BlueprintStatus::Materialized | BlueprintStatus::Dismissed
            )
        })
        .count()
}

pub(super) fn index_blueprint_links(
    links: Vec<BlueprintBriefLink>,
) -> HashMap<String, BlueprintBriefLink> {
    links
        .into_iter()
        .map(|link| (link.brief_id.clone(), link))
        .collect()
}

pub(super) fn collect_blueprint_plan_cards(
    repo: &RegisteredRepo,
    blueprints: Vec<BlueprintRecord>,
    cards: &mut Vec<HubBoardCard>,
) {
    for bp in blueprints.into_iter().filter(|b| {
        !matches!(
            b.status,
            BlueprintStatus::Materialized | BlueprintStatus::Dismissed
        )
    }) {
        let badge = blueprint_plan_badge(&bp);
        let subtitle_src = if bp.spec.summary.trim().is_empty() {
            bp.spec.problem.as_str()
        } else {
            bp.spec.summary.as_str()
        };
        let subtitle = truncate_chars(subtitle_src.lines().next().unwrap_or(""), 90);
        let timestamp_utc = bp.updated_at_utc.clone();
        cards.push(HubBoardCard {
            id: bp.id.clone(),
            column: "plan".to_owned(),
            kind: "blueprint".to_owned(),
            repo_id: repo.id.clone(),
            repo_name: repo.name.clone(),
            title: bp.spec.title.clone(),
            subtitle,
            badge: badge.to_owned(),
            target_tab: "advisor".to_owned(),
            run_id: None,
            brief: None,
            interview: None,
            escalation: None,
            blueprint: Some(bp),
            blueprint_link: None,
            timestamp_utc,
        });
    }
}

fn blueprint_plan_badge(bp: &BlueprintRecord) -> &'static str {
    match bp.status {
        BlueprintStatus::Challenging => "Challenging",
        BlueprintStatus::Locked => "Blueprint locked",
        BlueprintStatus::Draft => match bp.challenges.last().map(|r| r.verdict) {
            Some(ChallengeVerdict::Pass) => "Challenge passed",
            Some(ChallengeVerdict::Revise) => "Needs revision",
            Some(ChallengeVerdict::Reject) => "Rejected",
            None => "Blueprint draft",
        },
        BlueprintStatus::Materialized => "Materialized",
        BlueprintStatus::Dismissed => "Dismissed",
    }
}

/// Resets any `Challenging` Blueprint left behind by an abrupt Hub restart back to `Draft`
/// because no in-process Challenger task is running after `SwarmHub::open`.
pub(in crate::adapters::hub) fn reconcile_interrupted_blueprint_challenges(
    repos: &[RegisteredRepo],
) {
    for repo in repos {
        let repo_path = PathBuf::from(&repo.path);
        if !repo_path.is_absolute() || !repo_path.join(".swarm").is_dir() {
            continue;
        }
        let Ok(store) = AdvisorStore::open(&repo_path) else {
            continue;
        };
        let Ok(blueprints) = store.list_blueprints() else {
            continue;
        };
        for bp in blueprints {
            if bp.status == BlueprintStatus::Challenging {
                let _ = store.transition_blueprint_status(
                    &bp.id,
                    BlueprintStatus::Challenging,
                    BlueprintStatus::Draft,
                );
            }
        }
    }
}
