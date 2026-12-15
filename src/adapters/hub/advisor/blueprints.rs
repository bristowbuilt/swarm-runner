//! Hub Blueprint Workshop orchestrator and independent adversarial Challenger lifecycle.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use uuid::Uuid;

use crate::adapters::config::{load_global_models_config, load_repo_models_config};
use crate::adapters::drivers::{TurnExecutor, TurnRequest};
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::{ChatMessage, HubError, HubEvent, RegisteredRepo, lock_hub};
use crate::adapters::providers::resolve_effective_models_config;
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::advisor::format_repo_levers_context;
use crate::core::blueprint::{
    BlueprintRecord, BlueprintSpec, BlueprintStatus, ChallengeFinding, ChallengeVerdict,
    can_challenge_blueprint, can_dismiss_blueprint, can_edit_blueprint, can_lock_blueprint,
};
use crate::core::blueprint_prompts::{
    format_address_blueprint_findings_prompt, format_architecture_challenger_prompt,
};
use crate::core::error::CoreError;
use crate::core::types::{MemberName, RoleId};

#[derive(Deserialize)]
struct ChallengerSubmissionPayload {
    verdict: ChallengeVerdict,
    summary: String,
    #[serde(default)]
    findings: Vec<ChallengeFinding>,
}

/// Exclusive RAII lock on `SwarmHub::blueprint_challenge_busy` for a `(repo_id, blueprint_id)` pair.
pub(super) struct BusySlotGuard<'a, E: TurnExecutor + 'static> {
    hub: &'a SwarmHub<E>,
    key: (String, String),
}

impl<E: TurnExecutor + 'static> Drop for BusySlotGuard<'_, E> {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.hub.blueprint_challenge_busy.lock() {
            busy.remove(&self.key);
        }
    }
}

struct ChallengeSlotGuard<E: TurnExecutor + 'static> {
    hub: Arc<SwarmHub<E>>,
    repo_id: String,
    blueprint_id: String,
    finished: bool,
}

impl<E: TurnExecutor + 'static> ChallengeSlotGuard<E> {
    fn finish(mut self, error: Option<String>) {
        self.finished = true;
        self.hub
            .cleanup_challenge_slot(&self.repo_id, &self.blueprint_id, error);
    }
}

impl<E: TurnExecutor + 'static> Drop for ChallengeSlotGuard<E> {
    fn drop(&mut self) {
        if !self.finished {
            self.hub.cleanup_challenge_slot(
                &self.repo_id,
                &self.blueprint_id,
                Some("Architecture Challenger task terminated unexpectedly.".to_owned()),
            );
        }
    }
}

