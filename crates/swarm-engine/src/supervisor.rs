//! `ActorSupervisor`: parked members cost nothing; a turn runs as a Tokio task on demand.
//!
//! Each turn persists the member row (warm `session_id`, a stable MCP token that only works
//! while the member's turn runs), runs under a
//! strict `SandboxPolicy` with a stall watchdog, records usage in `RunStore`, and asks the run
//! loop (via `TurnUsageRecorded`) whether its output may still be acted on: a turn that ends
//! after a budget or owner pause is parked and re-dispatched, warm, on resume. Transient
//! failures retry and quota failures fail over per `RecoveryPolicy`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::Value;
use swarm_core::ids::{MemberName, TicketId};
use swarm_core::ports::{DomainEvent, TurnOutcome, TurnRequest, TurnStatus, tail};
use swarm_core::types::{
    MemberRecord, MemberState, ModelFamily, RoleId, SandboxPolicy, UsageMetrics, VerifierLens,
    classify_model_family,
};
use swarm_drivers::DriverError;
use swarm_drivers::mcp::MCP_CONFIG_ENV;
use swarm_drivers::recovery::{RecoveryDecision, classify_turn_failure};
use swarm_store::{MemberSessionRow, TurnUsageRow};
use tokio::sync::oneshot;

use crate::context::{Msg, RunCtx};
use crate::error::EngineError;
use crate::model_router::{ModelChoice, RouteRequest, route};
use crate::prompts::{PromptInput, compose_prompt, parse_reply};
use crate::time::{now_utc, short_uuid};

/// Extra time past the driver's own deadline before the watchdog gives up on it.
const WATCHDOG_GRACE: Duration = Duration::from_secs(30);
/// Bytes of a turn's final text kept in its record (the tail: the report ends there).
const TURN_TEXT_BYTES: usize = 32 * 1024;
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
}

