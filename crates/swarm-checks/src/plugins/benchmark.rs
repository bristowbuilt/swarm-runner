//! `benchmark`: runs `<base_sha>:.swarm/bench/check <worktree>`.

use swarm_core::paths::matches_owned_path;
use swarm_core::ports::{CheckOutcome, ProjectCheckSpec, ProjectCheckTrigger};

use crate::error::CheckError;
use crate::plugins::run_base_scripts;
use crate::project_check::{BoxFuture, CheckContext, ProjectCheck, trigger_matches};

const ID: &str = "benchmark";
const SCRIPT: &str = ".swarm/bench/check";

/// Opt-in (`benchmark` flag) benchmark gate, also triggered when the run touches
/// `.swarm/bench/**`. Cached per commit, since bench artifacts are outside `code_tree_oid`.
#[derive(Debug, Clone, Copy, Default)]
pub struct BenchmarkCheck;

impl ProjectCheck for BenchmarkCheck {
    fn id(&self) -> &str {
        ID
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: ID.to_owned(),
            description: "Run the repo's committed .swarm/bench/check benchmark gate".to_owned(),
            trigger: ProjectCheckTrigger::OptInFlag(ID.to_owned()),
        }
    }

    fn is_triggered<'a>(
        &'a self,
        ctx: &'a CheckContext,
    ) -> BoxFuture<'a, Result<bool, CheckError>> {
        let hit = trigger_matches(&self.spec().trigger, ctx)
            || ctx
                .changed_files
                .iter()
                .any(|f| matches_owned_path(f, ".swarm/bench/**"));
        Box::pin(async move { Ok(hit) })
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        Box::pin(async move { run_base_scripts(ctx, ID, &[SCRIPT.to_owned()]).await })
    }

    fn cache_by_code_tree(&self) -> bool {
        false
    }
}
