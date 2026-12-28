//! Check-context setup for a worktree: the check sandbox plus isolated per-worktree build
//! caches (`<worktree>.target` for Cargo, `<worktree>.swift-build` for `SwiftPM`).

use std::path::{Path, PathBuf};

use swarm_checks::{
    CheckContext, CheckContextSpec, CheckSandboxSpec, build_check_context, build_check_sandbox,
};
use swarm_core::ids::CommitSha;
use swarm_core::types::SandboxPolicy;

use crate::context::RunCtx;
use crate::error::EngineError;

impl RunCtx {
    /// The sandbox every check subprocess runs under (built by the single shared definition).
    fn check_sandbox(&self, worktree: &Path, extra: &[PathBuf]) -> SandboxPolicy {
        let mode = self
            .snap()
            .verify_sandbox_override
            .or(self.shared.opts.verify_sandbox_override)
            .unwrap_or(self.config.verify_sandbox_mode);
        let layout = &self.shared.opts.workspace_root;
        let keep = [
            layout.run_dir(&self.repo_id, &self.run_id),
            layout.blind_export_dir(&self.repo_id, &self.run_id),
        ];
        let keep_refs: Vec<&Path> = keep.iter().map(PathBuf::as_path).collect();
        let mut caches = self.config.extra_writable_caches.clone();
        caches.extend(extra.iter().map(|d| d.to_string_lossy().into_owned()));
        build_check_sandbox(&CheckSandboxSpec {
            worktree_path: worktree,
            mode,
            extra_writable_caches: &caches,
            hub_home: Some(&self.shared.opts.hub_home),
            workspaces_root: Some(layout.path()),
            keep_workspace_paths: &keep_refs,
        })
    }

    /// A check context for `commit` at `worktree`, pointing Cargo at `worktree`'s isolated target
    /// dir when the run uses Cargo and `CARGO_TARGET_DIR` is not already configured.
    pub(crate) async fn check_ctx(
        &self,
        worktree: &Path,
        commit: &CommitSha,
    ) -> Result<CheckContext, EngineError> {
        let uses_cargo = self.checks.jigs().jigs().iter().any(|j| j.id == "rust")
            || worktree.join("Cargo.toml").exists();
        let target_dir = if uses_cargo {
            Some(self.workspaces.prepare_check_target_dir(worktree).await?)
        } else {
            None
        };
        let swift_dir = if self.uses_swift(worktree) {
            Some(
                self.workspaces
                    .prepare_check_swift_scratch_dir(worktree)
                    .await?,
            )
        } else {
            None
        };
        let extra: Vec<PathBuf> = target_dir.iter().chain(swift_dir.iter()).cloned().collect();
        let snapshot = self.snap();
        let mut ctx = build_check_context(CheckContextSpec {
            repo_path: self.repo_path().to_path_buf(),
            worktree_path: worktree.to_path_buf(),
            base_sha: self.base_sha.clone(),
            head_sha: commit.clone(),
            rigour: snapshot.rigour,
            effective_config: self.config.clone(),
            opt_in_flags: self.opt_in_flags.clone(),
            sandbox: self.check_sandbox(worktree, &extra),
            timeout: self.shared.opts.check_timeout,
        })
        .await?;
        if let Some(dir) = target_dir {
            ctx.env
                .entry("CARGO_TARGET_DIR".to_owned())
                .or_insert_with(|| dir.to_string_lossy().into_owned());
        }
        if let Some(dir) = swift_dir {
            ctx.env
                .entry("SWARM_SWIFT_SCRATCH_DIR".to_owned())
                .or_insert_with(|| dir.to_string_lossy().into_owned());
        }
        Ok(ctx.with_formal_proof(snapshot.formal_proof))
    }

    fn uses_swift(&self, worktree: &Path) -> bool {
        self.checks.jigs().jigs().iter().any(|j| j.id == "swift")
            || worktree.join("Package.swift").exists()
            || worktree.join("ios/Package.swift").exists()
    }
}
