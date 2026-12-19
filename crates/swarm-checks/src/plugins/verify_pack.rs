//! `verify`: runs `<base_sha>:.swarm/verify/check`, else every `<base_sha>:.swarm/verify/*.sh`.

use swarm_core::ports::{CheckOutcome, ProjectCheckSpec, ProjectCheckTrigger};
use swarm_git::tree::list_files_at_commit;

use crate::error::CheckError;
use crate::plugins::{missing_on_base, run_base_scripts};
use crate::project_check::{BoxFuture, CheckContext, ProjectCheck, trigger_matches};

const ID: &str = "verify";
const DIR: &str = ".swarm/verify";

/// Verification-pack gate: opt-in via the `verify` flag, or automatic when the base commit
/// ships `.swarm/verify/**`.
#[derive(Debug, Clone, Copy, Default)]
pub struct VerifyPackCheck;

/// Scripts to run from the base listing: `check` alone if present, else the `*.sh` files
/// directly in `.swarm/verify/`, sorted.
fn select_scripts(files: &[String]) -> Vec<String> {
    let check = format!("{DIR}/check");
    if files.contains(&check) {
        return vec![check];
    }
    files
        .iter()
        .filter(|f| {
            f.strip_prefix(DIR)
                .and_then(|r| r.strip_prefix('/'))
                .is_some_and(|name| {
                    !name.contains('/')
                        && std::path::Path::new(name)
                            .extension()
                            .is_some_and(|x| x.eq_ignore_ascii_case("sh"))
                })
        })
        .cloned()
        .collect()
}

impl ProjectCheck for VerifyPackCheck {
    fn id(&self) -> &str {
        ID
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: ID.to_owned(),
            description: "Run the repo's committed .swarm/verify pack".to_owned(),
            trigger: ProjectCheckTrigger::OptInFlag(ID.to_owned()),
        }
    }

    fn is_triggered<'a>(
        &'a self,
        ctx: &'a CheckContext,
    ) -> BoxFuture<'a, Result<bool, CheckError>> {
        Box::pin(async move {
            if trigger_matches(&self.spec().trigger, ctx) {
                return Ok(true);
            }
            let files = list_files_at_commit(&ctx.repo_path, ctx.base_sha.as_str(), DIR).await?;
            Ok(!files.is_empty())
        })
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        Box::pin(async move {
            let files = list_files_at_commit(&ctx.repo_path, ctx.base_sha.as_str(), DIR).await?;
            let scripts = select_scripts(&files);
            if scripts.is_empty() {
                return Ok(missing_on_base(
                    ctx,
                    ID,
                    ".swarm/verify/check or .swarm/verify/*.sh",
                ));
            }
            run_base_scripts(ctx, ID, &scripts).await
        })
    }
}
