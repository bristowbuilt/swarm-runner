//! Fail-closed Blueprint materializer: validates rendered `.swarm.toml`, safely applies
//! `.swarm/specs/<slug>.md` + `.swarm.toml` + `.swarm/advisor.md` (with full filesystem/git
//! rollback on error) on clean local repos, or embeds them into Wave 1's root brief.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::adapters::config::ProjectConfig;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::git::probe_repo_status;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::{HubError, HubEvent, MaterializeBlueprintResult};
use crate::adapters::platform::background_std_command;
use crate::core::advisor::{
    BriefProposal, DEFAULT_ADVISOR_MEMORY, MAX_ADVISOR_MEMORY_LINES, validate_brief_proposal,
    validate_memory_update,
};
use crate::core::blueprint::{
    BlueprintBriefLink, BlueprintKind, BlueprintSpec, can_materialize_blueprint,
    render_blueprint_markdown, render_blueprint_toml, synthesize_blueprint_briefs,
    validate_blueprint_spec,
};
use crate::core::error::CoreError;
use crate::core::types::WorkflowMode;

struct DiskRollback {
    repo_root: PathBuf,
    files: Vec<(PathBuf, Option<Vec<u8>>)>,
    created_dirs: Vec<PathBuf>,
    staged: Vec<String>,
}

impl DiskRollback {
    fn new(repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            files: Vec::new(),
            created_dirs: Vec::new(),
            staged: Vec::new(),
        }
    }

    fn write_file(&mut self, rel: &str, content: &str) -> Result<(), HubError> {
        let abs = self.repo_root.join(rel);
        let prior = if abs.exists() {
            Some(fs::read(&abs)?)
        } else {
            None
        };
        if let Some(parent) = abs.parent()
            && !parent.exists()
        {
            self.create_dir_tracked(parent)?;
        }
        fs::write(&abs, content)?;
        self.files.push((abs, prior));
        Ok(())
    }

    fn create_dir_tracked(&mut self, dir: &Path) -> Result<(), HubError> {
        let mut missing = Vec::new();
        let mut cur = dir;
        while !cur.exists() {
            missing.push(cur.to_path_buf());
            match cur.parent() {
                Some(p) if !p.as_os_str().is_empty() => cur = p,
                _ => break,
            }
        }
        fs::create_dir_all(dir)?;
        for created in missing.into_iter().rev() {
            self.created_dirs.push(created);
        }
        Ok(())
    }

    fn rollback(self) {
        if !self.staged.is_empty() {
            let mut cmd = background_std_command("git");
            cmd.arg("reset").arg("HEAD").arg("--");
            for path in &self.staged {
                cmd.arg(path);
            }
            let _ = cmd.current_dir(&self.repo_root).output();
        }
        for (abs, prior) in self.files.into_iter().rev() {
            match prior {
                Some(bytes) => {
                    let _ = fs::write(abs, bytes);
                }
                None => {
                    let _ = fs::remove_file(abs);
                }
            }
        }
        for dir in self.created_dirs.into_iter().rev() {
            let _ = fs::remove_dir(dir);
        }
    }
}

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Materializes a `Locked` Blueprint into wave-ordered `BriefProposal`s + `BlueprintBriefLink`s,
    /// acquiring the per-blueprint busy slot atomically to prevent duplicate concurrent materializations,
    /// and safely applying `.swarm.toml` and `.swarm/specs/<slug>.md` on disk only when
    /// `apply_to_disk` is true, `pr_per_swarm` is false (fail-closed), and the git tree is clean.
    pub fn materialize_blueprint(
        &self,
        repo_id: &str,
        blueprint_id: &str,
        apply_to_disk: bool,
        commit_bootstrap: bool,
    ) -> Result<MaterializeBlueprintResult, HubError> {
        let _slot_guard = self.acquire_bp_slot(repo_id, blueprint_id)?;

        let (repo, store) = self.open_store(repo_id)?;
        let bp = store.get_blueprint(blueprint_id)?;
        if !can_materialize_blueprint(bp.status) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' cannot be materialized in status {:?}; must be locked",
                bp.status
            ))));
        }
        validate_blueprint_spec(&bp.spec)?;

        let rendered_toml = render_blueprint_toml(&bp.spec);
        let _: ProjectConfig = toml::from_str(&rendered_toml).map_err(|err| {
            HubError::Core(CoreError::InvalidConfig(format!(
                "rendered .swarm.toml failed ProjectConfig validation: {err}"
            )))
        })?;

        let repo_path = PathBuf::from(&repo.path);
        // Fail-closed: if repo integrations cannot be read/parsed, assume PR-per-swarm mode so we
        // never write or commit bootstrap files onto the local branch.
        let pr_per_swarm = match store.get_repo_integrations() {
            Ok(cfg) => cfg.github.is_some_and(|gh| gh.pr_per_swarm),
            Err(_) => true,
        };
        let clean_tree =
            probe_repo_status(&repo_path).is_ok_and(|st| st.working_tree_files.is_empty());
        let do_disk_apply = apply_to_disk && !pr_per_swarm && clean_tree;
        let embedded_in_wave1 = !do_disk_apply;

        let synth = synthesize_blueprint_briefs(&bp.spec, embedded_in_wave1);
        for item in &synth {
            validate_brief_proposal(&item.title, &item.goal)?;
        }

        let (applied_files, bootstrap_commit_sha) = if do_disk_apply {
            apply_blueprint_files_to_disk(&repo_path, &bp.spec, &rendered_toml, commit_bootstrap)?
        } else {
            (Vec::new(), None)
        };

        let (updated_bp, briefs, links) =
            persist_materialized_briefs(&store, blueprint_id, &synth, &applied_files)?;

        for brief in &briefs {
            self.emit(HubEvent::BriefCreated {
                repo_id: repo_id.to_owned(),
                brief: brief.clone(),
            });
        }
        self.emit(HubEvent::BlueprintUpdated {
            repo_id: repo_id.to_owned(),
            blueprint: updated_bp.clone(),
        });
        self.emit(HubEvent::ReposUpdated);

        Ok(MaterializeBlueprintResult {
            blueprint: updated_bp,
            briefs,
            links,
            applied_files,
            embedded_in_wave1,
            bootstrap_commit_sha,
        })
    }
}

