use super::*;

#[tokio::test]
async fn passed_with_confirmed_followup_blocks_delivery() -> Result {
    use swarm_core::council::{FindingSeverity, JudgeFindingInput};
    let dir = tempfile::tempdir()?;
    let (m, r, store, mut s) = setup_policy(dir.path(), json!({"issue_requirements":{}})).await?;
    s.state = RunState::Completed;
    s.proofs.push(proof(&s)?);
    pass_council(
        &mut s,
        vec![JudgeFindingInput {
            severity: FindingSeverity::P1,
            file_path: "lib.rs".into(),
            summary: "SECRET".into(),
        }],
    )?;
    store.save_snapshot(&s).await?;
    let mut view = m.execution_snapshot_v1(&r).await?;
    let receipt = view.receipt.as_mut().ok_or("receipt")?;
    assert!(!receipt.approved);
    assert_eq!(receipt.verdicts[0].status, "unapproved");
    assert_eq!(receipt.unresolved_blockers, ["P1:1"]);
    assert_eq!(
        receipt.issue_evidence,
        Vec::<crate::execution::IssueEvidence>::new()
    );
    assert!(to_value(&*receipt)?.get("issue_evidence").is_none());
    receipt.landed = true;
    let head = s.run_root_head.as_ref().ok_or("head")?;
    assert!(!view.verified_delivery(&r.context.base_sha, head));
    let receipt = view.receipt.as_mut().ok_or("receipt")?;
    receipt.approved = true;
    receipt.verdicts[0].status = "approved".into();
    assert!(!view.verified_delivery(&r.context.base_sha, head));
    Ok(())
}

/// A clean round on the very code an earlier review faulted is a second opinion, not a fix.
#[tokio::test]
async fn a_defect_of_an_earlier_round_blocks_a_receipt_with_a_clean_council() -> Result {
    let dir = tempfile::tempdir()?;
    let (m, r, store, mut s) = setup_policy(dir.path(), json!({"issue_requirements":{}})).await?;
    s.state = RunState::Completed;
    s.proofs.push(proof(&s)?);
    pass_council(&mut s, vec![])?;
    s.unresolved_defects = vec![serde_json::from_value(json!({
        "origin_run_id":"prior","round_id":"council-2","finding_id":4,"severity":"P0",
        "file_path":"lib.rs","summary":"SECRET","code_tree_oid":s.code_tree_oid
    }))?];
    store.save_snapshot(&s).await?;
    let mut view = m.execution_snapshot_v1(&r).await?;
    assert!(!to_value(&view)?.to_string().contains("SECRET"));
    let receipt = view.receipt.as_mut().ok_or("receipt")?;
    assert!(!receipt.approved);
    assert_eq!(receipt.unresolved_blockers, ["P0:council-2:4"]);
    receipt.landed = true;
    let head = s.run_root_head.as_ref().ok_or("head")?;
    assert!(!view.verified_delivery(&r.context.base_sha, head));
    Ok(())
}
