//! Integration tests for `swarm-store`.

mod admission;
mod approved_design;
mod common;
mod concurrency;
mod corrupt;
mod hub;
mod migrations;
mod run_ops;
mod snapshot;

use swarm_core::types::Rigour;

#[tokio::test]
async fn explicit_formal_to_standard_replacement_rejected_without_claim() -> common::TestResult {
    let (_dir, hub) = admission::open_hub().await?;
    let formal = admission::formal_meta("apr-1", "rev-1", Some(admission::tla_proof()), None)?;
    let prev = admission::seed_terminal(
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
    admission::assert_rejected_without_claim(&hub, explicit_std).await?;

    let legacy_std = admission::scoped_binding(
        "std-legacy-explicit",
        "std-legacy-explicit",
        "issue-explicit",
        Some("prev-formal"),
        None,
    )?;
    admission::assert_rejected_without_claim(&hub, legacy_std).await?;

    let stored_prev = hub
        .execution_read(|r| r.by_key("prev-formal"))
        .await?
        .ok_or("predecessor claim missing after rejected replacements")?;
    assert_eq!(stored_prev.binding, prev);
    assert_eq!(stored_prev.binding.rigour_binding_or_legacy()?, formal);
    Ok(())
}