fn persist_materialized_briefs(
    store: &crate::adapters::hub::store::AdvisorStore,
    blueprint_id: &str,
    synth: &[crate::core::blueprint::SynthesizedBlueprintBrief],
    applied_files: &[String],
) -> Result<
    (
        crate::core::blueprint::BlueprintRecord,
        Vec<BriefProposal>,
        Vec<BlueprintBriefLink>,
    ),
    HubError,
> {
    let mut briefs: Vec<BriefProposal> = Vec::with_capacity(synth.len());
    let outcome = (|| -> Result<(_, Vec<BlueprintBriefLink>), HubError> {
        let mut key_to_brief_id = HashMap::with_capacity(synth.len());
        for item in synth {
            let mut created = store.create_brief_proposal(
                &item.title,
                &item.goal,
                &item.locked_decisions,
                item.proof_tier,
            )?;
            if item.workflow_mode != WorkflowMode::Standard {
                created = store.set_brief_workflow_mode(&created.id, item.workflow_mode)?;
            }
            key_to_brief_id.insert(item.ticket_key.clone(), created.id.clone());
            briefs.push(created);
        }
        let mut links = Vec::with_capacity(synth.len());
        for (item, brief) in synth.iter().zip(&briefs) {
            let depends_on_brief_ids = item
                .depends_on_keys
                .iter()
                .filter_map(|dep_key| key_to_brief_id.get(dep_key).cloned())
                .collect();
            links.push(BlueprintBriefLink {
                blueprint_id: blueprint_id.to_owned(),
                brief_id: brief.id.clone(),
                ticket_key: item.ticket_key.clone(),
                wave: item.wave,
                depends_on_brief_ids,
            });
        }
        let updated_bp =
            store.record_blueprint_materialization(blueprint_id, &links, applied_files)?;
        Ok((updated_bp, links))
    })();

    match outcome {
        Ok((updated_bp, links)) => Ok((updated_bp, briefs, links)),
        Err(err) => {
            for orphan in &briefs {
                let _ = store.dismiss_brief(&orphan.id);
            }
            Err(err)
        }
    }
}

