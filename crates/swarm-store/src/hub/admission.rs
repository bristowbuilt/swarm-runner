use super::{HubRunEntry, HubStore, StoreError};
use crate::codec::{Cols, query_opt};
use crate::execution::{Binding, ExecutionReader, ExecutionState, ExecutionWriter};
use serde_json::json;
use std::collections::BTreeSet;
use swarm_core::ids::RunId;
use swarm_core::scheduler::RunState;

const RENEWS: &str = "renews_denied_claim";
const RENEWED_BY: &str = "admission:renewed_by";

enum Previous {
    Run(RunId),
    Denied(Binding),
}

fn conflict() -> StoreError {
    StoreError::ConstraintViolation("invalid or superseded predecessor".into())
}

// A successor's immutable policy is the lock. Include in-flight claims so a
// second writer cannot skip a replacement while its run row is still absent.
// A denied replacement retains its slot for retry. A released launch without
// a run must disappear from both the predecessor and successor lookups.
// A missing scope row can still mean the first writer is about to reserve.
fn latest(
    writer: &ExecutionWriter<'_>,
    candidate: &Binding,
    workspace: &str,
    issues: &str,
) -> Result<Option<Previous>, StoreError> {
    // Trace supersession across the workspace, including a later approval with
    // a narrower scope. A single checkpoint cannot inherit two independent runs.
    // A released, unlaunched renewal without a denial cannot run again.
    // Keep its last denial as the approval to supersede. The old key stays
    // fenced, including while a fresh renewal is being bound below.
    let renewed_by = format!("$.outcomes.{RENEWED_BY}");
    let sql = "WITH issues(id) AS (SELECT value FROM json_each(?2)),
         attempts AS (
         SELECT e.run_id, e.claim_key, e.binding_json, e.policy_json,
                r.repo_id, r.state, r.rigour, r.id IS NULL AS unlaunched,
                json_extract(e.state_json,'$.outcomes.admission:denied') IS 1 AS denied,
                json_extract(e.state_json,?4) AS renewed_by,
                EXISTS(SELECT 1 FROM execution_reservations
                       WHERE resource='scope:'||e.run_id AND run_id IS NULL
                         AND fence > COALESCE(json_extract(e.state_json,
                             '$.outcomes.admission:prior_fence'),0)) AS released,
                json_extract(e.binding_json,'$.issue_uuid') AS primary_issue,
                json_extract(e.binding_json,'$.repo_id') AS bound_repo,
                json_extract(e.policy_json,'$.predecessor_run_id') AS predecessor
         FROM execution_claims e LEFT JOIN runs r ON r.id=e.run_id
         WHERE json_extract(e.binding_json,'$.workspace_id')=?1
           AND e.run_id<>?3),
         claims AS (
             SELECT a.* FROM attempts a
             WHERE NOT a.unlaunched
                OR (NOT a.denied AND NOT a.released)
                OR (a.denied AND a.predecessor IS NOT NULL AND (
                    a.renewed_by IS NULL OR EXISTS (
                        SELECT 1 FROM attempts n
                        WHERE n.run_id=a.renewed_by AND n.unlaunched
                          AND n.released AND NOT n.denied
                    )))),
         matching AS (
             SELECT c.*,
                    NOT EXISTS(SELECT 1 FROM claims WHERE predecessor=c.run_id) AS current_run
             FROM claims c
             WHERE c.primary_issue IN issues OR EXISTS (
                 SELECT 1 FROM json_each(c.policy_json,'$.rigour_binding.delivery_scope.issues')
                 WHERE key IN issues
             )
         )
         SELECT m.*, SUM(current_run) OVER () = 1 AS unambiguous,
                EXISTS(SELECT 1 FROM execution_reservations WHERE run_id=m.run_id
                       AND (m.unlaunched OR resource NOT GLOB 'execution-request:*')) AS active
         FROM matching m ORDER BY current_run DESC LIMIT 1";
    query_opt(
        writer.conn(),
        sql,
        [workspace, issues, candidate.run_id.as_str(), &renewed_by],
        |row| {
            let cols = Cols::new(row, "runs");
            let repo = candidate.identity["repo_id"]
                .as_str()
                .ok_or_else(conflict)?;
            if cols.bool("active")?
                || !cols.bool("unambiguous")?
                || cols.text("bound_repo").map_err(|_err| conflict())? != repo
            {
                return Err(conflict());
            }
            let predecessor = Binding {
                claim_key: cols.text("claim_key")?,
                run_id: cols.id("run_id")?,
                identity: cols.json("binding_json")?,
                policy: cols.json("policy_json")?,
            };
            if cols.bool("unlaunched")? {
                return if cols.bool("denied")? {
                    Ok(Previous::Denied(predecessor))
                } else {
                    Err(conflict())
                };
            }
            if cols.text("repo_id")? != repo || !cols.en::<RunState>("state")?.is_terminal() {
                return Err(conflict());
            }
            let previous = predecessor.rigour_binding_or_legacy()?;
            let hub_rigour = cols.en("rigour")?;
            // The run snapshot lives outside hub.db. Only the Hub value is
            // available here. Snapshot verification belongs to engine replacement.
            let first = writer
                .reader()
                .original_replacement(candidate.clone(), &predecessor.run_id)?;
            first
                .rigour_binding_or_legacy()?
                .check_successor(&previous, hub_rigour, hub_rigour)
                .map_err(|_err| conflict())?;
            first.check_design_successor(&predecessor)?;
            Ok(Previous::Run(predecessor.run_id))
        },
    )
}

