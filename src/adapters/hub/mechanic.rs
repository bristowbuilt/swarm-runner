use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use uuid::Uuid;

use crate::adapters::config::load_or_detect_project_config;
use crate::adapters::drivers::{ActivityEvent, TurnExecutor, TurnRequest};
use crate::adapters::git;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::{HubError, HubEvent};
use crate::adapters::jigs::{
    CheckStatus, CheckSuiteReport, OwnershipFence, run_check_suite_with_fence,
};
use crate::adapters::packs_loader::PacksLoader;
use crate::adapters::providers::resolve_effective_models_config;
use crate::core::error::CoreError;
use crate::core::mechanic::{
    MAX_MECHANIC_FILES, MechanicRun, MechanicStatus, compose_mechanic_prompt,
    validate_mechanic_request, validate_mechanic_scope,
};
use crate::core::types::{MemberName, RoleId};

struct WorktreeCleanup {
    repo_root: PathBuf,
    worktree_dir: PathBuf,
    branch_name: String,
}

struct MechanicMergeCtx<'a> {
    repo_id: &'a str,
    repo_path: &'a Path,
    wt_dir: &'a Path,
    mech_root: &'a Path,
    branch_name: &'a str,
    base_sha: &'a str,
    allowed_paths: &'a [String],
    run_jigs: bool,
    config: &'a crate::adapters::config::ProjectConfig,
    packs: &'a PacksLoader,
    member: &'a MemberName,
    model_cfg: &'a crate::core::providers::RoleModelTarget,
    system_prompt: &'a str,
}

