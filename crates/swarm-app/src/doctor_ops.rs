//! `doctor` helpers: declared `PATH` reporting and on-demand baseline check execution through
//! the exact same check definition and Hub check cache used at launch.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Stdio;

use swarm_checks::{
    JigRegistry, RepoCheckSpec, load_effective_config_at_base, load_global_config_layer,
    prepare_repo_check,
};
use swarm_core::baseline::extract_failure_signature;
use swarm_core::gates::ProofKind;
use swarm_core::ids::RepoId;
use swarm_core::ports::{CheckStatus, Fault};
use swarm_sandbox::ResolvedSandboxBackend;

use crate::dto::{DoctorBaselineReport, DoctorResponse};
use crate::error::AppError;
use crate::service_facade::{AppService, owner_config_path};

impl AppService {
    /// git, agent CLI and sandbox health, declared `PATH`, plus the jigs and optional baseline
    /// check `repo_id` would run with.
    pub async fn doctor(
        &self,
        repo_id: Option<&RepoId>,
        run_baseline: bool,
    ) -> Result<DoctorResponse, AppError> {
        if run_baseline && repo_id.is_none() {
            return Err(AppError::InvalidInput(
                "doctor --baseline requires --repo".to_owned(),
            ));
        }
        let report = self.engine.doctor().await?;
        let repo_jigs = match repo_id {
            Some(id) => Some(self.repo_jigs(id).await?),
            None => None,
        };
        let baseline = match (repo_id, run_baseline) {
            (Some(id), true) => Some(Box::new(self.doctor_baseline(id).await?)),
            _ => None,
        };
        let sandbox_backend = match swarm_sandbox::detect_backend() {
            ResolvedSandboxBackend::MacOsSeatbelt => "macos_seatbelt",
            ResolvedSandboxBackend::LinuxBubblewrap => "linux_bubblewrap",
            ResolvedSandboxBackend::Off => "off",
        };
        Ok(DoctorResponse {
            git_version: report.git_version,
            git_ok: report.git_ok,
            providers: report.providers.into_iter().map(Into::into).collect(),
            hub_home: report.hub_home.to_string_lossy().into_owned(),
            live_runs: report.live_runs,
            sandbox_backend: sandbox_backend.to_owned(),
            declared_path: self.declared_path(),
            repo_jigs,
            baseline,
        })
    }

    async fn repo_jigs(&self, id: &RepoId) -> Result<Vec<String>, AppError> {
        let repo = self.repo(id).await?;
        let path = Path::new(&repo.path);
        let head = swarm_git::tree::rev_parse_head(path).await?;
        let global = owner_config_path(self.engine.options());
        let config = load_effective_config_at_base(Some(&global), path, &head).await?;
        let jigs = JigRegistry::load_at_base(path, &head, &config.jigs).await?;
        Ok(jigs.jigs().iter().map(|j| j.id.clone()).collect())
    }

    /// The explicit `PATH` reaching checks and agents under this Hub's owner config.
    pub(crate) fn declared_path(&self) -> String {
        let global = owner_config_path(self.engine.options());
        let extra_path = load_global_config_layer(Some(&global))
            .map(|layer| layer.env.path)
            .unwrap_or_default();
        swarm_sandbox::declared_path(&extra_path)
    }

    /// Runs the repo's baseline full check on committed `HEAD` in a clean detached worktree
    /// through the single check definition, reusing the Hub's shared check cache and build-job
    /// limiter without ever reading or mutating a dirty live working tree.
    pub(crate) async fn doctor_baseline(
        &self,
        id: &RepoId,
    ) -> Result<DoctorBaselineReport, AppError> {
        let repo = self.repo(id).await?;
        let path = Path::new(&repo.path);
        let head = swarm_git::tree::rev_parse_head(path).await?;
        let dir = swarm_sandbox::platform::create_private_dir(
            &std::env::temp_dir(),
            "swarm-doctor-baseline-wt",
        )?;
        let add = swarm_sandbox::platform::command_with_path("git")
            .current_dir(path)
            .args(["worktree", "add", "--detach"])
            .arg(&dir)
            .arg(head.as_str())
            .stdin(Stdio::null())
            .output()
            .await?;
        if !add.status.success() {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(AppError::Preflight(format!(
                "git worktree add failed for {head}: {}",
                String::from_utf8_lossy(&add.stderr).trim()
            )));
        }
        let wt = tokio::fs::canonicalize(&dir)
            .await
            .unwrap_or_else(|_| dir.clone());
        let _ = swarm_git::cache::warm_worktree_caches(path, &wt).await;
        let opts = self.engine.options();
        let global = owner_config_path(opts);
        let run_result = async {
            let prepared = prepare_repo_check(RepoCheckSpec {
                global_config_path: Some(&global),
                repo_path: path,
                worktree_path: &wt,
                base_sha: head.clone(),
                head_sha: head,
                verify_sandbox_override: opts.verify_sandbox_override,
                hub_home: Some(&opts.hub_home),
                workspaces_root: Some(opts.workspace_root.path()),
                keep_workspace_paths: &[wt.as_path()],
                opt_in_flags: BTreeSet::new(),
                timeout: opts.check_timeout,
                limiter: Some(self.engine.build_jobs()),
                cache: Some(self.engine.check_cache()),
            })
            .await?;
            Ok::<_, AppError>(prepared.runner.run_full_check(&prepared.ctx).await?)
        }
        .await;
        let _ = swarm_sandbox::platform::command_with_path("git")
            .current_dir(path)
            .args(["worktree", "remove", "--force"])
            .arg(&wt)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        let _ = tokio::fs::remove_dir_all(&dir).await;
        let outcome = run_result?;
        let (verdict, failure_signature) = match outcome.status {
            CheckStatus::Passed => ("passed", None),
            s if s.fault() == Some(Fault::Environment) => ("cannot_run", None),
            CheckStatus::Failed => (
                "red_on_base",
                Some(outcome.failure_signature.clone().unwrap_or_else(|| {
                    extract_failure_signature(
                        &ProofKind::FullCheck,
                        &outcome.summary,
                        outcome.output_excerpt.as_deref(),
                    )
                })),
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
