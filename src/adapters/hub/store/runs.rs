use std::collections::HashSet;
use std::fs;
use std::path::Path;

use rusqlite::params;

use super::AdvisorStore;
use crate::adapters::hub::types::{HubError, RunRecord};
use crate::core::advisor::{BriefProposal, BriefStatus, RunDigest};
use crate::core::types::{ProofTier, WorkflowMode};

impl AdvisorStore {
    pub fn upsert_run_record(&self, rec: &RunRecord) -> Result<(), HubError> {
        let tier_str = serde_json::to_string(&rec.proof_tier)?;
        let mode_str = serde_json::to_string(&rec.workflow_mode)?;
        self.conn.execute(
            "INSERT INTO run_records
                 (run_id, title, goal, run_dir, proof_tier, workflow_mode, status, started_at_utc, finished_at_utc, summary)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(run_id) DO UPDATE SET
                 title = excluded.title,
                 workflow_mode = excluded.workflow_mode,
                 status = excluded.status,
                 finished_at_utc = excluded.finished_at_utc,
                 summary = excluded.summary",
            params![
                rec.run_id,
                rec.title,
                rec.goal,
                rec.run_dir,
                tier_str,
                mode_str,
                rec.status,
                rec.started_at_utc,
                rec.finished_at_utc,
                rec.summary,
            ],
        )?;
        Ok(())
    }

    pub(in crate::adapters::hub) fn record_campaign_launch(
        &self,
        rec: &RunRecord,
        briefs: &[BriefProposal],
    ) -> Result<Vec<BriefProposal>, HubError> {
        let tier_str = serde_json::to_string(&rec.proof_tier)?;
        let mode_str = serde_json::to_string(&rec.workflow_mode)?;
        let launched_status_str = serde_json::to_string(&BriefStatus::Launched)?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO run_records
                 (run_id, title, goal, run_dir, proof_tier, workflow_mode, status, started_at_utc, finished_at_utc, summary)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(run_id) DO UPDATE SET
                 title = excluded.title,
                 workflow_mode = excluded.workflow_mode,
                 status = excluded.status,
                 finished_at_utc = excluded.finished_at_utc,
                 summary = excluded.summary",
            params![
                rec.run_id,
                rec.title,
                rec.goal,
                rec.run_dir,
                tier_str,
                mode_str,
                rec.status,
                rec.started_at_utc,
                rec.finished_at_utc,
                rec.summary,
            ],
        )?;
        let mut updated = Vec::with_capacity(briefs.len());
        for brief in briefs {
            let mut next = brief.clone();
            brief.title.trim().clone_into(&mut next.title);
            brief.goal.trim().clone_into(&mut next.goal);
            next.status = BriefStatus::Launched;
            next.launched_run_id = Some(rec.run_id.clone());
            let brief_tier_str = serde_json::to_string(&next.proof_tier)?;
            let changed = tx.execute(
                "UPDATE brief_proposals
                 SET title = ?1, goal = ?2, proof_tier = ?3, status = ?4, launched_run_id = ?5
                 WHERE id = ?6",
                params![
                    next.title,
                    next.goal,
                    brief_tier_str,
                    launched_status_str,
                    rec.run_id,
                    next.id,
                ],
            )?;
            if changed == 0 {
                return Err(HubError::BriefNotFound(next.id));
            }
            updated.push(next);
        }
        tx.commit()?;
        Ok(updated)
    }

    pub fn list_run_records(&self) -> Result<Vec<RunRecord>, HubError> {
        let mut stmt = self.conn.prepare(
            "SELECT run_id, title, goal, run_dir, proof_tier, status, started_at_utc, finished_at_utc, summary, workflow_mode
             FROM run_records ORDER BY started_at_utc DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, String>(9)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (
                run_id,
                title,
                goal,
                run_dir,
                tier_str,
                status,
                started_at_utc,
                finished_at_utc,
                summary,
                mode_str,
            ) = row?;
            let proof_tier: ProofTier =
                serde_json::from_str(&tier_str).unwrap_or(ProofTier::Standard);
            let workflow_mode: WorkflowMode =
                serde_json::from_str(&mode_str).unwrap_or(WorkflowMode::Standard);
            out.push(RunRecord {
                run_id,
                title,
                goal,
                run_dir,
                proof_tier,
                workflow_mode,
                status,
                started_at_utc,
                finished_at_utc,
                summary,
            });
        }
        Ok(out)
    }

    pub fn recent_run_digests(&self, limit: usize) -> Result<Vec<RunDigest>, HubError> {
        let records = self.list_run_records()?;
        Ok(records
            .into_iter()
            .take(limit)
            .map(|r| RunDigest {
                run_id: r.run_id,
                title: r.title,
                status: r.status,
                summary: if r.summary.trim().is_empty() {
                    r.goal.lines().next().unwrap_or("").to_owned()
                } else {
                    r.summary
                },
            })
            .collect())
    }
}

/// Discovers CLI-created runs under `<repo>/.swarm/runs/<run_id>/run.db` not yet indexed in `advisor.db`.
pub(in crate::adapters::hub) fn merge_discovered_disk_runs(
    repo_root: &Path,
    runs: &mut Vec<RunRecord>,
) {
    let runs_dir = repo_root.join(".swarm/runs");
    let Ok(entries) = fs::read_dir(&runs_dir) else {
        return;
    };
    let existing: HashSet<String> = runs.iter().map(|r| r.run_id.clone()).collect();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() || !path.join("run.db").is_file() {
            continue;
        }
        let Some(run_id) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if existing.contains(&run_id) {
            continue;
        }
        runs.push(RunRecord {
            run_id: run_id.clone(),
            title: run_id,
            goal: String::new(),
            run_dir: path.to_string_lossy().into_owned(),
            proof_tier: ProofTier::Standard,
            workflow_mode: WorkflowMode::Standard,
            status: "past".to_owned(),
            started_at_utc: String::new(),
            finished_at_utc: None,
            summary: String::new(),
        });
    }
}
