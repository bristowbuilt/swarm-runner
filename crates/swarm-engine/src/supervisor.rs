//! `ActorSupervisor`: parked members cost nothing; a turn runs as a Tokio task on demand.
//!
//! Each turn persists the member row (warm `session_id`, a stable MCP token that only works
//! while the member's turn runs), runs under a
//! strict `SandboxPolicy` with a stall watchdog, records usage in `RunStore`, and asks the run
//! loop (via `TurnUsageRecorded`) whether its output may still be acted on: a turn that
//! finishes during a pause is kept (the scheduler holds what it leads to), and a turn does
//! not start while the run is paused. Transient and throttled failures retry on the same
//! model per `RecoveryPolicy`; once retries are spent a failed turn is an environment fault
//! the scheduler pauses on (`TurnFailed`, carrying the step to re-run). A member moves to
//! another model on its own only with `[models].auto_failover` on.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde_json::Value;
use swarm_core::ids::{MemberName, TicketId};
use swarm_core::ports::{DomainEvent, TurnRequest, TurnStatus};
use swarm_core::scheduler::{RunState, SchedulerAction, SchedulerEvent};
use swarm_core::types::{
    MemberRecord, MemberState, ModelFamily, RoleId, SandboxPolicy, VerifierLens,
    classify_model_family,
};
use swarm_drivers::mcp::MCP_CONFIG_ENV;
use swarm_drivers::recovery::{RecoveryDecision, classify_turn_failure};
use swarm_store::MemberSessionRow;

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::model_router::{ModelChoice, RouteRequest, choice_for_reassignment, route};
use crate::prompts::{PromptInput, compose_prompt, parse_reply};
use crate::time::short_uuid;
use crate::turn_attempt::minutes;

/// Board messages (per channel) included in a non-blind prompt.
const STEERING_TAIL: usize = 5;

/// One turn to run.
#[derive(Debug, Clone)]
pub(crate) struct TurnSpec {
    pub member: MemberName,
    pub role: RoleId,
    pub lens: Option<VerifierLens>,
    pub blinded: bool,
    pub ticket_id: Option<TicketId>,
    pub workspace: PathBuf,
    pub brief: String,
    pub contract: String,
    pub avoid_family: Option<ModelFamily>,
    pub want_family: Option<ModelFamily>,
    /// The scheduler action this turn belongs to, with the inputs that run exactly this turn
    /// again: an environment-fault card re-runs it on approval.
    pub step: SchedulerAction,
}

impl TurnSpec {
    pub(crate) fn new(
        member: MemberName,
        role: RoleId,
        workspace: PathBuf,
        step: SchedulerAction,
    ) -> Self {
        Self {
            step,
            member,
            role,
            lens: None,
            blinded: false,
            ticket_id: None,
            workspace,
            brief: String::new(),
            contract: String::new(),
            avoid_family: None,
            want_family: None,
        }
    }

    /// Only spec authors and builders may write their worktree.
    const fn read_only(&self) -> bool {
        !matches!(self.role, RoleId::SpecAuthor | RoleId::Builder)
    }
}

/// What a completed turn produced.
#[derive(Debug, Clone)]
pub(crate) struct TurnReply {
    pub text: String,
    pub submission: Option<Value>,
    /// The turn's step record id (`turn-<n>`).
    pub step: String,
}

