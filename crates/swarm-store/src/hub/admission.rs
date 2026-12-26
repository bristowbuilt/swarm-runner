use super::{HubRunEntry, HubStore, StoreError};
use crate::codec::{Cols, query_opt};
use crate::execution::{Binding, ExecutionState, ExecutionWriter};
use serde_json::json;
use swarm_core::{ids::RunId, scheduler::RunState};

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
    if !candidate.policy.is_object() {
        return Err(conflict());
    }
    let sql = "WITH claims AS (
         SELECT e.run_id, r.repo_id, r.state, r.rowid AS run_order,
                json_extract(e.binding_json,'$.repo_id') AS bound_repo,
                json_extract(e.policy_json,'$.predecessor_run_id') AS predecessor
         FROM execution_claims e LEFT JOIN runs r ON r.id=e.run_id
         WHERE json_extract(e.binding_json,'$.workspace_id')=?1
           AND json_extract(e.binding_json,'$.issue_uuid')=?2 AND e.run_id<>?3
           AND (r.id IS NOT NULL OR CASE
                WHEN json_extract(e.state_json,'$.outcomes.admission:denied') IS 1
                THEN json_extract(e.policy_json,'$.predecessor_run_id') IS NOT NULL
                ELSE NOT EXISTS(SELECT 1 FROM execution_reservations
                                WHERE resource='scope:'||e.run_id AND run_id IS NULL
                                  AND fence > COALESCE(json_extract(e.state_json,
                                      '$.outcomes.admission:prior_fence'),0))
                END))
         SELECT c.*,
                EXISTS(SELECT 1 FROM execution_reservations WHERE run_id=c.run_id
                       AND resource NOT GLOB 'execution-request:*') AS active,
                EXISTS(SELECT 1 FROM claims WHERE predecessor=c.run_id) AS superseded
         FROM claims c ORDER BY run_order IS NULL DESC, run_order DESC LIMIT 1";
    let previous = query_opt(
        writer.conn(),
        sql,
        [workspace, issue, candidate.run_id.as_str()],
        |row| {
            let cols = Cols::new(row, "runs");
            let id: RunId = cols.id("run_id")?;
            let repo = c["repo_id"].as_str().ok_or_else(conflict)?;
            if cols.bool("active")?
                || cols.bool("superseded")?
                || cols.text("repo_id").map_err(|_err| conflict())? != repo
                || cols.text("bound_repo").map_err(|_err| conflict())? != repo
                || !cols.en::<RunState>("state")?.is_terminal()
            {
                return Err(conflict());
            }
            Ok(id)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::HubRepoEntry;
    use swarm_core::{
        ids::{CommitSha, RepoId},
        rigour_contract::{ApprovalRef, BoundRigourMetadata, FormalProofSpec},
        types::Rigour,
    };
    use tempfile::TempDir;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    async fn open_hub() -> TestResult<(TempDir, HubStore)> {
        let dir = tempfile::tempdir()?;
        let hub = HubStore::open(dir.path().join("hub.db")).await?;
        hub.register_repo(&HubRepoEntry {
            id: RepoId::parse("repo-a")?,
            name: "Repo A".into(),
            path: "/src/a".into(),
            default_base_branch: "main".into(),
            github_enabled: false,
            auto_land_pr: false,
            auto_babysit_pr: false,
            created_at_utc: "2026-12-01T00:00:00Z".into(),
        })
        .await?;
        Ok((dir, hub))
    }

    fn terminal_run(id: &str, rigour: Rigour) -> TestResult<HubRunEntry> {
        Ok(HubRunEntry {
            id: RunId::parse(id)?,
            repo_id: RepoId::parse("repo-a")?,
            title: format!("Run {id}"),
            goal: "Enforce rigour continuity".into(),
            rigour,
            state: RunState::Completed,
            base_branch: "main".into(),
            base_sha: CommitSha::parse(&"a".repeat(40))?,
            run_branch: format!("swarm/{id}"),
            run_root_path: format!("/runs/{id}"),
            max_cost_usd: Some(10.0),
            max_turns_per_worker: 40,
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cost_usd: None,
            unreported_cost_turns: 0,
            created_at_utc: "2026-12-10T00:00:00Z".into(),
            updated_at_utc: "2026-12-10T00:01:00Z".into(),
            finished_at_utc: Some("2026-12-10T00:01:00Z".into()),
            applied_at_utc: None,
        })
    }

    fn formal_meta(
        approval: &str,
        revision: &str,
        proof: Option<FormalProofSpec>,
        supersedes: Option<&str>,
    ) -> TestResult<BoundRigourMetadata> {
        Ok(BoundRigourMetadata {
            minimum_rigour: Rigour::Formal,
            actual_rigour: Rigour::Formal,
            approval_ref: Some(ApprovalRef::try_from(approval.to_owned())?),
            design_revision: Some(revision.to_owned()),
            formal_proof: proof,
            supersedes_approval_ref: supersedes
                .map(|value| ApprovalRef::try_from(value.to_owned()))
                .transpose()?,
        })
    }

    const fn plain_meta(rigour: Rigour) -> BoundRigourMetadata {
        BoundRigourMetadata {
            minimum_rigour: rigour,
            actual_rigour: rigour,
            approval_ref: None,
            design_revision: None,
            formal_proof: None,
            supersedes_approval_ref: None,
        }
    }

    fn tla_proof() -> FormalProofSpec {
        FormalProofSpec::TlaPair {
            tla_path: ".swarm/formal/RigourFloor.tla".into(),
            cfg_path: ".swarm/formal/RigourFloor.cfg".into(),
        }
    }

    fn base_script_proof() -> FormalProofSpec {
        FormalProofSpec::BaseScript {
            script_path: ".swarm/formal/check".into(),
        }
    }

    fn scoped_binding(
        claim_key: &str,
        run_id: &str,
        issue: &str,
        predecessor: Option<&str>,
        meta: Option<&BoundRigourMetadata>,
    ) -> TestResult<Binding> {
        let mut policy = json!({"resource": "scope"});
        if let Some(prev) = predecessor {
            policy["predecessor_run_id"] = json!(prev);
        }
        let mut binding = Binding {
            claim_key: claim_key.into(),
            run_id: RunId::parse(run_id)?,
            identity: json!({
                "workspace_id": "ws",
                "repo_id": "repo-a",
                "issue_uuid": issue,
            }),
            policy,
        };
        if let Some(rigour) = meta {
            binding.set_rigour_binding(rigour)?;
        }
        Ok(binding)
    }

    async fn seed_terminal(
        hub: &HubStore,
        id: &str,
        issue: &str,
        bound_meta: Option<&BoundRigourMetadata>,
        hub_rigour: Rigour,
    ) -> TestResult<Binding> {
        let binding = scoped_binding(id, id, issue, None, bound_meta)?;
        hub.claim_admission(binding.clone()).await?;
        hub.create_run(&terminal_run(id, hub_rigour)?).await?;
        Ok(binding)
    }

    async fn deny_claim(hub: &HubStore, binding: &Binding, resource: &str) -> TestResult {
        let target = binding.clone();
        let resource = resource.to_owned();
        hub.execution_write(move |w| {
            let lease = w.reserve(&target, &resource, 0, i64::MAX)?;
            w.release(&lease)?;
            w.update(&target, |state| {
                state
                    .outcomes
                    .insert("admission:denied".into(), json!(true));
                Ok(())
            })
        })
        .await?;
        Ok(())
    }

    async fn assert_rejected_without_claim(hub: &HubStore, candidate: Binding) -> TestResult {
        let key = candidate.claim_key.clone();
        let run_id = candidate.run_id.clone();
        let err = hub
            .claim_admission(candidate)
            .await
            .err()
            .ok_or("expected claim_admission rejection")?;
        assert!(
            matches!(err, StoreError::ConstraintViolation(_)),
            "expected ConstraintViolation, got {err:?}"
        );
        let stored_by_key = hub.execution_read(move |r| r.by_key(&key)).await?;
        assert!(stored_by_key.is_none(), "rejected claim must not persist");
        let stored_by_run = hub.execution_read(move |r| r.by_run(&run_id)).await?;
        assert!(stored_by_run.is_none(), "rejected run_id must not persist");
        Ok(())
    }

    #[tokio::test]
    async fn explicit_formal_to_standard_replacement_rejected_without_claim() -> TestResult {
        let (_dir, hub) = open_hub().await?;
        let formal = formal_meta("apr-1", "rev-1", Some(tla_proof()), None)?;
        seed_terminal(
            &hub,
            "prev-formal",
            "issue-explicit",
            Some(&formal),
            Rigour::Formal,
        )
        .await?;

        let explicit_std = scoped_binding(
            "std-explicit",
            "std-explicit",
            "issue-explicit",
            Some("prev-formal"),
            Some(&plain_meta(Rigour::Standard)),
        )?;
        assert_rejected_without_claim(&hub, explicit_std).await?;

        let legacy_std = scoped_binding(
            "std-legacy-explicit",
            "std-legacy-explicit",
            "issue-explicit",
            Some("prev-formal"),
            None,
        )?;
        assert_rejected_without_claim(&hub, legacy_std).await?;
        Ok(())
    }

    #[tokio::test]
    async fn inferred_predecessor_rejects_standard_and_binds_compatible_formal() -> TestResult {
        let (_dir, hub) = open_hub().await?;
        let formal = formal_meta("apr-1", "rev-1", Some(tla_proof()), None)?;
        seed_terminal(
            &hub,
            "prev-formal",
            "issue-inferred",
            Some(&formal),
            Rigour::Formal,
        )
        .await?;

        let inferred_std = scoped_binding(
            "inferred-std",
            "inferred-std",
            "issue-inferred",
            None,
            Some(&plain_meta(Rigour::Standard)),
        )?;
        assert_rejected_without_claim(&hub, inferred_std).await?;

        let inferred_formal = scoped_binding(
            "inferred-formal",
            "inferred-formal",
            "issue-inferred",
            None,
            Some(&formal),
        )?;
        let (bound, fresh) = hub.claim_admission(inferred_formal.clone()).await?;
        assert!(fresh);
        assert_eq!(bound.policy["predecessor_run_id"], json!("prev-formal"));
        assert_eq!(bound.policy["inferred_predecessor"], json!(true));
        assert_eq!(bound.rigour_binding_or_legacy()?, formal);

        let key = bound.claim_key.clone();
        let stored = hub
            .execution_read(move |r| r.by_key(&key))
            .await?
            .ok_or("missing persisted formal claim")?;
        assert_eq!(stored.binding, bound);
        assert_eq!(hub.claim_admission(inferred_formal).await?, (bound, false));
        Ok(())
    }

    #[tokio::test]
    async fn formal_to_formal_enforces_successor_compatibility_and_hub_rigour() -> TestResult {
        let (_dir, hub) = open_hub().await?;
        let prev_meta = formal_meta("apr-1", "rev-1", Some(tla_proof()), None)?;
        seed_terminal(
            &hub,
            "prev-f1",
            "issue-f2f",
            Some(&prev_meta),
            Rigour::Formal,
        )
        .await?;

        let incompatible = [
            (
                "bad-approval",
                formal_meta("apr-2", "rev-1", Some(tla_proof()), None)?,
            ),
            (
                "bad-revision",
                formal_meta("apr-1", "rev-2", Some(tla_proof()), None)?,
            ),
            (
                "bad-proof",
                formal_meta("apr-1", "rev-1", Some(base_script_proof()), None)?,
            ),
            (
                "supersede-no-proof",
                formal_meta("apr-2", "rev-2", None, Some("apr-1"))?,
            ),
            (
                "supersede-no-rev",
                BoundRigourMetadata {
                    design_revision: None,
                    ..formal_meta("apr-2", "rev-2", Some(base_script_proof()), Some("apr-1"))?
                },
            ),
        ];
        for (name, meta) in incompatible {
            let candidate = scoped_binding(name, name, "issue-f2f", Some("prev-f1"), Some(&meta))?;
            assert_rejected_without_claim(&hub, candidate).await?;
        }

        let same = scoped_binding(
            "ok-same",
            "ok-same",
            "issue-f2f",
            Some("prev-f1"),
            Some(&prev_meta),
        )?;
        let (bound_same, fresh) = hub.claim_admission(same).await?;
        assert!(fresh);
        assert_eq!(bound_same.rigour_binding_or_legacy()?, prev_meta);
        hub.create_run(&terminal_run("ok-same", Rigour::Formal)?)
            .await?;

        let superseded_meta =
            formal_meta("apr-2", "rev-2", Some(base_script_proof()), Some("apr-1"))?;
        let superseded = scoped_binding(
            "ok-supersede",
            "ok-supersede",
            "issue-f2f",
            Some("ok-same"),
            Some(&superseded_meta),
        )?;
        let (bound_sup, fresh_sup) = hub.claim_admission(superseded).await?;
        assert!(fresh_sup);
        assert_eq!(bound_sup.rigour_binding_or_legacy()?, superseded_meta);

        seed_terminal(
            &hub,
            "prev-mismatch",
            "issue-hub-mismatch",
            Some(&prev_meta),
            Rigour::Standard,
        )
        .await?;
        let mismatch_next = scoped_binding(
            "mismatch-next",
            "mismatch-next",
            "issue-hub-mismatch",
            Some("prev-mismatch"),
            Some(&prev_meta),
        )?;
        assert_rejected_without_claim(&hub, mismatch_next).await?;
        Ok(())
    }

    async fn assert_retry_after_denial(hub: &HubStore, formal: &BoundRigourMetadata) -> TestResult {
        seed_terminal(
            hub,
            "prev-retry",
            "issue-retry",
            Some(formal),
            Rigour::Formal,
        )
        .await?;
        let initial = scoped_binding(
            "retry-key",
            "retry-run-1",
            "issue-retry",
            None,
            Some(formal),
        )?;
        let (reserved, fresh) = hub.claim_admission(initial).await?;
        assert!(fresh);
        assert_eq!(reserved.policy["predecessor_run_id"], json!("prev-retry"));
        assert_eq!(reserved.policy["inferred_predecessor"], json!(true));
        deny_claim(hub, &reserved, "scope:retry-run-1").await?;

        let altered = formal_meta("apr-2", "rev-2", Some(base_script_proof()), Some("apr-1"))?;
        for bad_retry in [
            scoped_binding(
                "retry-key",
                "retry-run-low",
                "issue-retry",
                None,
                Some(&plain_meta(Rigour::Standard)),
            )?,
            scoped_binding(
                "retry-key",
                "retry-run-alt",
                "issue-retry",
                None,
                Some(&altered),
            )?,
            scoped_binding("retry-key", "retry-run-legacy", "issue-retry", None, None)?,
        ] {
            let err = hub
                .claim_admission(bad_retry)
                .await
                .err()
                .ok_or("expected altered retry rejection")?;
            assert!(matches!(err, StoreError::ConstraintViolation(_)), "{err:?}");
        }
        let after_bad = hub
            .execution_read(|r| r.by_key("retry-key"))
            .await?
            .ok_or("missing reserved retry claim")?;
        assert_eq!(after_bad.binding, reserved);
        assert_eq!(
            after_bad.state.outcomes.get("admission:denied"),
            Some(&json!(true))
        );

        let identical = scoped_binding(
            "retry-key",
            "retry-run-2",
            "issue-retry",
            None,
            Some(formal),
        )?;
        let (retried, retried_fresh) = hub.claim_admission(identical).await?;
        assert!(retried_fresh);
        assert_eq!(retried, reserved);
        let after_ok = hub
            .execution_read(|r| r.by_key("retry-key"))
            .await?
            .ok_or("missing retried claim")?;
        assert_eq!(after_ok.state.outcomes.get("admission:denied"), None);
        Ok(())
    }

    async fn assert_legacy_standard_compatibility(
        hub: &HubStore,
        formal: &BoundRigourMetadata,
    ) -> TestResult {
        seed_terminal(hub, "legacy-ok", "issue-legacy-ok", None, Rigour::Standard).await?;
        let fast_downgrade = scoped_binding(
            "legacy-fast",
            "legacy-fast",
            "issue-legacy-ok",
            Some("legacy-ok"),
            Some(&plain_meta(Rigour::Fast)),
        )?;
        assert_rejected_without_claim(hub, fast_downgrade).await?;

        let legacy_next =
            scoped_binding("legacy-next", "legacy-next", "issue-legacy-ok", None, None)?;
        let (bound_legacy, fresh_legacy) = hub.claim_admission(legacy_next).await?;
        assert!(fresh_legacy);
        assert_eq!(
            bound_legacy.policy["predecessor_run_id"],
            json!("legacy-ok")
        );
        assert_eq!(bound_legacy.policy["inferred_predecessor"], json!(true));
        assert_eq!(
            bound_legacy.rigour_binding_or_legacy()?,
            plain_meta(Rigour::Standard)
        );
        hub.create_run(&terminal_run("legacy-next", Rigour::Standard)?)
            .await?;

        let explicit_std = scoped_binding(
            "legacy-explicit-std",
            "legacy-explicit-std",
            "issue-legacy-ok",
            Some("legacy-next"),
            Some(&plain_meta(Rigour::Standard)),
        )?;
        let (bound_std, fresh_std) = hub.claim_admission(explicit_std).await?;
        assert!(fresh_std);
        assert_eq!(
            bound_std.rigour_binding_or_legacy()?,
            plain_meta(Rigour::Standard)
        );

        seed_terminal(
            hub,
            "legacy-mismatch",
            "issue-legacy-bad",
            None,
            Rigour::Formal,
        )
        .await?;
        let bad_std = scoped_binding(
            "legacy-bad-std",
            "legacy-bad-std",
            "issue-legacy-bad",
            Some("legacy-mismatch"),
            None,
        )?;
        assert_rejected_without_claim(hub, bad_std).await?;
        let bad_formal = scoped_binding(
            "legacy-bad-formal",
            "legacy-bad-formal",
            "issue-legacy-bad",
            Some("legacy-mismatch"),
            Some(formal),
        )?;
        assert_rejected_without_claim(hub, bad_formal).await?;
        Ok(())
    }

    #[tokio::test]
    async fn retry_after_denial_and_legacy_standard_predecessor_compatibility() -> TestResult {
        let (_dir, hub) = open_hub().await?;
        let formal = formal_meta("apr-1", "rev-1", Some(tla_proof()), None)?;
        assert_retry_after_denial(&hub, &formal).await?;
        assert_legacy_standard_compatibility(&hub, &formal).await?;
        Ok(())
    }
}