fn apply_blueprint_files_to_disk(
    repo_path: &Path,
    spec: &BlueprintSpec,
    rendered_toml: &str,
    commit_bootstrap: bool,
) -> Result<(Vec<String>, Option<String>), HubError> {
    let mut rollback = DiskRollback::new(repo_path.to_path_buf());
    let mut applied_files = Vec::new();

    let result = (|| -> Result<Option<String>, HubError> {
        let spec_rel = format!(".swarm/specs/{}.md", spec.slug);
        rollback.write_file(&spec_rel, &render_blueprint_markdown(spec))?;
        applied_files.push(spec_rel);

        let toml_path = repo_path.join(".swarm.toml");
        if spec.kind == BlueprintKind::Greenfield || !toml_path.exists() {
            rollback.write_file(".swarm.toml", rendered_toml)?;
            applied_files.push(".swarm.toml".to_owned());
        }

        let advisor_path = repo_path.join(".swarm/advisor.md");
        let existing_md =
            fs::read_to_string(&advisor_path).unwrap_or_else(|_| DEFAULT_ADVISOR_MEMORY.to_owned());
        let next_md = build_updated_advisor_memory(&existing_md, spec)?;
        rollback.write_file(".swarm/advisor.md", &next_md)?;
        applied_files.push(".swarm/advisor.md".to_owned());

        if !commit_bootstrap {
            return Ok(None);
        }

        let mut add_args: Vec<&str> = vec!["add", "--"];
        add_args.extend(applied_files.iter().map(String::as_str));
        run_git_cmd(repo_path, &add_args)?;
        rollback.staged.clone_from(&applied_files);
        ensure_git_identity(repo_path)?;
        let commit_msg = format!("docs(blueprint): lock {} architecture spec", spec.slug);
        run_git_cmd(repo_path, &["commit", "-m", &commit_msg])?;
        let sha = run_git_cmd(repo_path, &["rev-parse", "HEAD"])?;
        Ok(Some(sha))
    })();

    match result {
        Ok(commit_sha) => Ok((applied_files, commit_sha)),
        Err(err) => {
            rollback.rollback();
            Err(err)
        }
    }
}

fn build_updated_advisor_memory(existing: &str, spec: &BlueprintSpec) -> Result<String, HubError> {
    let bullet = format!(
        "- Locked Blueprint `{}` ({}): `.swarm/specs/{}.md`",
        spec.slug,
        spec.title.trim(),
        spec.slug
    );
    let mut lines: Vec<String> = existing.lines().map(ToOwned::to_owned).collect();
    if !lines.iter().any(|l| l.contains(&spec.slug)) {
        if let Some(pos) = lines.iter().position(|l| l.trim() == "## Architecture") {
            let max_before = MAX_ADVISOR_MEMORY_LINES.saturating_sub(1);
            if lines.len() > max_before {
                lines.truncate(max_before.max(pos + 1));
            }
            lines.insert(pos + 1, bullet);
        } else {
            let max_before = MAX_ADVISOR_MEMORY_LINES.saturating_sub(2);
            if lines.len() > max_before {
                lines.truncate(max_before);
            }
            lines.push("## Architecture".to_owned());
            lines.push(bullet);
        }
    }
    if lines.len() > MAX_ADVISOR_MEMORY_LINES {
        lines.truncate(MAX_ADVISOR_MEMORY_LINES);
    }
    let joined = format!("{}\n", lines.join("\n"));
    Ok(validate_memory_update(&joined, MAX_ADVISOR_MEMORY_LINES)?)
}

fn ensure_git_identity(repo_path: &Path) -> Result<(), HubError> {
    if !run_git_cmd(repo_path, &["config", "user.name"]).is_ok_and(|s| !s.is_empty()) {
        run_git_cmd(repo_path, &["config", "user.name", "Swarm Runner"])?;
    }
    if !run_git_cmd(repo_path, &["config", "user.email"]).is_ok_and(|s| !s.is_empty()) {
        run_git_cmd(repo_path, &["config", "user.email", "swarm-runner@local"])?;
    }
    Ok(())
}

fn run_git_cmd(repo_path: &Path, args: &[&str]) -> Result<String, HubError> {
    let out = background_std_command("git")
        .args(args)
        .current_dir(repo_path)
        .output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(HubError::Io(std::io::Error::other(format!(
            "git {} failed: {detail}",
            args.join(" ")
        ))));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert blueprint restart recovery, busy-slot, and memory update invariants"
)]
mod tests {
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::*;
    use crate::adapters::drivers::{BoxTurnFuture, TurnOutcome, TurnRequest};
    use crate::adapters::hub::AdvisorStore;
    use crate::core::blueprint::{BlueprintStatus, ChallengeVerdict};