impl RunCtx {
    /// Runs `spec` to completion. `Ok(None)` means the turn produced nothing to act on: the
    /// run ended, or the turn failed and was reported to the scheduler (`TurnFailed`).
    pub(crate) async fn run_turn(&self, spec: &TurnSpec) -> Result<Option<TurnReply>, EngineError> {
        let member_lock = self.member_lock(&spec.member);
        let _serialized = member_lock.lock().await;
        let mut excluded: Vec<ModelChoice> = Vec::new();
        let mut attempts: u8 = 0;
        let mut choice: Option<ModelChoice> = None;
        let mut record: Option<MemberRecord> = None;
        loop {
            if !self.wait_while_paused().await {
                return Ok(None);
            }
            if spec.lens == Some(VerifierLens::BlindJudge) && !self.is_expected_judge(&spec.member)
            {
                return Ok(None);
            }
            // Re-route after any pause lift so a reassignment made while paused applies at once.
            let next_choice = self.route_turn(spec, &excluded)?;
            let changed = choice.as_ref().is_none_or(|c| c != &next_choice);
            if changed {
                let next_record = self.member_record(spec, &next_choice).await?;
                choice = Some(next_choice);
                record = Some(next_record);
            }
            let (Some(cur_choice), Some(cur_record)) = (&mut choice, &mut record) else {
                unreachable!("choice and record are initialized together");
            };
            let mut result = self.attempt(spec, cur_record, cur_choice).await;
            let mcp_submission = self.mcp.end_turn(&spec.member);
            // The hub accepted the agent's submission: the turn did its work, whatever its
            // closing prose looks like.
            if mcp_submission.is_some()
                && let Ok(outcome) = &mut result
                && outcome.status == TurnStatus::QuotaExhausted
            {
                outcome.status = TurnStatus::Completed;
            }
            let usage = result.as_ref().map(|o| o.usage.clone()).unwrap_or_default();
            let Some(step) = self.account(spec, cur_record, &result, usage).await? else {
                return Ok(None);
            };
            let _ = self
                .submit(SchedulerEvent::StepRecorded {
                    step: step.clone(),
                    action: spec.step.clone(),
                })
                .await;
            let Some(class) = classify_turn_failure(&result) else {
                let text = result.map(|o| o.final_text).unwrap_or_default();
                return Ok(Some(TurnReply {
                    text,
                    submission: mcp_submission,
                    step,
                }));
            };
            let decision = match self.shared.opts.recovery.decide(class, attempts) {
                RecoveryDecision::FailOver if !self.config.auto_failover => {
                    RecoveryDecision::Escalate
                }
                other => other,
            };
            match decision {
                RecoveryDecision::Retry { delay } => {
                    attempts = attempts.saturating_add(1);
                    tokio::time::sleep(delay).await;
                }
                RecoveryDecision::FailOver => {
                    excluded.push(cur_choice.clone());
                    let next = match self.route_turn(spec, &excluded) {
                        Ok(next) => next,
                        // No spare model left: the same environment fault as without
                        // failover, on the step's card.
                        Err(err) => {
                            tracing::info!(member = %spec.member, %err, "no model to fail over to");
                            self.report_turn_failure(spec, cur_record, step, &result);
                            return Ok(None);
                        }
                    };
                    cur_record.provider.clone_from(&next.provider);
                    cur_record.model.clone_from(&next.model);
                    cur_record.session_id = None;
                    *cur_choice = next;
                    attempts = 0;
                }
                RecoveryDecision::Escalate => {
                    self.report_turn_failure(spec, cur_record, step, &result);
                    return Ok(None);
                }
                RecoveryDecision::Abort => return Ok(None),
            }
        }
    }

    fn is_expected_judge(&self, judge: &MemberName) -> bool {
        self.snap()
            .council
            .is_some_and(|c| c.expected_judges.iter().any(|(m, _)| m == judge))
    }

    fn route_turn(
        &self,
        spec: &TurnSpec,
        exclude: &[ModelChoice],
    ) -> Result<ModelChoice, EngineError> {
        let snap = self.snap();
        let active = snap.active_model_reassignment(&spec.member, spec.role);
        let override_choice =
            active.map(|r| choice_for_reassignment(&self.config, &self.available, r));
        let author_override_matches = spec.role == RoleId::Verifier
            && spec.avoid_family.as_ref().is_some_and(|avoid| {
                snap.model_reassignments
                    .iter()
                    .any(|r| r.family_rule_override.is_some() && &r.family == avoid)
            });
        let override_family_rule =
            active.is_some_and(|r| r.family_rule_override.is_some()) || author_override_matches;
        let want_family = if spec.lens == Some(VerifierLens::BlindJudge) {
            snap.council
                .as_ref()
                .and_then(|c| c.expected_judges.iter().find(|(m, _)| m == &spec.member))
                .map(|(_, f)| f.clone())
                .or_else(|| spec.want_family.clone())
        } else {
            spec.want_family.clone()
        };
        let req = RouteRequest {
            role: spec.role,
            lens: spec.lens,
            blinded: spec.blinded,
            avoid_family: spec.avoid_family.as_ref(),
            want_family: want_family.as_ref(),
            exclude,
            override_choice: override_choice.as_ref(),
            override_family_rule,
        };
        route(&self.config, &self.available, &req)
    }

