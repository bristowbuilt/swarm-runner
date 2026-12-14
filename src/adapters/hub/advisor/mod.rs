mod blueprints;
mod blueprints_materialize;
mod cards;
mod design_check;
mod escalations;
mod levers;
pub(super) use levers::detect_is_greenfield_empty;

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use uuid::Uuid;

use crate::adapters::config::{load_global_models_config, load_repo_models_config};
use crate::adapters::drivers::{ActivityEvent, TurnAttachment, TurnExecutor, TurnRequest};
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::hub::types::{
    ChatMessage, HubError, HubEvent, IncomingAttachment, RegisteredRepo, StoredAttachment, lock_hub,
};
use crate::adapters::providers::resolve_effective_models_config;
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::advisor::{
    DEFAULT_ADVISOR_MEMORY, DEFAULT_USER_MEMORY, InterviewCard,
    compose_advisor_boot_context_with_levers, decode_base64, validate_advisor_message_submission,
    validate_attachment_id, validate_image_attachment,
};
use crate::core::types::{MemberName, RoleId};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    pub fn reset_advisor_session(&self, repo_id: &str) -> Result<ChatMessage, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        store.set_session_id(None)?;
        let msg = store.append_message(
            "system",
            "Started a fresh Advisor session (booting from user.md, .swarm/advisor.md, and recent run summaries).",
            None,
            None,
        )?;
        self.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: msg.clone(),
        });
        Ok(msg)
    }

    /// Appends a user message to the repo's Advisor chat and kicks off a read-only Advisor turn
    /// asynchronously, streaming activity and final text back over Hub `/ws`.
    pub fn send_advisor_message(
        self: &Arc<Self>,
        repo_id: &str,
        text: &str,
    ) -> Result<ChatMessage, HubError> {
        self.send_advisor_message_with_attachments(repo_id, text, Vec::new())
    }

    /// Appends a user message with optional validated photo attachments and kicks off a read-only
    /// Advisor turn asynchronously.
    pub fn send_advisor_message_with_attachments(
        self: &Arc<Self>,
        repo_id: &str,
        text: &str,
        attachments: Vec<IncomingAttachment>,
    ) -> Result<ChatMessage, HubError> {
        let trimmed = text.trim();
        validate_advisor_message_submission(trimmed, attachments.len())?;

        // Validate ALL incoming attachments up front before writing any file or locking advisor_busy,
        // ensuring rejected uploads leave zero orphan files on disk.
        let mut validated = Vec::with_capacity(attachments.len());
        for incoming in attachments {
            let raw_bytes = decode_base64(&incoming.data_base64)?;
            let checked =
                validate_image_attachment(&incoming.filename, &incoming.mime_type, raw_bytes)?;
            validated.push(checked);
        }

        {
            let mut busy = lock_hub(&self.advisor_busy)?;
            if !busy.insert(repo_id.to_owned()) {
                return Err(HubError::AdvisorBusy(repo_id.to_owned()));
            }
        }

        let mut written_paths: Vec<PathBuf> = Vec::new();
        let outcome = (|| -> Result<
            (
                RegisteredRepo,
                ChatMessage,
                Vec<TurnAttachment>,
                Vec<InterviewCard>,
            ),
            HubError,
        > {
            let (repo, store) = self.open_store(repo_id)?;
            // Fail fast on malformed/invalid repo or global `models.toml` before writing attachments
            // or persisting a user message.
            let repo_path = PathBuf::from(&repo.path);
            if load_repo_models_config(&repo_path)?.is_none() {
                let _ = load_global_models_config(&self.hub_home)?;
            }

            let mut stored_records = Vec::with_capacity(validated.len());
            let mut turn_attachments = Vec::with_capacity(validated.len());

            if !validated.is_empty() {
                let att_dir = self.hub_home.join("attachments").join(&repo.id);
                fs::create_dir_all(&att_dir)?;
                for item in validated {
                    let att_id = format!("att-{}", Uuid::new_v4().simple());
                    let rel_name = format!("{att_id}.{}", item.extension);
                    let full_path = att_dir.join(&rel_name);
                    fs::write(&full_path, &item.bytes)?;
                    written_paths.push(full_path.clone());
                    let size_bytes = item.bytes.len();
                    stored_records.push(StoredAttachment {
                        id: att_id,
                        filename: item.filename.clone(),
                        mime_type: item.mime_type.clone(),
                        size_bytes,
                        storage_rel_path: rel_name,
                    });
                    turn_attachments.push(TurnAttachment {
                        filename: item.filename,
                        mime_type: item.mime_type,
                        path: full_path,
                        size_bytes,
                    });
                }
            }

            let user_msg = store.append_message_with_attachments(
                "user",
                trimmed,
                None,
                None,
                &stored_records,
            )?;
            let superseded = store.dismiss_all_pending_interviews()?;
            Ok((repo, user_msg, turn_attachments, superseded))
        })();

        let (repo, user_msg, turn_attachments, superseded) = match outcome {
            Ok(tuple) => tuple,
            Err(err) => {
                for path in written_paths {
                    let _ = fs::remove_file(path);
                }
                if let Ok(mut busy) = self.advisor_busy.lock() {
                    busy.remove(repo_id);
                }
                return Err(err);
            }
        };

        self.emit_superseded_interviews(repo_id, superseded);
        self.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: user_msg.clone(),
        });
        self.emit(HubEvent::AdvisorTurnState {
            repo_id: repo_id.to_owned(),
            busy: true,
            error: None,
        });
        self.spawn_advisor_turn(repo, trimmed.to_owned(), turn_attachments);
        Ok(user_msg)
    }

    /// Reads a persisted photo attachment scoped strictly to `repo_id`, returning `(mime_type, bytes)`.
    pub fn read_advisor_attachment(
        &self,
        repo_id: &str,
        attachment_id: &str,
    ) -> Result<(String, Vec<u8>), HubError> {
        if validate_attachment_id(attachment_id).is_err() {
            return Err(HubError::AttachmentNotFound(attachment_id.to_owned()));
        }
        let (repo, store) = self.open_store(repo_id)?;
        let Some(att) = store.get_attachment(attachment_id)? else {
            return Err(HubError::AttachmentNotFound(attachment_id.to_owned()));
        };
        if att.storage_rel_path.is_empty()
            || att.storage_rel_path.contains('/')
            || att.storage_rel_path.contains('\\')
            || att.storage_rel_path.contains("..")
        {
            return Err(HubError::AttachmentNotFound(attachment_id.to_owned()));
        }
        let repo_att_dir = self.hub_home.join("attachments").join(&repo.id);
        let Ok(canonical_dir) = crate::adapters::platform::canonicalize(&repo_att_dir) else {
            return Err(HubError::AttachmentNotFound(attachment_id.to_owned()));
        };
        let candidate = canonical_dir.join(&att.storage_rel_path);
        let Ok(canonical_file) = crate::adapters::platform::canonicalize(&candidate) else {
            return Err(HubError::AttachmentNotFound(attachment_id.to_owned()));
        };
        if !canonical_file.starts_with(&canonical_dir) || !canonical_file.is_file() {
            return Err(HubError::AttachmentNotFound(attachment_id.to_owned()));
        }
        let bytes = fs::read(&canonical_file)?;
        Ok((att.mime_type, bytes))
    }

    async fn build_advisor_turn_request(
        &self,
        repo: &RegisteredRepo,
        user_message: &str,
        attachments: Vec<TurnAttachment>,
    ) -> Result<TurnRequest, HubError> {
        let repo_path = PathBuf::from(&repo.path);
        let (session_id, recent_runs) = {
            let store = AdvisorStore::open(&repo_path)?;
            (store.get_session_id()?, store.recent_run_digests(5)?)
        };
        let user_md = self
            .read_user_memory()
            .unwrap_or_else(|_| DEFAULT_USER_MEMORY.to_owned());
        let advisor_md = self
            .read_repo_memory(&repo.id)
            .unwrap_or_else(|_| DEFAULT_ADVISOR_MEMORY.to_owned());
        let active_summary = self
            .active_swarm(&repo.id)
            .map(|a| format!("Run `{}` (`{}`) is currently running.", a.run_id, a.title));
        let repo_levers = levers::discover_repo_levers(&repo_path);
        let system_prompt = compose_advisor_boot_context_with_levers(
            &repo.name,
            &repo.path,
            &user_md,
            &advisor_md,
            &recent_runs,
            active_summary.as_deref(),
            &repo_levers,
        );
        let token = self
            .advisor_token(&repo.id)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let mcp_url = format!("{}/advisor-mcp/{}", self.base_url(), repo.id);
        let (models, _source) =
            resolve_effective_models_config(Some(&repo_path), &self.hub_home).await?;
        let model_cfg = models.resolve_advisor();
        let reasoning_effort = Some(models.effective_advisor_reasoning_effort());
        let member = MemberName::parse_any("advisor").unwrap_or_else(|_| MemberName::coordinator());
        Ok(TurnRequest {
            member,
            role: RoleId::Coordinator,
            driver: model_cfg.driver,
            model: model_cfg.model,
            acp_command: model_cfg.command,
            billing: model_cfg.billing,
            cwd: repo_path.clone(),
            run_dir: repo_path.join(".swarm"),
            system_prompt,
            user_message: user_message.to_owned(),
            attachments,
            mcp_url,
            mcp_token: token,
            resume_session_id: session_id,
            fork_session: false,
            read_only: true,
            keep_warm: false,
            reasoning_effort,
            activity_tx: None,
        })
    }

    fn spawn_advisor_turn(
        self: &Arc<Self>,
        repo: RegisteredRepo,
        user_message: String,
        attachments: Vec<TurnAttachment>,
    ) {
        let hub = Arc::clone(self);
        let repo_id = repo.id.clone();
        tokio::spawn(async move {
            let req = match hub
                .build_advisor_turn_request(&repo, &user_message, attachments)
                .await
            {
                Ok(r) => r,
                Err(err) => {
                    hub.finish_advisor_turn_with_error(&repo_id, &err.to_string());
                    return;
                }
            };
            let pre_turn_msg_id = hub
                .open_store(&repo_id)
                .ok()
                .and_then(|(_, s)| s.list_messages(1).ok())
                .and_then(|v| v.last().map(|m| m.id))
                .unwrap_or(0);

            let mut result = hub.execute_advisor_turn(&repo_id, req).await;
            // One retry when the model ended silently: same session, short nudge. Without a
            // session to resume, the nudge would reach a model that never saw the request.
            if let Ok(outcome) = &result {
                if is_silent_reply(&outcome.final_text)
                    && !hub.advisor_showed_something(&repo_id, pre_turn_msg_id)
                    && hub.keep_session_for_retry(&repo_id, outcome.session_id.as_deref())
                {
                    match hub
                        .build_advisor_turn_request(&repo, EMPTY_TURN_NUDGE, Vec::new())
                        .await
                    {
                        Ok(retry_req) => {
                            result = hub.execute_advisor_turn(&repo_id, retry_req).await;
                        }
                        Err(err) => {
                            hub.finish_advisor_turn_with_error(&repo_id, &err.to_string());
                            return;
                        }
                    }
                }
            }

            match result {
                Ok(outcome) => {
                    hub.record_advisor_turn_outcome(&repo_id, pre_turn_msg_id, &outcome);
                    hub.release_advisor_turn(&repo_id, None);
                }
                Err(err) => {
                    hub.finish_advisor_turn_with_error(&repo_id, &err.to_string());
                }
            }
        });
    }

    /// Runs one Advisor executor turn, streaming its activity to the Hub.
    async fn execute_advisor_turn(
        self: &Arc<Self>,
        repo_id: &str,
        mut req: TurnRequest,
    ) -> Result<crate::adapters::drivers::TurnOutcome, crate::adapters::provider::ProviderError>
    {
        let (activity_tx, mut activity_rx) =
            tokio::sync::mpsc::unbounded_channel::<ActivityEvent>();
        req.activity_tx = Some(activity_tx);
        let act_hub = Arc::clone(self);
        let act_repo = repo_id.to_owned();
        let forwarder = tokio::spawn(async move {
            while let Some(ev) = activity_rx.recv().await {
                if ev.kind == "text_delta" {
                    act_hub.emit(HubEvent::AdvisorTextDelta {
                        repo_id: act_repo.clone(),
                        delta: ev.summary,
                    });
                } else {
                    act_hub.emit(HubEvent::AdvisorActivity {
                        repo_id: act_repo.clone(),
                        kind: ev.kind,
                        summary: ev.summary,
                    });
                }
            }
        });
        let result = self.executor.execute_turn(req).await;
        forwarder.abort();
        result
    }

    /// Stores the session the silent turn ran in and says whether there is one to resume.
    fn keep_session_for_retry(&self, repo_id: &str, session_id: Option<&str>) -> bool {
        let Ok((_, store)) = self.open_store(repo_id) else {
            return false;
        };
        if let Some(sid) = session_id {
            let _ = store.set_session_id(Some(sid));
        }
        matches!(store.get_session_id(), Ok(Some(sid)) if !sid.trim().is_empty())
    }

    /// True when the Advisor itself put something in the chat (a reply or a card) after
    /// `pre_turn_msg_id`. Messages from swarms or the user do not count.
    fn advisor_showed_something(&self, repo_id: &str, pre_turn_msg_id: i64) -> bool {
        self.open_store(repo_id)
            .ok()
            .and_then(|(_, s)| s.list_messages(20).ok())
            .is_some_and(|msgs| {
                msgs.iter()
                    .any(|m| m.id > pre_turn_msg_id && m.role == "advisor")
            })
    }

    fn record_advisor_turn_outcome(
        &self,
        repo_id: &str,
        pre_turn_msg_id: i64,
        outcome: &crate::adapters::drivers::TurnOutcome,
    ) {
        let showed_something = self.advisor_showed_something(repo_id, pre_turn_msg_id);
        let Ok((_, store)) = self.open_store(repo_id) else {
            return;
        };
        if let Some(sid) = outcome.session_id.as_deref() {
            let _ = store.set_session_id(Some(sid));
        }
        let scrubbed_reply = redact_with_vault_secrets(&self.hub_home, outcome.final_text.trim());
        let reply = scrubbed_reply.as_str();
        if !is_silent_reply(reply) && reply != "cancelled" {
            if let Ok(msg) = store.append_message("advisor", reply, None, None) {
                self.emit(HubEvent::AdvisorMessage {
                    repo_id: repo_id.to_owned(),
                    message: msg,
                });
            }
        } else if !showed_something {
            let notice = if reply == "cancelled" {
                "Advisor turn was cancelled (likely blocked by the read-only guard on a mutating command). Try rephrasing your request."
            } else {
                "Advisor ended its turn with no message. Send a follow-up or click New Session."
            };
            if let Ok(msg) = store.append_message("system", notice, None, None) {
                self.emit(HubEvent::AdvisorMessage {
                    repo_id: repo_id.to_owned(),
                    message: msg,
                });
            }
        }
    }

    fn finish_advisor_turn_with_error(&self, repo_id: &str, text: &str) {
        let safe_text = redact_with_vault_secrets(&self.hub_home, text);
        if let Ok((_, store)) = self.open_store(repo_id) {
            if let Ok(msg) = store.append_message(
                "system",
                &format!("Advisor turn error: {safe_text}"),
                None,
                None,
            ) {
                self.emit(HubEvent::AdvisorMessage {
                    repo_id: repo_id.to_owned(),
                    message: msg,
                });
            }
        }
        self.release_advisor_turn(repo_id, Some(safe_text));
    }

    fn release_advisor_turn(&self, repo_id: &str, error: Option<String>) {
        if let Ok(mut busy) = self.advisor_busy.lock() {
            busy.remove(repo_id);
        }
        self.emit(HubEvent::AdvisorTurnState {
            repo_id: repo_id.to_owned(),
            busy: false,
            error,
        });
        self.emit(HubEvent::ReposUpdated);
    }
}

const EMPTY_TURN_NUDGE: &str = "Your last turn ended without a reply or any visible result. \
Reply to the user now in plain English: say what you did or found, or ask what you need. \
Do not repeat tool calls you already made.";

/// An empty final text, or the ACP stop reason `end_turn` that the driver returns in its place.
fn is_silent_reply(text: &str) -> bool {
    matches!(text.trim(), "" | "end_turn")
}