    #[derive(Debug, Default)]
    struct NoopExec;
    impl TurnExecutor for NoopExec {
        fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
            Box::pin(async move {
                Ok(TurnOutcome {
                    session_id: None,
                    final_text: String::new(),
                    quota_exhausted: false,
                })
            })
        }
    }

    fn minimal_spec(slug: &str) -> BlueprintSpec {
        serde_json::from_value(serde_json::json!({
            "title": "Test Blueprint", "slug": slug, "kind": "greenfield",
            "summary": "Summary", "problem": "Problem", "goals": ["Goal"], "non_goals": [],
            "architecture_overview": "Pure core", "contracts": ["Contract"],
            "invariants": ["Invariant"], "verification_plan": "Tests",
            "rules": {
                "posture": "greenfield", "proof_tier": "standard", "domains": ["cli-devtools"],
                "architecture": "cli-library", "jigs": ["rust"],
                "layers": [{"name": "core", "paths": ["src/core/**"], "pure": true, "responsibility": "Core"}],
                "allowed_edges": [], "forbidden_edges": [], "forbidden_core_imports": [],
                "max_file_lines": 500, "max_files_per_worker": 15
            },
            "tickets": [{
                "key": "t1", "wave": 1, "title": "Ticket 1", "goal": "Build core",
                "owned_paths": ["src/core/lib.rs"], "depends_on": [], "locked_decisions": [],
                "proof_tier": "standard", "workflow_mode": "standard"
            }]
        }))
        .expect("minimal spec")
    }

    fn run_all_mutators(
        hub: &Arc<SwarmHub<NoopExec>>,
        repo_id: &str,
        bp_id: &str,
        spec: &BlueprintSpec,
    ) -> [Result<(), HubError>; 4] {
        [
            hub.update_blueprint(repo_id, bp_id, spec).map(|_| ()),
            hub.lock_blueprint(repo_id, bp_id, true).map(|_| ()),
            hub.dismiss_blueprint(repo_id, bp_id).map(|_| ()),
            hub.address_blueprint_findings(repo_id, bp_id, None)
                .map(|_| ()),
        ]
    }

    #[tokio::test]
    async fn hub_restart_reconciles_challenging_and_guards_mutators_and_duplicate_submit() {
        let tmp = TempDir::new().expect("tempdir");
        let (hub_home, repo_dir) = (tmp.path().join("hub-home"), tmp.path().join("repo"));
        let hub1 = Arc::new(SwarmHub::open(hub_home.clone(), Arc::new(NoopExec)).expect("hub1"));
        let repo = hub1
            .create_and_register_project(&repo_dir, Some("repo"))
            .expect("repo");
        let spec = minimal_spec("restart-bp");
        let bp = hub1.create_blueprint(&repo.id, &spec).expect("bp");

        // Simulate mid-challenge status in SQLite without a held slot: mutators refuse Challenging
        // and NEVER reset Challenging -> Draft behind an active Challenger's back (F1).
        AdvisorStore::open(&repo_dir)
            .expect("store")
            .transition_blueprint_status(
                &bp.id,
                BlueprintStatus::Draft,
                BlueprintStatus::Challenging,
            )
            .expect("set challenging");
        for res in run_all_mutators(&hub1, &repo.id, &bp.id, &spec) {
            assert!(matches!(res, Err(HubError::Core(_))));
        }
        assert_eq!(
            hub1.get_blueprint(&repo.id, &bp.id).unwrap().status,
            BlueprintStatus::Challenging
        );
        drop(hub1);

        // Fresh SwarmHub::open reconciles stuck Challenging rows back to Draft cleanly.
        let hub2 = Arc::new(SwarmHub::open(hub_home, Arc::new(NoopExec)).expect("hub2"));
        assert_eq!(
            hub2.get_blueprint(&repo.id, &bp.id).unwrap().status,
            BlueprintStatus::Draft
        );
        let started = hub2.challenge_blueprint(&repo.id, &bp.id).expect("start");
        assert_eq!(started.status, BlueprintStatus::Challenging);

        // While the challenge slot is active, materialize & all 4 mutators return BlueprintBusy
        // and leave status untouched in Challenging.
        assert!(matches!(
            hub2.materialize_blueprint(&repo.id, &bp.id, true, true),
            Err(HubError::BlueprintBusy(_))
        ));
        for res in run_all_mutators(&hub2, &repo.id, &bp.id, &spec) {
            assert!(matches!(res, Err(HubError::BlueprintBusy(_))));
        }
        assert_eq!(
            hub2.get_blueprint(&repo.id, &bp.id).unwrap().status,
            BlueprintStatus::Challenging
        );

        // Duplicate submit within the same round must be rejected.
        let sub = |s: &str| {
            hub2.submit_blueprint_challenge(
                &repo.id,
                &bp.id,
                Some("rev"),
                ChallengeVerdict::Pass,
                s,
                &[],
            )
        };
        sub("first").expect("first submit ok");
        assert!(sub("second").is_err());
    }

    #[test]
    fn advisor_memory_update_preserves_bullet_on_full_file_without_architecture_heading() {
        let full = (0..MAX_ADVISOR_MEMORY_LINES)
            .map(|i| format!("- existing line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let updated = build_updated_advisor_memory(&full, &minimal_spec("full-mem")).expect("ok");
        assert!(updated.contains("full-mem"));
        assert!(updated.lines().count() <= MAX_ADVISOR_MEMORY_LINES);
    }
}