    /// The persisted member (keeping its warm session when the model is unchanged).
    async fn member_record(
        &self,
        spec: &TurnSpec,
        choice: &ModelChoice,
    ) -> Result<MemberRecord, EngineError> {
        let existing = self.store.get_member(&spec.member).await?.map(|r| r.record);
        let mut record = existing.unwrap_or_else(|| MemberRecord {
            name: spec.member.clone(),
            role: spec.role,
            lens: spec.lens,
            blinded: spec.blinded,
            ticket_id: None,
            provider: String::new(),
            model: String::new(),
            worktree_path: None,
            state: MemberState::Waiting,
            session_id: None,
            turns_used: 0,
        });
        if spec.blinded || record.provider != choice.provider || record.model != choice.model {
            record.session_id = None;
        }
        record.role = spec.role;
        record.lens = spec.lens;
        record.blinded = spec.blinded;
        record.ticket_id.clone_from(&spec.ticket_id);
        record.provider.clone_from(&choice.provider);
        record.model.clone_from(&choice.model);
        record.worktree_path = Some(spec.workspace.to_string_lossy().into_owned());
        Ok(record)
    }

    pub(crate) async fn prepare(
        &self,
        spec: &TurnSpec,
        record: &mut MemberRecord,
        choice: &ModelChoice,
    ) -> Result<TurnRequest, EngineError> {
        record.state = MemberState::Working;
        // Stable per member: warm ACP/Pi workers keep the MCP config they were started with.
        let existing = self.store.get_member(&spec.member).await?;
        let session_cost_usd = match (&record.session_id, &existing) {
            (Some(sid), Some(prev)) if prev.record.session_id.as_deref() == Some(sid.as_str()) => {
                prev.session_cost_usd
            }
            _ => 0.0,
        };
        let prior_session_cost_micros = record
            .session_id
            .as_ref()
            .map(|_| usd_to_micros(session_cost_usd));
        let auth_token = existing.map_or_else(|| short_uuid(32), |row| row.auth_token);
        let row = MemberSessionRow {
            record: record.clone(),
            auth_token,
            session_cost_usd,
        };
        self.store.upsert_member(&row).await?;
        self.emit(DomainEvent::MemberUpdated {
            run_id: self.run_id.clone(),
            member: record.clone(),
        })
        .await;
        let config_path = self.mcp.write_member_config(&row).await?;
        let mut env = BTreeMap::new();
        env.insert(
            MCP_CONFIG_ENV.to_owned(),
            config_path.to_string_lossy().into_owned(),
        );
        Ok(TurnRequest {
            run_id: self.run_id.clone(),
            member: spec.member.clone(),
            role: spec.role,
            lens: spec.lens,
            blinded: spec.blinded,
            driver: choice.driver,
            provider: choice.provider.clone(),
            model: choice.model.clone(),
            workspace_path: spec.workspace.to_string_lossy().into_owned(),
            command: choice.command.clone(),
            env,
            prompt: self.turn_prompt(spec).await?,
            session_id: record.session_id.clone(),
            prior_session_cost_micros,
            sandbox: self.turn_sandbox(spec).await?,
            inactivity_timeout: minutes(self.config.budget.turn_inactivity_minutes)
                .or(Some(self.shared.opts.turn_inactivity_timeout))
                .filter(|limit| !limit.is_zero()),
        })
    }

    async fn turn_prompt(&self, spec: &TurnSpec) -> Result<String, EngineError> {
        let mut brief = spec.brief.clone();
        if !spec.blinded {
            let mut steering = Vec::new();
            for channel in ["all", spec.member.as_str()] {
                let msgs = self.store.list_messages(Some(channel), None).await?;
                let skip = msgs.len().saturating_sub(STEERING_TAIL);
                steering.extend(msgs.into_iter().skip(skip));
            }
            if !steering.is_empty() {
                brief.push_str("\n\n## Board / owner steering\n");
                for m in steering {
                    let _ = writeln!(brief, "- [{}] @{}: {}", m.channel, m.sender, m.body);
                }
            }
        }
        Ok(compose_prompt(&PromptInput {
            role: spec.role,
            lens: spec.lens,
            rules: &self.rules,
            jig_hints: &self.jig_hints,
            brief: &brief,
            contract: &spec.contract,
        }))
    }

