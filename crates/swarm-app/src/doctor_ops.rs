//! `doctor` helpers: declared `PATH` reporting and on-demand baseline check execution through
//! the exact same check definition and Hub check cache used at launch.

use std::collections::BTreeSet;
use std::path::Path;

use swarm_checks::{RepoCheckSpec, load_global_config_layer, prepare_repo_check};
use swarm_core::baseline::extract_failure_signature;
use swarm_core::gates::ProofKind;
use swarm_core::ids::RepoId;
use swarm_core::ports::{CheckStatus, Fault};

use crate::dto::DoctorBaselineReport;
use crate::error::AppError;
use crate::service_facade::{AppService, owner_config_path};

impl AppService {
    /// The explicit `PATH` reaching checks and agents under this Hub's owner config.
    pub(crate) fn declared_path(&self) -> String {
        let global = owner_config_path(self.engine.options());
        let extra_path = load_global_config_layer(Some(&global))
            .map(|layer| layer.env.path)
            .unwrap_or_default();
        swarm_sandbox::declared_path(&extra_path)
    }

    /// Runs the repo's baseline full check on `HEAD` through the single check definition,
    /// reusing the Hub's shared check cache and build-job limiter.
    pub(crate) async fn doctor_baseline(
        &self,
        id: &RepoId,
    ) -> Result<DoctorBaselineReport, AppError> {
        let repo = self.repo(id).await?;
        let path = Path::new(&repo.path);
        let head = swarm_git::tree::rev_parse_head(path).await?;
        let opts = self.engine.options();
        let global = owner_config_path(opts);
        let prepared = prepare_repo_check(RepoCheckSpec {
            global_config_path: Some(&global),
            repo_path: path,
            worktree_path: path,
            base_sha: head.clone(),
            head_sha: head,
            verify_sandbox_override: opts.verify_sandbox_override,
            hub_home: Some(&opts.hub_home),
            workspaces_root: Some(opts.workspace_root.path()),
            keep_workspace_paths: &[path],
            opt_in_flags: BTreeSet::new(),
            timeout: opts.check_timeout,
            limiter: Some(self.engine.build_jobs()),
            cache: Some(self.engine.check_cache()),
        })
        .await?;
        let outcome = prepared.runner.run_full_check(&prepared.ctx).await?;
        let (verdict, failure_signature) = match outcome.status {
            CheckStatus::Passed => ("passed", None),
            s if s.fault() == Some(Fault::Environment) => ("cannot_run", None),
            CheckStatus::Failed => (
                "red_on_base",
                Some(extract_failure_signature(
                    &ProofKind::FullCheck,
                    &outcome.summary,
                    outcome.output_excerpt.as_deref(),
                )),
            ),
            _ => ("cannot_run", None),
        };
        Ok(DoctorBaselineReport {
            commit_sha: outcome.commit_sha,
            code_tree_oid: outcome.code_tree_oid,
            status: outcome.status,
            verdict: verdict.to_owned(),
            summary: outcome.summary,
            output: outcome.output_excerpt,
            duration_ms: outcome.duration_ms,
            env_keys: outcome.env_keys,
            failure_signature,
        })
    }
}