impl Drop for WorktreeCleanup {
    fn drop(&mut self) {
        let _ = git::remove_worktree(&self.repo_root, &self.worktree_dir);
        let _ = git::delete_branch(&self.repo_root, &self.branch_name);
        if let Some(parent) = self.worktree_dir.parent() {
            let _ = fs::remove_dir_all(parent);
        }
    }
}

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Runs an isolated single-worker Mechanic tweak in a temporary git worktree, verifies it
    /// with `run_check` (allowing 1 automatic fix retry on check failure), and auto-merges cleanly
    /// if passing — leaving the main repo untouched on any failure or scope overrun.
    pub async fn dispatch_mechanic(
        self: &Arc<Self>,
        repo_id: &str,
        title: &str,
        instructions: &str,
        allowed_paths: &[String],
        run_jigs: bool,
    ) -> Result<MechanicRun, HubError> {
        validate_mechanic_request(title, instructions, allowed_paths)?;
        let (repo, store) = self.open_store(repo_id)?;
        // A running swarm's workers edit and commit in this same checkout (the default
        // `inherit` workspace), so a merge now could race their git commands and would land
        // unrelated changes inside the swarm's diff.
        if self.has_active_swarm(repo_id) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "A swarm is running on '{}' and may be editing the same files, so the Mechanic can't safely change them right now. \
                 Wait for the swarm to finish (or stop it), then ask again, or steer the swarm to include this tweak.",
                repo.name
            ))));
        }
        let repo_path = PathBuf::from(&repo.path);
        if !git::is_git_repo(&repo_path) {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "mechanic requires a git repository to isolate changes in a worktree".to_owned(),
            )));
        }

        let base_sha = git::head_sha(&repo_path)
            .map_err(|e| HubError::InvalidPath(format!("failed to read HEAD SHA: {e}")))?;
        let mech_id = format!("mech-{}", &Uuid::new_v4().to_string()[..8]);
        let branch_name = format!("mechanic/{mech_id}");
        let mech_root = repo_path.join(".swarm/mechanics").join(&mech_id);
        let wt_dir = mech_root.join("worktree");

        let run = new_running_mechanic_record(&mech_id, title, instructions, &base_sha);
        store.upsert_mechanic_run(&run)?;

        let _cleanup =
            match prepare_mechanic_worktree(&repo_path, &mech_root, &wt_dir, &branch_name) {
                Ok(cleanup) => cleanup,
                Err(err) => {
                    return self.finalize_mechanic_run(
                        repo_id,
                        run,
                        MechanicStatus::Failed,
                        Some(err),
                    );
                }
            };

        let config = load_or_detect_project_config(&repo_path)?;
        let packs = PacksLoader::default_from_env_or_cwd();
        let persona = packs.load_role_persona(&repo_path, RoleId::Mechanic);
        let jig_hints = packs.load_jig_hints(&repo_path, &config.project.jigs);
        let advisor_md = self.read_repo_memory(repo_id).unwrap_or_default();
        let system_prompt = compose_mechanic_prompt(
            &repo.name,
            title,
            instructions,
            allowed_paths,
            &advisor_md,
            &persona,
            &jig_hints,
        );
        let (models, _) = resolve_effective_models_config(Some(&repo_path), &self.hub_home).await?;
        let model_cfg = models.resolve(RoleId::Mechanic);
        let member =
            MemberName::parse_any("mechanic").unwrap_or_else(|_| MemberName::coordinator());

        let outcome = self
            .run_mechanic_turn(
                repo_id,
                &member,
                &model_cfg,
                &wt_dir,
                &mech_root,
                &system_prompt,
                instructions,
                None,
            )
            .await;

        let (turn_text, session_id) = match outcome {
            Ok(pair) => pair,
            Err(err) => {
                return self.finalize_mechanic_run(repo_id, run, MechanicStatus::Failed, Some(err));
            }
        };

        self.verify_and_merge_mechanic(
            &MechanicMergeCtx {
                repo_id,
                repo_path: &repo_path,
                wt_dir: &wt_dir,
                mech_root: &mech_root,
                branch_name: &branch_name,
                base_sha: &base_sha,
                allowed_paths,
                run_jigs,
                config: &config,
                packs: &packs,
                member: &member,
                model_cfg: &model_cfg,
                system_prompt: &system_prompt,
            },
            run,
            turn_text,
            session_id,
        )
        .await
    }

    async fn verify_and_merge_mechanic(
        self: &Arc<Self>,
        ctx: &MechanicMergeCtx<'_>,
        mut run: MechanicRun,
        mut turn_text: String,
        session_id: Option<String>,
    ) -> Result<MechanicRun, HubError> {
        let read_changed = || -> Vec<String> {
            git::changed_files_since(ctx.wt_dir, ctx.base_sha)
                .unwrap_or_default()
                .into_iter()
                .filter(|p| p != ".swarm" && !p.starts_with(".swarm/"))
                .collect()
        };
        let mut changed = read_changed();
        if changed.is_empty() {
            run.summary = if turn_text.trim().is_empty() {
                "Mechanic made no file changes.".to_owned()
            } else {
                turn_text.trim().to_owned()
            };
            return self.finalize_mechanic_run(ctx.repo_id, run, MechanicStatus::NoChanges, None);
        }

        if let Err(scope_err) =
            validate_mechanic_scope(&changed, ctx.allowed_paths, MAX_MECHANIC_FILES)
        {
            run.files_changed = changed;
            return self.finalize_mechanic_run(
                ctx.repo_id,
                run,
                MechanicStatus::ScopeExceeded,
                Some(scope_err.to_string()),
            );
        }

        let run_checks_now = || {
            run_check_suite_with_fence(
                ctx.wt_dir,
                ctx.config,
                ctx.packs,
                Some(ctx.base_sha),
                &[],
                ctx.run_jigs,
                OwnershipFence {
                    owned_paths: ctx.allowed_paths,
                    base_sha: Some(ctx.base_sha),
                },
            )
        };
        let mut report = run_checks_now();

        if report.status == CheckStatus::CodeFailure {
            let fix_prompt = format!(
                "Verification (`run_check`) failed in your worktree. Fix the issues below and keep edits minimal:\n\n{}",
                summarize_check_failures(&report)
            );
            if let Ok((retry_text, _)) = self
                .run_mechanic_turn(
                    ctx.repo_id,
                    ctx.member,
                    ctx.model_cfg,
                    ctx.wt_dir,
                    ctx.mech_root,
                    ctx.system_prompt,
                    &fix_prompt,
                    session_id,
                )
                .await
            {
                if !retry_text.trim().is_empty() {
                    turn_text = retry_text;
                }
                changed = read_changed();
                if let Err(scope_err) =
                    validate_mechanic_scope(&changed, ctx.allowed_paths, MAX_MECHANIC_FILES)
                {
                    run.files_changed = changed;
                    return self.finalize_mechanic_run(
                        ctx.repo_id,
                        run,
                        MechanicStatus::ScopeExceeded,
                        Some(scope_err.to_string()),
                    );
                }
                report = run_checks_now();
            }
        }

        self.commit_and_merge_mechanic(ctx, run, changed, &report, &turn_text)
    }

    fn commit_and_merge_mechanic(
        &self,
        ctx: &MechanicMergeCtx<'_>,
        mut run: MechanicRun,
        changed: Vec<String>,
        report: &CheckSuiteReport,
        turn_text: &str,
    ) -> Result<MechanicRun, HubError> {
        run.files_changed = changed;
        if report.status != CheckStatus::Pass {
            let err_summary = summarize_check_failures(report);
            return self.finalize_mechanic_run(
                ctx.repo_id,
                run,
                MechanicStatus::CheckFailed,
                Some(err_summary),
            );
        }

        run.check_passed = true;
        let commit_msg = format!("mechanic({}): {}", run.id, run.title);
        if let Err(err) = git::commit_all(ctx.wt_dir, &commit_msg) {
            return self.finalize_mechanic_run(
                ctx.repo_id,
                run,
                MechanicStatus::Failed,
                Some(format!("failed to commit worktree changes: {err}")),
            );
        }

        if self.has_active_swarm(ctx.repo_id) {
            return self.finalize_mechanic_run(
                ctx.repo_id,
                run,
                MechanicStatus::MergeConflict,
                Some("The tweak passed its checks, but a swarm started on this project while it ran, so nothing was merged. Ask again once the swarm has finished.".to_owned()),
            );
        }
        let dirty = match git::working_tree_changed_files(ctx.repo_path) {
            Ok(files) => files,
            Err(err) => {
                return self.finalize_mechanic_run(
                    ctx.repo_id,
                    run,
                    MechanicStatus::MergeConflict,
                    Some(format!(
                        "The tweak passed its checks, but git could not list your unsaved edits, so nothing was merged. Ask again. Git said: {err}"
                    )),
                );
            }
        };
        let overlap: Vec<&str> = run
            .files_changed
            .iter()
            .filter(|f| dirty.contains(f))
            .map(String::as_str)
            .collect();
        if !overlap.is_empty() {
            let msg = format!(
                "The tweak passed its checks, but you have unsaved edits to {} that this tweak also changes. \
                 Nothing was merged and your edits are untouched. Commit or discard those edits, then ask again.",
                overlap.join(", ")
            );
            return self.finalize_mechanic_run(
                ctx.repo_id,
                run,
                MechanicStatus::MergeConflict,
                Some(msg),
            );
        }

        let merged_sha = match git::merge_branch(ctx.repo_path, ctx.branch_name, &commit_msg) {
            Ok(sha) => sha,
            Err(err) => {
                return self.finalize_mechanic_run(
                    ctx.repo_id,
                    run,
                    MechanicStatus::MergeConflict,
                    Some(format!(
                        "The tweak passed its checks but could not be merged into your project, so nothing was changed and your files are as you left them. Git said: {err}"
                    )),
                );
            }
        };

        let (added, removed) =
            git::diff_numstat_between(ctx.repo_path, ctx.base_sha, &merged_sha).unwrap_or((0, 0));
        run.merged_sha = Some(merged_sha);
        run.added_lines = added;
        run.removed_lines = removed;
        run.summary = if turn_text.trim().is_empty() {
            format!(
                "Applied '{}' across {} file(s) (+{added} / -{removed}); checks passed and merged cleanly.",
                run.title,
                run.files_changed.len()
            )
        } else {
            turn_text.trim().to_owned()
        };

        self.finalize_mechanic_run(ctx.repo_id, run, MechanicStatus::Merged, None)
    }

    /// Cleanly reverts a previously merged Mechanic run via `git revert`.
    pub fn revert_mechanic(
        &self,
        repo_id: &str,
        mechanic_id: &str,
    ) -> Result<MechanicRun, HubError> {
        let (repo, store) = self.open_store(repo_id)?;
        let mut run = store.get_mechanic_run(mechanic_id)?;
        if run.status == MechanicStatus::Reverted {
            return Ok(run);
        }
        let Some(merged_sha) = run.merged_sha.clone() else {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "mechanic run '{mechanic_id}' was not merged and cannot be reverted"
            ))));
        };
        let repo_path = PathBuf::from(&repo.path);
        let revert_sha = git::revert_commit(&repo_path, &merged_sha)
            .map_err(|e| HubError::InvalidPath(format!("git revert failed: {e}")))?;
        run.status = MechanicStatus::Reverted;
        run.revert_sha = Some(revert_sha);
        run.finished_at_utc = Some(Utc::now().to_rfc3339());
        store.upsert_mechanic_run(&run)?;
        let msg = store.append_message(
            "system",
            &format!("Reverted Mechanic tweak **{}** (`{}`).", run.title, run.id),
            None,
            None,
        )?;
        self.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: msg,
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(run)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "forwards driver target, isolated worktree paths, prompts, and optional retry session"
    )]
    async fn run_mechanic_turn(
        self: &Arc<Self>,
        repo_id: &str,
        member: &MemberName,
        model_cfg: &crate::core::providers::RoleModelTarget,
        wt_dir: &Path,
        mech_root: &Path,
        system_prompt: &str,
        user_message: &str,
        resume_session_id: Option<String>,
    ) -> Result<(String, Option<String>), String> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ActivityEvent>();
        let hub = Arc::clone(self);
        let rid = repo_id.to_owned();
        let fwd = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if ev.kind != "text_delta" {
                    hub.emit(HubEvent::AdvisorActivity {
                        repo_id: rid.clone(),
                        kind: "mechanic".to_owned(),
                        summary: format!("Mechanic: {}", ev.summary),
                    });
                }
            }
        });
        let req = TurnRequest {
            member: member.clone(),
            role: RoleId::Mechanic,
            driver: model_cfg.driver.clone(),
            model: model_cfg.model.clone(),
            acp_command: model_cfg.command.clone(),
            billing: model_cfg.billing,
            cwd: wt_dir.to_path_buf(),
            run_dir: mech_root.to_path_buf(),
            system_prompt: system_prompt.to_owned(),
            user_message: user_message.to_owned(),
            attachments: Vec::new(),
            mcp_url: String::new(),
            mcp_token: String::new(),
            resume_session_id,
            fork_session: false,
            read_only: false,
            keep_warm: false,
            reasoning_effort: Some(model_cfg.reasoning_effort.unwrap_or_else(|| {
                crate::core::reasoning::default_reasoning_effort_for_role(RoleId::Mechanic)
            })),
            activity_tx: Some(tx),
        };
        let res = self.executor.execute_turn(req).await;
        fwd.abort();
        res.map(|o| (o.final_text, o.session_id))
            .map_err(|e| e.to_string())
    }

    fn finalize_mechanic_run(
        &self,
        repo_id: &str,
        mut run: MechanicRun,
        status: MechanicStatus,
        error: Option<String>,
    ) -> Result<MechanicRun, HubError> {
        run.status = status;
        run.error = error;
        run.finished_at_utc = Some(Utc::now().to_rfc3339());
        let (_, store) = self.open_store(repo_id)?;
        store.upsert_mechanic_run(&run)?;
        let content = match status {
            MechanicStatus::Merged => format!("Mechanic applied: {}", run.title),
            MechanicStatus::NoChanges => format!("Mechanic made no edits for: {}", run.title),
            _ => format!(
                "Mechanic did not merge ({}): {}",
                status.as_str(),
                run.error.as_deref().unwrap_or(&run.title)
            ),
        };
        let msg = store.append_message("advisor", &content, Some("mechanic"), Some(&run.id))?;
        self.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: msg,
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(run)
    }
}