impl ExecutionReader<'_> {
    /// Follow approved changes back to the claim that first replaced this run.
    /// A denial has no checkpoint. Validate each grant against the one it
    /// supersedes before comparing the first grant with the persisted run.
    pub fn original_replacement(
        &self,
        mut claim: Binding,
        predecessor: &RunId,
    ) -> Result<Binding, StoreError> {
        let mut seen = BTreeSet::new();
        while let Some(from) = claim.policy.get(RENEWS) {
            let id = serde_json::from_value(from.clone()).map_err(|_err| conflict())?;
            let record = self.by_run(&id)?.ok_or_else(conflict)?;
            let prior = record.binding;
            if !seen.insert(id)
                || prior.policy["predecessor_run_id"] != predecessor.as_str()
                || prior.identity["workspace_id"] != claim.identity["workspace_id"]
                || prior.identity["repo_id"] != claim.identity["repo_id"]
                || record.state.outcomes.get("admission:denied") != Some(&json!(true))
                || record.state.outcomes.get(RENEWED_BY) != Some(&json!(claim.run_id))
            {
                return Err(conflict());
            }
            let old = prior.rigour_binding()?.ok_or_else(conflict)?;
            let new = claim.rigour_binding()?.ok_or_else(conflict)?;
            let (Some(before), Some(after)) = (&old.delivery_scope, &new.delivery_scope) else {
                return Err(conflict());
            };
            if before.base_sha == after.base_sha
                || old.approval_ref == new.approval_ref
                || !before.matches(&after.issues)
            {
                return Err(conflict());
            }
            new.check_approval_successor(&old)
                .map_err(|_err| conflict())?;
            claim.check_design_successor(&prior)?;
            claim = prior;
        }
        Ok(claim)
    }
}

