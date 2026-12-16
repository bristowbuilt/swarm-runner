//! Two final checks fail at once: the first `@coordinator` exception appends a fix ticket
//! (the run goes back to `Running`), so the second is dropped as stale instead of acting on
//! a state that no longer exists.

use std::sync::Arc;

use swarm_checks::{BoxFuture, CheckContext, CheckError, ProjectCheck, ProjectCheckRegistry};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId};

use crate::common::{Harness, Res, Script, WAIT, spec};

/// Fails until `src/fix.txt` exists.
struct NeedsFix(&'static str);

impl ProjectCheck for NeedsFix {
    fn id(&self) -> &str {
        self.0
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: self.0.to_owned(),
            description: "needs src/fix.txt".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        let fixed = ctx.worktree_path.join("src/fix.txt").exists();
        let status = if fixed {
            CheckStatus::Passed
        } else {
            CheckStatus::Failed
        };
        let kind = ProofKind::ProjectCheck(self.0.to_owned());
        let outcome = ctx.outcome(kind, status, self.0.to_owned(), None, 0);
        Box::pin(async move { Ok(outcome) })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_final_check_failures_wake_coordinator_once() -> Res<()> {
    let mut checks = ProjectCheckRegistry::new();
    checks.register(Arc::new(NeedsFix("gate-a")))?;
    checks.register(Arc::new(NeedsFix("gate-b")))?;
    let script = Script {
        final_fix: Some("fix"),
        ..Script::default()
    };
    let h = Harness::with_checks(true, script, checks).await?;
    let launch = spec(&h.repo_entry.id, "stale", "tickets: t1", Rigour::Fast, None);
    let run = h.engine.launch_run(launch).await?;
    assert_eq!(
        h.engine.wait_for_run(&run, WAIT).await?,
        RunState::Completed
    );

    let snap = h.engine.snapshot(&run).await?;
    for id in ["gate-a", "gate-b"] {
        let kind = ProofKind::ProjectCheck(id.to_owned());
        let runs: Vec<bool> = snap
            .proofs
            .iter()
            .filter(|p| p.kind == kind)
            .map(|p| p.passed)
            .collect();
        assert_eq!(runs, vec![false, true], "{id} failed once, then passed");
    }
    let exceptions = h
        .requests_of(RoleId::Coordinator)
        .into_iter()
        .filter(|r| r.prompt.contains("final_check_failed"))
        .count();
    assert_eq!(
        exceptions, 1,
        "the stale second failure never woke @coordinator"
    );
    let fix = snap.tickets.iter().find(|t| t.id.as_str() == "fix");
    assert!(fix.is_some(), "the first exception appended the fix ticket");
    Ok(())
}
