use super::{HubRunEntry, HubStore, StoreError};
use crate::codec::{Cols, query_opt};
use crate::execution::{Binding, ExecutionState, ExecutionWriter};
use serde_json::json;
use swarm_core::scheduler::RunState;

fn conflict() -> StoreError {
    StoreError::ConstraintViolation("invalid or superseded predecessor".into())
}

// A successor's immutable policy is the lock. Include in-flight claims so a
// second writer cannot skip a replacement while its run row is still absent.
// A denied replacement retains its slot for retry. A released launch without
// a run must disappear from both the predecessor and successor lookups.
// A missing scope row can still mean the first writer is about to reserve.
fn bind_previous(writer: &ExecutionWriter<'_>, candidate: &mut Binding) -> Result<(), StoreError> {
    let c = &candidate.identity;
    let requested = candidate.policy.get("predecessor_run_id");
    let Some((workspace, issue)) = c["workspace_id"].as_str().zip(c["issue_uuid"].as_str()) else {
        return if requested.is_some() {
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
    // Trace supersession across the workspace, including a later approval with
    // a narrower scope. A single checkpoint cannot inherit two independent runs.
    let sql = "WITH issues(id) AS (SELECT value FROM json_each(?2)),
         claims AS (
         SELECT e.run_id, e.claim_key, e.binding_json, e.policy_json,
                r.repo_id, r.state, r.rigour,
                json_extract(e.binding_json,'$.issue_uuid') AS primary_issue,
                json_extract(e.binding_json,'$.repo_id') AS bound_repo,
                json_extract(e.policy_json,'$.predecessor_run_id') AS predecessor
         FROM execution_claims e LEFT JOIN runs r ON r.id=e.run_id
         WHERE json_extract(e.binding_json,'$.workspace_id')=?1
           AND e.run_id<>?3
           AND (r.id IS NOT NULL OR CASE
                WHEN json_extract(e.state_json,'$.outcomes.admission:denied') IS 1
                THEN json_extract(e.policy_json,'$.predecessor_run_id') IS NOT NULL
                ELSE NOT EXISTS(SELECT 1 FROM execution_reservations
                                WHERE resource='scope:'||e.run_id AND run_id IS NULL
                                  AND fence > COALESCE(json_extract(e.state_json,
                                      '$.outcomes.admission:prior_fence'),0))
                END)),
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
                       AND resource NOT GLOB 'execution-request:*') AS active
         FROM matching m ORDER BY current_run DESC LIMIT 1";
    let previous = query_opt(
        writer.conn(),
        sql,
        [workspace, &issues, candidate.run_id.as_str()],
        |row| {
            let cols = Cols::new(row, "runs");
            let repo = c["repo_id"].as_str().ok_or_else(conflict)?;
            if cols.bool("active")?
                || !cols.bool("unambiguous")?
                || cols.text("repo_id").map_err(|_err| conflict())? != repo
                || cols.text("bound_repo").map_err(|_err| conflict())? != repo
                || !cols.en::<RunState>("state")?.is_terminal()
            {
                return Err(conflict());
            }
            let predecessor = Binding {
                claim_key: cols.text("claim_key")?,
                run_id: cols.id("run_id")?,
                identity: cols.json("binding_json")?,
                policy: cols.json("policy_json")?,
            };
            let previous = predecessor.rigour_binding_or_legacy()?;
            let hub_rigour = cols.en("rigour")?;
            // The run snapshot lives outside hub.db. Only the Hub value is
            // available here. Snapshot verification belongs to engine replacement.
            successor
                .check_successor(&previous, hub_rigour, hub_rigour)
                .map_err(|_err| conflict())?;
            candidate.check_design_successor(&predecessor)?;
            Ok(predecessor.run_id)
        },
    )?;
    match (previous, requested) {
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
                if stored.identity != candidate.identity || stored.policy != candidate.policy {
                    return Err(StoreError::ConstraintViolation(
                        "admission payload changed".into(),
                    ));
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