impl TurnSpec {
    pub(crate) fn new(member: MemberName, role: RoleId, workspace: PathBuf) -> Self {
        Self {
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
}

impl RunCtx {
    /// Runs `spec` to completion. `Ok(None)` means the turn was parked (run paused, stopped or
    /// cancelled) and its output must not be acted on.
    pub(crate) async fn run_turn(&self, spec: &TurnSpec) -> Result<Option<TurnReply>, EngineError> {
        let member_lock = self.member_lock(&spec.member);
        let _serialized = member_lock.lock().await;
        let mut excluded: Vec<ModelChoice> = Vec::new();
        let mut choice = self.route_turn(spec, &excluded)?;
        let mut record = self.member_record(spec, &choice).await?;
        let mut attempts: u8 = 0;
        loop {
            let result = self.attempt(spec, &mut record, &choice).await;
            let mcp_submission = self.mcp.end_turn(&spec.member);
            let usage = result.as_ref().map(|o| o.usage.clone()).unwrap_or_default();
            if !self.account(spec, &mut record, &result, usage).await? {
                return Ok(None);
            }
            let Some(class) = classify_turn_failure(&result) else {
                let text = result.map(|o| o.final_text).unwrap_or_default();
                return Ok(Some(TurnReply {
                    text,
                    submission: mcp_submission,
                }));
            };
            match self.shared.opts.recovery.decide(class, attempts) {
                RecoveryDecision::Retry { delay } => {
                    attempts = attempts.saturating_add(1);
                    tokio::time::sleep(delay).await;
                }
                RecoveryDecision::FailOver => {
                    excluded.push(choice.clone());
                    choice = self.route_turn(spec, &excluded).map_err(|e| {
                        EngineError::InvalidInput(format!("@{} cannot fail over: {e}", spec.member))
                    })?;
                    record.provider.clone_from(&choice.provider);
                    record.model.clone_from(&choice.model);
                    record.session_id = None;
                    attempts = 0;
                }
                RecoveryDecision::Escalate => return Err(turn_failure(spec, result)),
                RecoveryDecision::Abort => return Ok(None),
            }
        }
    }

    fn route_turn(
        &self,
        spec: &TurnSpec,
        exclude: &[ModelChoice],
    ) -> Result<ModelChoice, EngineError> {
        let req = RouteRequest {
            role: spec.role,
            lens: spec.lens,
            blinded: spec.blinded,
            avoid_family: spec.avoid_family.as_ref(),
            want_family: spec.want_family.as_ref(),
            exclude,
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
        if record.provider != choice.provider || record.model != choice.model {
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

    /// One driver call with the member's MCP config and the stall watchdog.
    async fn attempt(
        &self,
        spec: &TurnSpec,
        record: &mut MemberRecord,
        choice: &ModelChoice,
    ) -> Result<TurnOutcome, DriverError> {
        let prepared = self.prepare(spec, record, choice).await;
        let request = match prepared {
            Ok(r) => r,
            Err(err) => return Err(DriverError::SpawnFailed(err.to_string())),
        };
        self.mcp.begin_turn(&spec.member);
        let timeout = self.shared.opts.turn_timeout;
        let call = self
            .shared
            .driver
            .execute_turn(&request, timeout, self.cancel.subscribe());
        match tokio::time::timeout(timeout.saturating_add(WATCHDOG_GRACE), call).await {
            Ok(result) => result,
            Err(_elapsed) => Ok(TurnOutcome {
                session_id: request.session_id.clone(),
                final_text: String::new(),
                status: TurnStatus::TimedOut,
                usage: UsageMetrics::default(),
            }),
        }
    }

    async fn prepare(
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
    /// corrective turn that quotes the problem.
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
        parse_reply(reply.submission.as_ref(), &reply.text).map(Some)
    }

    /// Records the attempt and asks the loop whether to act on it (`false` = parked).
    async fn account(
        &self,
        spec: &TurnSpec,
        record: &mut MemberRecord,
        result: &Result<TurnOutcome, DriverError>,
        usage: UsageMetrics,
    ) -> Result<bool, EngineError> {
        let previous_session_id = record.session_id.clone();
        record.turns_used = record.turns_used.saturating_add(1);
        record.state = MemberState::Waiting;
        if let Ok(outcome) = result
            && outcome.session_id.is_some()
        {
            record.session_id.clone_from(&outcome.session_id);
        }
        let existing = self.store.get_member(&spec.member).await?;
        let prev_cost = existing.as_ref().map_or(0.0, |r| r.session_cost_usd);
        let token = existing.map_or_else(|| short_uuid(32), |r| r.auth_token);
        let turn_cost = usage
            .cost_usd
            .filter(|c| c.is_finite() && *c > 0.0)
            .unwrap_or(0.0);
        let session_cost_usd = if record.session_id.is_none() {
            0.0
        } else if record.session_id == previous_session_id {
            prev_cost + turn_cost
        } else {
            turn_cost
        };
        let row = MemberSessionRow {
            record: record.clone(),
            auth_token: token,
            session_cost_usd,
        };
        self.store.upsert_member(&row).await?;
        let (outcome, text) = match result {
            Ok(o) => (o.status.clone(), tail(&o.final_text, TURN_TEXT_BYTES)),
            Err(e) => (TurnStatus::Failed(e.to_string()), ""),
        };
        self.store
            .record_turn_usage(&TurnUsageRow {
                member: spec.member.clone(),
                role: Some(spec.role),
                ticket_id: spec.ticket_id.clone(),
                provider: record.provider.clone(),
                model: record.model.clone(),
                usage: usage.clone(),
                outcome,
                final_text: text.to_owned(),
                created_at_utc: now_utc(),
            })
            .await?;
        for event in [
            DomainEvent::MemberUpdated {
                run_id: self.run_id.clone(),
                member: record.clone(),
            },
            DomainEvent::UsageRecorded {
                run_id: self.run_id.clone(),
                member: spec.member.clone(),
                usage: usage.clone(),
            },
        ] {
            self.emit(event).await;
        }
        let (reply, verdict) = oneshot::channel();
        let msg = Msg::TurnDone {
            member: spec.member.clone(),
            usage,
            turns: record.turns_used,
            reply,
        };
        if self.tx.send(msg).is_err() {
            return Ok(false);
        }
        Ok(verdict.await.unwrap_or(false))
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

fn turn_failure(spec: &TurnSpec, result: Result<TurnOutcome, DriverError>) -> EngineError {
    match result {
        Err(err) => err.into(),
        Ok(outcome) => EngineError::Driver(DriverError::Protocol(format!(
            "@{} turn ended {:?}",
            spec.member, outcome.status
        ))),
    }
}