fn bind_previous(writer: &ExecutionWriter<'_>, candidate: &mut Binding) -> Result<(), StoreError> {
    let c = &candidate.identity;
    let Some((workspace, issue)) = c["workspace_id"].as_str().zip(c["issue_uuid"].as_str()) else {
        return if candidate.policy.get("predecessor_run_id").is_some() {
            Err(conflict())
        } else {
            Ok(())
        };
    };
    let successor = candidate.rigour_binding_or_legacy()?;
    // Only the owner-bound scope can connect different primary issues. An unbound
    // request's issue_requirements list grants no authority over other runs.
    let issues = match &successor.delivery_scope {
        Some(scope) => json!(scope.issues.keys().collect::<Vec<_>>()),
        None => json!([issue]),
    }
    .to_string();
    let current = |claim: &Binding| latest(writer, claim, workspace, &issues);
    let previous = match current(candidate)? {
        None => None,
        Some(Previous::Run(id)) => Some(id),
        Some(Previous::Denied(denied)) => {
            // Fence the denied key and validate the new grant in the same
            // transaction. Any failure, including an incorrect explicit
            // predecessor, rolls back the fence and leaves the retry intact.
            if writer.reader().by_key(&candidate.claim_key)?.is_some() {
                return Err(conflict());
            }
            writer.update(&denied, |state| {
                state
                    .outcomes
                    .insert(RENEWED_BY.into(), json!(candidate.run_id));
                Ok(())
            })?;
            candidate.policy[RENEWS] = json!(denied.run_id);
            let Some(Previous::Run(id)) = current(candidate)? else {
                return Err(conflict());
            };
            Some(id)
        }
    };
    match (previous, candidate.policy.get("predecessor_run_id")) {
        (None, None) => Ok(()),
        (Some(id), Some(value)) if value == id.as_str() => Ok(()),
        (Some(id), None) => {
            candidate.policy["predecessor_run_id"] = json!(id);
            candidate.policy["inferred_predecessor"] = json!(true);
            Ok(())
        }
        _ => Err(conflict()),
    }
}

impl HubStore {
    /// Only a new claim or a confirmed reservation denial permits dispatch.
    /// Existing keys ignore the caller's fresh candidate id.
    pub async fn claim_admission(
        &self,
        mut candidate: Binding,
    ) -> Result<(Binding, bool), StoreError> {
        self.execution_write(move |writer| {
            if let Some(record) = writer.reader().by_key(&candidate.claim_key)? {
                let stored = record.binding;
                if stored.policy["inferred_predecessor"] == true
                    && candidate.policy.get("predecessor_run_id").is_none()
                {
                    candidate.policy["predecessor_run_id"] =
                        stored.policy["predecessor_run_id"].clone();
                    candidate.policy["inferred_predecessor"] = json!(true);
                }
                if let Some(from) = stored.policy.get(RENEWS)
                    && candidate.policy.get(RENEWS).is_none()
                {
                    candidate.policy[RENEWS] = from.clone();
                }
                if stored.identity != candidate.identity || stored.policy != candidate.policy {
                    return Err(StoreError::ConstraintViolation(
                        "admission payload changed".into(),
                    ));
                }
                if record.state.outcomes.contains_key(RENEWED_BY) {
                    return Err(conflict());
                }
                if record.state.outcomes.get("admission:denied") != Some(&json!(true)) {
                    return Ok((stored, false));
                }
                candidate.run_id = stored.run_id.clone();
                bind_previous(writer, &mut candidate)?;
                if candidate != stored {
                    return Err(conflict());
                }
                // Only a release after this retry can retire its in-flight claim.
                let prior: Option<i64> = writer.conn().query_row(
                    "SELECT MAX(fence) FROM execution_reservations WHERE resource='scope:'||?1",
                    [stored.run_id.as_str()],
                    |row| row.get(0),
                )?;
                writer.update(&stored, |s| {
                    if let Some(fence) = prior {
                        s.outcomes
                            .insert("admission:prior_fence".into(), json!(fence));
                    }
                    s.outcomes.remove("admission:denied");
                    Ok(())
                })?;
                return Ok((stored, true));
            }
            // Renewal links come only from the current stored denial.
            if candidate.policy.get(RENEWS).is_some() {
                return Err(conflict());
            }
            bind_previous(writer, &mut candidate)?;
            writer.claim(&candidate, &ExecutionState::default())?;
            Ok((candidate, true))
        })
        .await
    }

    /// A claim survives a missing run row. Never infer acceptance from a workspace.
    pub async fn admission_run(
        &self,
        binding: &Binding,
    ) -> Result<Option<HubRunEntry>, StoreError> {
        let expected = binding.clone();
        self.execution_read(move |reader| reader.checked(&expected))
            .await?;
        self.get_run(&binding.run_id).await
    }
}