fn invalid_status(blueprint_id: &str, verb: &str, status: BlueprintStatus) -> HubError {
    HubError::Core(CoreError::InvalidConfig(format!(
        "blueprint '{blueprint_id}' cannot {verb} in status {status:?}"
    )))
}

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    pub(super) fn acquire_bp_slot(
        &self,
        repo_id: &str,
        blueprint_id: &str,
    ) -> Result<BusySlotGuard<'_, E>, HubError> {
        let key = (repo_id.to_owned(), blueprint_id.to_owned());
        let mut busy = lock_hub(&self.blueprint_challenge_busy)?;
        if !busy.insert(key.clone()) {
            return Err(HubError::BlueprintBusy(blueprint_id.to_owned()));
        }
        Ok(BusySlotGuard { hub: self, key })
    }

    /// Creates a Draft Blueprint, appends an inline chat card, and emits Hub events.
    pub fn create_blueprint(
        &self,
        repo_id: &str,
        spec: &BlueprintSpec,
    ) -> Result<BlueprintRecord, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let bp = store.create_blueprint(spec)?;
        let msg = store.append_message(
            "advisor",
            &format!("Blueprint: {}", bp.spec.title),
            Some("blueprint"),
            Some(&bp.id),
        )?;
        self.emit(HubEvent::BlueprintCreated {
            repo_id: repo_id.to_owned(),
            blueprint: bp.clone(),
        });
        self.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: msg,
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(bp)
    }

    /// Updates a Draft Blueprint's spec in place under an exclusive per-blueprint slot guard.
    pub fn update_blueprint(
        &self,
        repo_id: &str,
        blueprint_id: &str,
        spec: &BlueprintSpec,
    ) -> Result<BlueprintRecord, HubError> {
        let _slot = self.acquire_bp_slot(repo_id, blueprint_id)?;
        let (_repo, store) = self.open_store(repo_id)?;
        let current = store.get_blueprint(blueprint_id)?;
        if !can_edit_blueprint(current.status) {
            return Err(invalid_status(blueprint_id, "be edited", current.status));
        }
        let bp = store.update_blueprint_spec(blueprint_id, spec)?;
        self.emit_bp_updated(repo_id, &bp);
        Ok(bp)
    }

    /// Fetches a single persisted Blueprint by ID.
    pub fn get_blueprint(
        &self,
        repo_id: &str,
        blueprint_id: &str,
    ) -> Result<BlueprintRecord, HubError> {
        self.open_store(repo_id)?.1.get_blueprint(blueprint_id)
    }

    /// Lists all persisted Blueprints for `repo_id`.
    pub fn list_blueprints(&self, repo_id: &str) -> Result<Vec<BlueprintRecord>, HubError> {
        self.open_store(repo_id)?.1.list_blueprints()
    }

    /// Dismisses a Draft, Locked, or already-Dismissed Blueprint under an exclusive slot guard.
    pub fn dismiss_blueprint(
        &self,
        repo_id: &str,
        blueprint_id: &str,
    ) -> Result<BlueprintRecord, HubError> {
        let _slot = self.acquire_bp_slot(repo_id, blueprint_id)?;
        let (_repo, store) = self.open_store(repo_id)?;
        let current = store.get_blueprint(blueprint_id)?;
        if !can_dismiss_blueprint(current.status) {
            return Err(invalid_status(blueprint_id, "be dismissed", current.status));
        }
        let bp = store.dismiss_blueprint(blueprint_id)?;
        self.emit_bp_updated(repo_id, &bp);
        Ok(bp)
    }

    /// Locks a Draft Blueprint after verifying `can_lock_blueprint` under an exclusive slot guard.
    pub fn lock_blueprint(
        &self,
        repo_id: &str,
        blueprint_id: &str,
        force: bool,
    ) -> Result<BlueprintRecord, HubError> {
        let _slot = self.acquire_bp_slot(repo_id, blueprint_id)?;
        let (_repo, store) = self.open_store(repo_id)?;
        let current = store.get_blueprint(blueprint_id)?;
        can_lock_blueprint(current.status, current.challenges.last(), force)?;
        let bp = store.transition_blueprint_status(
            blueprint_id,
            BlueprintStatus::Draft,
            BlueprintStatus::Locked,
        )?;
        self.emit_bp_updated(repo_id, &bp);
        Ok(bp)
    }

    /// Atomically acquires the per-blueprint busy slot, mints an ephemeral Challenger Bearer token,
    /// transitions status to `Challenging`, and spawns an independent `RoleId::Reviewer` turn.
    pub fn challenge_blueprint(
        self: &Arc<Self>,
        repo_id: &str,
        blueprint_id: &str,
    ) -> Result<BlueprintRecord, HubError> {
        let key = (repo_id.to_owned(), blueprint_id.to_owned());
        {
            let mut busy = lock_hub(&self.blueprint_challenge_busy)?;
            if !busy.insert(key.clone()) {
                return Err(HubError::BlueprintBusy(blueprint_id.to_owned()));
            }
        }

        let setup = (|| -> Result<(RegisteredRepo, BlueprintRecord, String, usize), HubError> {
            let (repo, store) = self.open_store(repo_id)?;
            let current = store.get_blueprint(blueprint_id)?;
            if !can_challenge_blueprint(current.status) {
                return Err(invalid_status(
                    blueprint_id,
                    "be challenged",
                    current.status,
                ));
            }
            let pre_rounds = current.challenges.len();
            let challenging = store.transition_blueprint_status(
                blueprint_id,
                BlueprintStatus::Draft,
                BlueprintStatus::Challenging,
            )?;
            let token = Uuid::new_v4().to_string();
            lock_hub(&self.challenger_tokens)?.insert(key.clone(), (token.clone(), false));
            Ok((repo, challenging, token, pre_rounds))
        })();

        let (repo, challenging, token, pre_rounds) = match setup {
            Ok(tuple) => tuple,
            Err(err) => {
                if let Ok(mut tokens) = self.challenger_tokens.lock() {
                    tokens.remove(&key);
                }
                if let Ok(mut busy) = self.blueprint_challenge_busy.lock() {
                    busy.remove(&key);
                }
                return Err(err);
            }
        };

        self.emit(HubEvent::BlueprintUpdated {
            repo_id: repo_id.to_owned(),
            blueprint: challenging.clone(),
        });
        self.emit(HubEvent::BlueprintChallengeState {
            repo_id: repo_id.to_owned(),
            blueprint_id: blueprint_id.to_owned(),
            busy: true,
            error: None,
        });
        self.emit(HubEvent::ReposUpdated);

        let hub = Arc::clone(self);
        let (rid, bpid, bp_snapshot) = (
            repo_id.to_owned(),
            blueprint_id.to_owned(),
            challenging.clone(),
        );
        tokio::spawn(async move {
            let guard = ChallengeSlotGuard {
                hub: Arc::clone(&hub),
                repo_id: rid,
                blueprint_id: bpid,
                finished: false,
            };
            let error = hub
                .run_challenger_turn(&repo, &bp_snapshot, &token, pre_rounds)
                .await;
            guard.finish(error);
        });

        Ok(challenging)
    }

    async fn run_challenger_turn(
        &self,
        repo: &RegisteredRepo,
        bp: &BlueprintRecord,
        token: &str,
        pre_rounds: usize,
    ) -> Option<String> {
        let repo_path = PathBuf::from(&repo.path);
        let (models, _source) =
            match resolve_effective_models_config(Some(&repo_path), &self.hub_home).await {
                Ok(m) => m,
                Err(err) => {
                    return Some(redact_with_vault_secrets(&self.hub_home, &err.to_string()));
                }
            };
        let model_cfg = models.resolve(RoleId::Reviewer);
        let reasoning_effort = Some(models.effective_reasoning_effort(RoleId::Reviewer));
        let repo_ctx = format_repo_levers_context(&super::levers::discover_repo_levers(&repo_path));
        let user_message = format_architecture_challenger_prompt(
            &repo.name,
            &bp.spec,
            &bp.challenges,
            (!repo_ctx.trim().is_empty()).then_some(repo_ctx.as_str()),
        );
        let model_name = model_cfg.model.clone();
        let req = TurnRequest {
            member: MemberName::parse_any("challenger").unwrap_or_else(|_| MemberName::coordinator()),
            role: RoleId::Reviewer,
            driver: model_cfg.driver,
            model: model_cfg.model,
            acp_command: model_cfg.command,
            billing: model_cfg.billing,
            cwd: repo_path.clone(),
            run_dir: repo_path.join(".swarm"),
            system_prompt: "You are an independent adversarial Architecture Challenger. Inspect the repository read-only if needed and submit your review via `submit_blueprint_challenge`.".to_owned(),
            user_message,
            attachments: Vec::new(),
            mcp_url: format!("{}/challenger-mcp/{}/{}", self.base_url(), repo.id, bp.id),
            mcp_token: token.to_owned(),
            resume_session_id: None,
            fork_session: false,
            read_only: true,
            keep_warm: false,
            reasoning_effort,
            activity_tx: None,
        };

        match self.executor.execute_turn(req).await {
            Ok(outcome) => {
                if self
                    .get_blueprint(&repo.id, &bp.id)
                    .is_ok_and(|cur| cur.challenges.len() > pre_rounds)
                {
                    return None;
                }
                if let Some(parsed) = parse_challenger_json_fallback(&outcome.final_text) {
                    if let Err(err) = self.submit_blueprint_challenge(
                        &repo.id,
                        &bp.id,
                        Some(&model_name),
                        parsed.verdict,
                        &parsed.summary,
                        &parsed.findings,
                    ) {
                        return Some(redact_with_vault_secrets(&self.hub_home, &err.to_string()));
                    }
                    None
                } else {
                    Some("Challenger finished without calling `submit_blueprint_challenge` or returning structured JSON findings.".to_owned())
                }
            }
            Err(err) => Some(redact_with_vault_secrets(&self.hub_home, &err.to_string())),
        }
    }

    fn cleanup_challenge_slot(&self, repo_id: &str, blueprint_id: &str, error: Option<String>) {
        let key = (repo_id.to_owned(), blueprint_id.to_owned());
        if let Ok(mut tokens) = self.challenger_tokens.lock() {
            tokens.remove(&key);
        }
        let refreshed = self.open_store(repo_id).ok().and_then(|(_, store)| {
            let cur = store.get_blueprint(blueprint_id).ok()?;
            if cur.status == BlueprintStatus::Challenging {
                store
                    .transition_blueprint_status(
                        blueprint_id,
                        BlueprintStatus::Challenging,
                        BlueprintStatus::Draft,
                    )
                    .ok()
            } else {
                Some(cur)
            }
        });
        if let Ok(mut busy) = self.blueprint_challenge_busy.lock() {
            busy.remove(&key);
        }
        if let Some(bp) = refreshed {
            self.emit(HubEvent::BlueprintUpdated {
                repo_id: repo_id.to_owned(),
                blueprint: bp,
            });
        }
        self.emit(HubEvent::BlueprintChallengeState {
            repo_id: repo_id.to_owned(),
            blueprint_id: blueprint_id.to_owned(),
            busy: false,
            error,
        });
        self.emit(HubEvent::ReposUpdated);
    }

    /// Records a structured challenge round submitted via `/challenger-mcp` (or fallback parser).
    pub fn submit_blueprint_challenge(
        &self,
        repo_id: &str,
        blueprint_id: &str,
        model: Option<&str>,
        verdict: ChallengeVerdict,
        summary: &str,
        findings: &[ChallengeFinding],
    ) -> Result<BlueprintRecord, HubError> {
        let (repo, store) = self.open_store(repo_id)?;
        let current = store.get_blueprint(blueprint_id)?;
        if current.status != BlueprintStatus::Challenging {
            return Err(invalid_status(
                blueprint_id,
                "record a challenge",
                current.status,
            ));
        }
        if summary.trim().is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "challenge summary must not be empty".to_owned(),
            )));
        }
        let key = (repo_id.to_owned(), blueprint_id.to_owned());
        {
            let mut tokens = lock_hub(&self.challenger_tokens)?;
            if let Some((_, submitted)) = tokens.get_mut(&key) {
                if *submitted {
                    return Err(HubError::Core(CoreError::InvalidConfig(format!(
                        "challenge round for blueprint '{blueprint_id}' was already submitted"
                    ))));
                }
                *submitted = true;
            }
        }
        let resolved_model = model.map(str::trim).filter(|s| !s.is_empty()).map_or_else(
            || self.resolve_reviewer_model_name(Path::new(&repo.path)),
            ToOwned::to_owned,
        );
        let updated = match store.record_blueprint_challenge(
            blueprint_id,
            &resolved_model,
            verdict,
            summary,
            findings,
        ) {
            Ok(bp) => bp,
            Err(err) => {
                if let Ok(mut tokens) = self.challenger_tokens.lock()
                    && let Some((_, submitted)) = tokens.get_mut(&key)
                {
                    *submitted = false;
                }
                return Err(err);
            }
        };
        self.emit_bp_updated(repo_id, &updated);
        Ok(updated)
    }

    fn emit_bp_updated(&self, repo_id: &str, bp: &BlueprintRecord) {
        self.emit(HubEvent::BlueprintUpdated {
            repo_id: repo_id.to_owned(),
            blueprint: bp.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
    }

    fn resolve_reviewer_model_name(&self, repo_path: &Path) -> String {
        load_repo_models_config(repo_path)
            .ok()
            .flatten()
            .or_else(|| load_global_models_config(&self.hub_home).ok().flatten())
            .map_or_else(
                || "reviewer".to_owned(),
                |cfg| cfg.resolve(RoleId::Reviewer).model,
            )
    }

    /// Dispatches a read-only Advisor turn to revise the Blueprint in place under a slot guard.
    pub fn address_blueprint_findings(
        self: &Arc<Self>,
        repo_id: &str,
        blueprint_id: &str,
        extra_note: Option<&str>,
    ) -> Result<ChatMessage, HubError> {
        let _slot = self.acquire_bp_slot(repo_id, blueprint_id)?;
        let (_repo, store) = self.open_store(repo_id)?;
        let bp = store.get_blueprint(blueprint_id)?;
        if !can_edit_blueprint(bp.status) {
            return Err(invalid_status(blueprint_id, "address findings", bp.status));
        }
        let latest = bp.challenges.last().ok_or_else(|| {
            HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' has no challenge rounds to address"
            )))
        })?;
        let prompt = format_address_blueprint_findings_prompt(&bp.id, &bp.spec, latest, extra_note);
        self.send_advisor_message(repo_id, &prompt)
    }
}

fn parse_challenger_json_fallback(raw: &str) -> Option<ChallengerSubmissionPayload> {
    let trimmed = raw.trim();
    let body = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.trim().strip_suffix("```"))
        .map_or(trimmed, str::trim);
    let parsed: ChallengerSubmissionPayload = serde_json::from_str(body).ok()?;
    (!parsed.summary.trim().is_empty()).then_some(parsed)
}
