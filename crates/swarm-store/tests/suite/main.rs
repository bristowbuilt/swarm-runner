//! Integration tests for `swarm-store`.

mod admission;
mod common;
mod concurrency;
mod corrupt;
mod hub;
mod migrations;
mod run_ops;
mod snapshot;

use swarm_core::types::Rigour;
use swarm_store::StoreError;

#[tokio::test]
async fn explicit_formal_to_standard_replacement_rejected_without_claim() -> common::TestResult {
    let (_dir, hub) = admission::open_hub().await?;
    let formal = admission::formal_meta("apr-1", "rev-1", Some(admission::tla_proof()), None)?;
    admission::seed_terminal(
        &hub,
        "prev-formal",
        "issue-explicit",
        Some(&formal),
        Rigour::Formal,
    )
    .await?;

    let explicit_std = admission::scoped_binding(
        "std-explicit",
        "std-explicit",
        "issue-explicit",
        Some("prev-formal"),
        Some(&admission::plain_meta(Rigour::Standard)),
    )?;
    let err = hub
        .claim_admission(explicit_std)
        .await
        .err()
        .ok_or("expected claim_admission rejection")?;
    assert!(
        matches!(err, StoreError::ConstraintViolation(_)),
        "expected ConstraintViolation, got {err:?}"
    );
    let stored_by_key = hub.execution_read(|r| r.by_key("std-explicit")).await?;
    assert!(stored_by_key.is_none(), "rejected claim must not persist");

    let legacy_std = admission::scoped_binding(
        "std-legacy-explicit",
        "std-legacy-explicit",
        "issue-explicit",
        Some("prev-formal"),
        None,
    )?;
    admission::assert_rejected_without_claim(&hub, legacy_std).await
}