    /// `<worktree>/.git`, hub secrets (all MCP configs included), user credentials and every
    /// other run's workspaces are always unreadable, except the member's own MCP config; a
    /// blind turn also loses the repo, its git dir, every run dir of the repo and `run.db`.
    /// The policy changes only when another run's workspace appears, so warm workers keyed
    /// by it usually survive.
    async fn turn_sandbox(&self, spec: &TurnSpec) -> Result<SandboxPolicy, EngineError> {
        let read_only = spec.read_only();
        let layout = &self.shared.opts.workspace_root;
        let keep = [
            layout.run_dir(&self.repo_id, &self.run_id),
            layout.blind_export_dir(&self.repo_id, &self.run_id),
            spec.workspace.clone(),
        ];
        let keep: Vec<&Path> = keep.iter().map(PathBuf::as_path).collect();
        let mut denied = vec![spec.workspace.join(".git")];
        let siblings = swarm_sandbox::sibling_workspace_dirs(layout.path(), &keep);
        denied.extend(siblings.into_iter().map(PathBuf::from));
        if spec.blinded {
            let repo = self.repo_path();
            denied.push(repo.to_path_buf());
            if let Some(common) = crate::gitx::git_common_dir(repo).await? {
                denied.push(common);
            }
            denied.push(layout.repo_dir(&self.repo_id));
        }
        let mut denied: Vec<String> = denied
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        denied.extend(self.hub_secret_paths());
        let own_config = self.mcp.config_path(&spec.member);
        Ok(SandboxPolicy {
            mode: self.config.sandbox_mode,
            read_only,
            writable_worktree: spec.workspace.to_string_lossy().into_owned(),
            extra_writable_caches: if read_only {
                Vec::new()
            } else {
                self.config.extra_writable_caches.clone()
            },
            denied_read_paths: denied,
            allowed_read_paths: vec![own_config.to_string_lossy().into_owned()],
            writable_session_dirs: Vec::new(),
        })
    }

    /// [`Self::run_turn`] and parse its reply as `T`; a reply that does not parse gets one
    /// corrective turn that quotes the problem. A second unusable reply did not do the step
    /// (often a provider notice the driver did not recognise): it goes to the scheduler as a
    /// failed turn, so the step's card quotes the reply and approving re-runs the step.
    pub(crate) async fn run_turn_parsed<T: DeserializeOwned>(
        &self,
        spec: &TurnSpec,
    ) -> Result<Option<T>, EngineError> {
        let Some(reply) = self.run_turn(spec).await? else {
            return Ok(None);
        };
        let err = match parse_reply(reply.submission.as_ref(), &reply.text) {
            Ok(parsed) => return Ok(Some(parsed)),
            Err(err) => err,
        };
        let mut retry = spec.clone();
        let _ = write!(
            retry.brief,
            "\n\n## Your previous reply was rejected\n{err}\nAnswer again, exactly as the reply \
             contract below says.\n"
        );
        let Some(reply) = self.run_turn(&retry).await? else {
            return Ok(None);
        };
        match parse_reply(reply.submission.as_ref(), &reply.text) {
            Ok(parsed) => Ok(Some(parsed)),
            Err(err) => {
                let record = self.store.get_member(&spec.member).await?;
                let model = record.map_or_else(String::new, |r| {
                    format!("{}/{}", r.record.provider, r.record.model)
                });
                let reason = format!("the reply did not follow the reply contract: {err}");
                self.report_failed_reply(spec, model, reply.step, &reason, &reply.text);
                Ok(None)
            }
        }
    }

    /// Waits while the run is paused (a turn never starts during a pause); `false` once the
    /// run has ended.
    async fn wait_while_paused(&self) -> bool {
        let mut state = self.state.subscribe();
        match state.wait_for(|s| *s != RunState::Paused).await.map(|s| *s) {
            Ok(s) => !s.is_terminal(),
            Err(_closed) => false,
        }
    }

    /// The model family a member last ran on (for cross-family review).
    pub(crate) async fn member_family(
        &self,
        member: &MemberName,
    ) -> Result<Option<ModelFamily>, EngineError> {
        Ok(self
            .store
            .get_member(member)
            .await?
            .map(|r| classify_model_family(&r.record.provider, &r.record.model)))
    }
}

fn usd_to_micros(usd: f64) -> u64 {
    if !usd.is_finite() || usd <= 0.0 {
        return 0;
    }
    let scaled = (usd * 1_000_000.0).round();
    format!("{scaled:.0}").parse::<u64>().unwrap_or(u64::MAX)
}