fn prepare_mechanic_worktree(
    repo_path: &Path,
    mech_root: &Path,
    wt_dir: &Path,
    branch_name: &str,
) -> Result<WorktreeCleanup, String> {
    fs::create_dir_all(mech_root)
        .map_err(|err| format!("failed to create mechanic directory: {err}"))?;
    if let Err(err) = git::create_worktree(repo_path, wt_dir, branch_name) {
        let _ = fs::remove_dir_all(mech_root);
        return Err(format!("failed to create mechanic worktree: {err}"));
    }
    Ok(WorktreeCleanup {
        repo_root: repo_path.to_path_buf(),
        worktree_dir: wt_dir.to_path_buf(),
        branch_name: branch_name.to_owned(),
    })
}

fn new_running_mechanic_record(
    id: &str,
    title: &str,
    instructions: &str,
    base_sha: &str,
) -> MechanicRun {
    MechanicRun {
        id: id.to_owned(),
        title: title.trim().to_owned(),
        instructions: instructions.trim().to_owned(),
        status: MechanicStatus::Running,
        base_sha: base_sha.to_owned(),
        merged_sha: None,
        revert_sha: None,
        files_changed: Vec::new(),
        added_lines: 0,
        removed_lines: 0,
        check_passed: false,
        summary: String::new(),
        error: None,
        created_at_utc: Utc::now().to_rfc3339(),
        finished_at_utc: None,
    }
}

fn summarize_check_failures(report: &CheckSuiteReport) -> String {
    let mut lines = Vec::new();
    for f in report.static_findings.iter().take(10) {
        lines.push(format!("- {}:{} {}", f.path, f.line, f.message));
    }
    for s in &report.jig_steps {
        if s.status != CheckStatus::Pass {
            lines.push(format!("- [{}] exit {}: {}", s.name, s.exit_code, s.output));
        }
    }
    if lines.is_empty() {
        format!("run_check returned {:?}", report.status)
    } else {
        lines.join("\n")
    }
}
