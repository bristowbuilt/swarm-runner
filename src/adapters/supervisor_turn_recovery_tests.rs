use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::watch;

use super::super::{ActorSpawn, run_member_loop_with_policy};
use super::{TurnRecoveryPolicy, await_turn_with_idle_timeout};
use crate::adapters::broker::{AddWorkerParams, AddedWorker, SwarmBroker};
use crate::adapters::drivers::{
    ActivityEvent, BoxTurnFuture, BoxUnitFuture, TurnExecutor, TurnOutcome, TurnRequest,
};
use crate::adapters::provider::ProviderError;
use crate::core::providers::{Billing, ModelsConfig, RoleModelTarget};
use crate::core::types::{MemberName, MemberState, RoleId, Seq, WorkspaceMode};

const TEST_POLICY: TurnRecoveryPolicy = TurnRecoveryPolicy {
    idle_timeout: Duration::from_millis(200),
    retry_backoff: Duration::from_millis(10),
    rate_limit_backoff: Duration::from_millis(10),
    max_rate_limit_retries: 3,
};

/// What the fake provider does on one turn.
enum Step {
    Fail(&'static str),
    QuotaExhausted,
    /// Never yields and never reports activity, like a hung provider process.
    Hang,
    /// Posts to the board (as if it committed and reported), then the stream drops.
    PostThenFail(&'static str),
    /// Succeeds like the default step but returns this session id.
    SucceedWithSession(&'static str),
    /// Streams an activity heartbeat every `every` for `total`, then succeeds.
    Busy {
        total: Duration,
        every: Duration,
    },
    /// Sits inside one MCP tool call for `total` (heartbeat guard held), then succeeds.
    InToolCall {
        total: Duration,
    },
}

/// What one turn request carried.
#[derive(Debug, Clone)]
struct Seen {
    driver: String,
    command: Vec<String>,
    message: String,
    resume: Option<String>,
    billing: Option<Billing>,
}

/// Fake executor that plays `steps` in order; once they run out every turn posts `[done]`.
struct ScriptedExecutor {
    broker: Arc<SwarmBroker>,
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<(String, String)>>,
    seen: Mutex<Vec<Seen>>,
    releases: AtomicUsize,
    hung_turn_dropped: Arc<AtomicBool>,
}

struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl ScriptedExecutor {
    fn new(broker: &Arc<SwarmBroker>, steps: Vec<Step>) -> Self {
        Self {
            broker: Arc::clone(broker),
            steps: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
            seen: Mutex::new(Vec::new()),
            releases: AtomicUsize::new(0),
            hung_turn_dropped: Arc::new(AtomicBool::new(false)),
        }
    }

    fn turns(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn finish(&self, req: &TurnRequest, session_id: Option<String>) -> TurnOutcome {
        self.broker
            .post_message(&req.member, Some("main"), "@coordinator [done] finished")
            .unwrap();
        TurnOutcome {
            session_id,
            final_text: "end_turn".to_owned(),
            quota_exhausted: false,
        }
    }
}

impl TurnExecutor for ScriptedExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        self.requests
            .lock()
            .unwrap()
            .push((req.model.clone(), req.driver.clone()));
        self.seen.lock().unwrap().push(Seen {
            driver: req.driver.clone(),
            command: req.acp_command.clone(),
            message: req.user_message.clone(),
            resume: req.resume_session_id.clone(),
            billing: req.billing,
        });
        let step = self.steps.lock().unwrap().pop_front();
        let member = req.member.to_string();
        Box::pin(async move {
            match step {
                Some(Step::Fail(reason)) => Err(ProviderError::Transport {
                    member,
                    reason: reason.to_owned(),
                }),
                Some(Step::QuotaExhausted) => Err(ProviderError::QuotaExhausted {
                    member,
                    model: req.model,
                }),
                Some(Step::Hang) => {
                    let _guard = SetOnDrop(Arc::clone(&self.hung_turn_dropped));
                    std::future::pending().await
                }
                Some(Step::PostThenFail(reason)) => {
                    self.broker
                        .post_message(&req.member, Some("main"), "[fyi] committed the change")
                        .unwrap();
                    Err(ProviderError::Transport {
                        member,
                        reason: reason.to_owned(),
                    })
                }
                Some(Step::SucceedWithSession(sid)) => Ok(self.finish(&req, Some(sid.to_owned()))),
                Some(Step::Busy { total, every }) => {
                    let end = tokio::time::Instant::now() + total;
                    while tokio::time::Instant::now() < end {
                        if let Some(tx) = &req.activity_tx {
                            let _ = tx.send(ActivityEvent {
                                kind: "tool".to_owned(),
                                summary: "cargo test".to_owned(),
                            });
                        }
                        tokio::time::sleep(every).await;
                    }
                    Ok(self.finish(&req, None))
                }
                Some(Step::InToolCall { total }) => {
                    let guard = self.broker.tool_call_heartbeat_every(
                        &req.member,
                        Duration::from_millis(40),
                        Duration::from_secs(60),
                    );
                    tokio::time::sleep(total).await;
                    drop(guard);
                    Ok(self.finish(&req, None))
                }
                None => Ok(self.finish(&req, None)),
            }
        })
    }

    fn release_worker<'a>(
        &'a self,
        _run_dir: &'a Path,
        _member: &'a MemberName,
    ) -> BoxUnitFuture<'a> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

fn open_broker(tmp: &TempDir) -> Arc<SwarmBroker> {
    open_broker_with(tmp, ModelsConfig::default())
}

fn open_broker_with(tmp: &TempDir, cfg: ModelsConfig) -> Arc<SwarmBroker> {
    let (broker, _token) = SwarmBroker::open_in_memory_with_models_config(
        tmp.path().to_path_buf(),
        tmp.path().to_path_buf(),
        cfg,
    )
    .unwrap();
    Arc::new(broker)
}

fn add_builder(broker: &SwarmBroker) -> AddedWorker {
    broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "builder-1".to_owned(),
                role: RoleId::Builder,
                brief: "Implement the feature".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: Vec::new(),
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .unwrap()
}

const ASSIGNMENT: &str = "Your assignment: implement the feature";

/// A running actor loop; `stop` shuts it down and waits for it to exit.
struct RunningActor {
    shutdown_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl RunningActor {
    async fn stop(self) {
        self.shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), self.handle)
            .await
            .expect("actor loop exits on shutdown")
            .unwrap();
    }
}

fn spawn_actor(
    broker: &Arc<SwarmBroker>,
    executor: &Arc<ScriptedExecutor>,
    name: &MemberName,
    role: RoleId,
    model: &str,
    initial_cursor: Seq,
) -> RunningActor {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let ctx = ActorSpawn {
        broker: Arc::clone(broker),
        name: name.clone(),
        role,
        model: model.to_owned(),
        driver_override: None,
        workspace_path: broker.repo_root().to_path_buf(),
        mcp_url: String::new(),
        mcp_token: String::new(),
        initial_message: Some(ASSIGNMENT.to_owned()),
        initial_cursor,
        fork_from: None,
        sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        shutdown_rx,
    };
    let handle = tokio::spawn(run_member_loop_with_policy(
        Arc::clone(executor),
        ctx,
        TEST_POLICY,
    ));
    RunningActor {
        shutdown_tx,
        handle,
    }
}

async fn wait_until(done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !done() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Runs the builder's actor loop until `done` holds (or 5 s pass), then shuts it down.
async fn run_builder_until(
    broker: &Arc<SwarmBroker>,
    executor: &Arc<ScriptedExecutor>,
    added: &AddedWorker,
    done: impl Fn() -> bool,
) {
    let actor = spawn_actor(
        broker,
        executor,
        &added.name,
        added.role,
        &added.model,
        added.brief_seq,
    );
    wait_until(done).await;
    actor.stop().await;
}

fn posts_containing(broker: &SwarmBroker, needle: &str) -> usize {
    broker
        .read_board(&MemberName::coordinator(), Seq::ZERO, Some("*"), 200)
        .unwrap()
        .iter()
        .filter(|p| p.text.contains(needle))
        .count()
}

fn builder_record(broker: &SwarmBroker, name: &MemberName) -> crate::core::board::MemberRecord {
    broker
        .list_members()
        .unwrap()
        .into_iter()
        .find(|m| &m.name == name)
        .unwrap()
}

#[test]
fn premature_park_diagnosis_does_not_panic_on_multibyte_posts() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let before = broker.latest_seq().unwrap();
    broker
        .post_message(&added.name, Some("main"), "🎉🎉 tests pass")
        .unwrap();
    broker.post_message(&added.name, Some("main"), "é").unwrap();

    // A non-[fyi] post means the worker did not park on progress-only chatter.
    assert_eq!(
        broker.diagnose_premature_park(&added.name, before, true),
        None
    );
    // The store lock was not poisoned by a panic, so the broker still works.
    assert!(broker.list_members().is_ok());
}

#[tokio::test]
async fn hung_turn_is_ended_by_idle_timeout_and_escalated_to_coordinator() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let executor = Arc::new(ScriptedExecutor::new(&broker, vec![Step::Hang]));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "turn error") > 0
    })
    .await;

    assert_eq!(executor.turns(), 1, "an idle timeout is not retried");
    assert!(
        executor.hung_turn_dropped.load(Ordering::SeqCst),
        "the hung turn future (and its provider process) must be dropped"
    );
    assert!(
        executor.releases.load(Ordering::SeqCst) >= 1,
        "warm-pool entry must be released"
    );
    assert_eq!(posts_containing(&broker, "@coordinator turn error"), 1);
    assert_eq!(posts_containing(&broker, "idle timeout"), 1);
    let rec = builder_record(&broker, &added.name);
    assert_eq!(rec.state, MemberState::Waiting);
    assert!(rec.last_error.is_some_and(|e| e.contains("idle timeout")));
}

#[tokio::test]
async fn transient_turn_error_is_retried_once_without_bothering_coordinator() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![Step::Fail("connection reset by peer")],
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    assert_eq!(executor.turns(), 2);
    assert_eq!(posts_containing(&broker, "turn error"), 0);
}

#[tokio::test]
async fn second_consecutive_turn_error_still_escalates_to_coordinator() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![
            Step::Fail("connection reset by peer"),
            Step::Fail("connection reset by peer"),
        ],
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "turn error") > 0
    })
    .await;

    assert_eq!(executor.turns(), 2);
    assert_eq!(posts_containing(&broker, "@coordinator turn error"), 1);
    assert_eq!(
        builder_record(&broker, &added.name).state,
        MemberState::Waiting
    );
}

#[tokio::test]
async fn rate_limited_turn_retries_on_the_same_model() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![
            Step::Fail("HTTP 429 Too Many Requests"),
            Step::Fail("API Error: 529 overloaded_error"),
        ],
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    let requests = executor.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|(model, _)| model == &added.model));
    assert_eq!(builder_record(&broker, &added.name).model, added.model);
    assert_eq!(posts_containing(&broker, "turn error"), 0);
    assert_eq!(posts_containing(&broker, "[quota]"), 0);
}

#[tokio::test]
async fn quota_exhaustion_fails_over_to_next_model_on_its_own_driver() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    // Default config: builder runs `neon` on the `acp` driver; the failover chain is
    // neon -> opus -> sonnet, and `opus` is configured on the `claude` driver.
    assert_eq!(added.model, "neon");
    // A quota error is retried on the same model like a rate limit (3 retries) first.
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        (0..4).map(|_| Step::QuotaExhausted).collect(),
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    let requests = executor.requests.lock().unwrap().clone();
    let neon = ("neon".to_owned(), "acp".to_owned());
    assert_eq!(
        requests,
        vec![
            neon.clone(),
            neon.clone(),
            neon.clone(),
            neon,
            ("opus".to_owned(), "claude".to_owned()),
        ]
    );
    assert_eq!(builder_record(&broker, &added.name).model, "opus");
}

/// A builder on Claude Code's subscription that falls back to the same model on the API key,
/// then to pi.
fn per_role_fallback_config() -> ModelsConfig {
    let target = |driver: &str, model: &str, billing| RoleModelTarget {
        driver: driver.to_owned(),
        provider: driver.to_owned(),
        model: model.to_owned(),
        command: Vec::new(),
        reasoning_effort: None,
        billing,
        fallbacks: Vec::new(),
    };
    let mut builder = target("claude", "opus", Some(Billing::Subscription));
    builder.fallbacks = vec![
        target("claude", "opus", Some(Billing::ApiKey)),
        target("pi", "deepseek/deepseek-v4-pro", None),
    ];
    let mut cfg = ModelsConfig::default();
    cfg.roles.insert("builder".to_owned(), builder);
    cfg
}

#[tokio::test]
async fn quota_exhaustion_walks_the_role_fallback_list_with_tool_and_billing() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker_with(&tmp, per_role_fallback_config());
    let added = add_builder(&broker);
    assert_eq!(added.model, "opus");
    // Each entry is retried 3 times before moving on; the role's list replaces the global chain.
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        (0..8).map(|_| Step::QuotaExhausted).collect(),
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    let models: Vec<String> = executor
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(model, _)| model.clone())
        .collect();
    let mut runs: Vec<(String, String, Option<Billing>)> = executor
        .seen()
        .into_iter()
        .zip(models)
        .map(|(seen, model)| (model, seen.driver, seen.billing))
        .collect();
    runs.dedup();
    assert_eq!(
        runs,
        vec![
            (
                "opus".to_owned(),
                "claude".to_owned(),
                Some(Billing::Subscription)
            ),
            (
                "opus".to_owned(),
                "claude".to_owned(),
                Some(Billing::ApiKey)
            ),
            ("deepseek/deepseek-v4-pro".to_owned(), "pi".to_owned(), None),
        ]
    );
    assert_eq!(
        builder_record(&broker, &added.name).model,
        "deepseek/deepseek-v4-pro"
    );
    assert_eq!(posts_containing(&broker, "[quota]"), 0);
}

#[test]
fn the_coordinator_cannot_switch_a_member_to_a_model_its_tool_cannot_run() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = per_role_fallback_config();
    cfg.roles.get_mut("builder").unwrap().fallbacks.clear();
    let broker = open_broker_with(&tmp, cfg);
    let added = add_builder(&broker);
    broker
        .set_member_state(&added.name, MemberState::Waiting, None)
        .unwrap();
    let err = broker
        .switch_model(
            &MemberName::coordinator(),
            Some("builder-1"),
            "openai/gpt-5",
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a Claude model"), "{err}");
    assert_eq!(builder_record(&broker, &added.name).model, "opus");
    // A model a configured target names on another tool is still allowed: it runs there.
    broker
        .switch_model(&MemberName::coordinator(), Some("builder-1"), "neon")
        .unwrap();
}

#[tokio::test]
async fn brief_quota_error_retries_on_the_same_model_without_failover() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    // Gemini's per-minute throttle reads like quota exhaustion; it clears on the next attempt.
    let executor = Arc::new(ScriptedExecutor::new(&broker, vec![Step::QuotaExhausted]));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    let requests = executor.requests.lock().unwrap().clone();
    assert_eq!(
        requests,
        vec![
            ("neon".to_owned(), "acp".to_owned()),
            ("neon".to_owned(), "acp".to_owned()),
        ]
    );
    assert_eq!(builder_record(&broker, &added.name).model, "neon");
    assert_eq!(posts_containing(&broker, "[quota]"), 0);
}

#[test]
fn retry_policy_backs_off_rate_limits_and_retries_other_errors_once() {
    let transport = |reason: &str| ProviderError::Transport {
        member: "builder-1".to_owned(),
        reason: reason.to_owned(),
    };
    let policy = TurnRecoveryPolicy {
        idle_timeout: Duration::from_secs(60),
        retry_backoff: Duration::from_secs(2),
        rate_limit_backoff: Duration::from_secs(15),
        max_rate_limit_retries: 3,
    };
    let rate_limited = transport("HTTP 429 Too Many Requests");
    assert_eq!(
        policy.retry_delay(&rate_limited, false, 0),
        Some(Duration::from_secs(15))
    );
    assert_eq!(
        policy.retry_delay(&rate_limited, false, 2),
        Some(Duration::from_secs(60))
    );
    assert_eq!(policy.retry_delay(&rate_limited, false, 3), None);

    let other = transport("connection reset");
    assert_eq!(
        policy.retry_delay(&other, false, 0),
        Some(Duration::from_secs(2))
    );
    assert_eq!(policy.retry_delay(&other, false, 1), None);
    assert_eq!(policy.retry_delay(&other, true, 0), None);

    let quota = ProviderError::QuotaExhausted {
        member: "builder-1".to_owned(),
        model: "neon".to_owned(),
    };
    assert_eq!(
        policy.retry_delay(&quota, false, 0),
        Some(Duration::from_secs(15)),
        "a quota error backs off on the same model first"
    );
    assert_eq!(
        policy.retry_delay(&quota, false, 2),
        Some(Duration::from_secs(60))
    );
    assert_eq!(
        policy.retry_delay(&quota, false, 3),
        None,
        "then fails over"
    );

    // neon's stream closing on a quota 429 arrives as a transport error with the stderr tail.
    let closed = transport("agent closed the stream (stderr: 429 RESOURCE_EXHAUSTED check quota)");
    assert_eq!(
        policy.retry_delay(&closed, false, 1),
        Some(Duration::from_secs(30)),
        "backs off like a rate limit instead of one quick retry"
    );
}

#[tokio::test]
async fn failed_turn_that_already_posted_is_retried_with_a_recovery_message() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![Step::PostThenFail("stream closed")],
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    let seen = executor.seen();
    assert_eq!(seen.len(), 2, "one automatic retry: {seen:?}");
    assert_eq!(seen[0].message, ASSIGNMENT);
    let retry = &seen[1].message;
    assert_ne!(retry, ASSIGNMENT, "must not blindly resend the assignment");
    assert!(retry.contains("interrupted by an error"), "{retry}");
    assert!(
        retry.contains("git status") && retry.contains("git log"),
        "{retry}"
    );
    assert!(retry.contains("read_board"), "{retry}");
    assert!(
        retry.contains(ASSIGNMENT),
        "a new session gets the original assignment for reference: {retry}"
    );
    assert_eq!(posts_containing(&broker, "turn error"), 0);
}

#[tokio::test]
async fn failed_turn_with_no_activity_is_retried_with_the_original_message() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![Step::Fail("connection reset by peer")],
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    let seen = executor.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].message, ASSIGNMENT);
    assert_eq!(
        seen[1].message, ASSIGNMENT,
        "a failed attempt that did nothing gets the original message unchanged"
    );
}

#[tokio::test]
async fn heartbeats_extend_the_idle_timeout() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    // 700 ms in total, more than three idle timeouts (200 ms), with a heartbeat every 50 ms.
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![Step::Busy {
            total: Duration::from_millis(700),
            every: Duration::from_millis(50),
        }],
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    assert_eq!(executor.turns(), 1, "a busy turn is not killed or retried");
    assert_eq!(posts_containing(&broker, "idle timeout"), 0);
    assert_eq!(posts_containing(&broker, "[done] finished"), 1);
}

#[tokio::test]
async fn long_mcp_tool_call_is_not_mistaken_for_a_hung_turn() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    // One silent 700 ms tool call (like `run_check`), longer than the 200 ms idle timeout.
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![Step::InToolCall {
            total: Duration::from_millis(700),
        }],
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    assert_eq!(executor.turns(), 1);
    assert_eq!(posts_containing(&broker, "idle timeout"), 0);
}

#[tokio::test]
async fn huge_idle_timeout_does_not_panic() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let out = await_turn_with_idle_timeout(&broker, &added.name, Duration::MAX, async { 7 }).await;
    assert_eq!(out, Some(7));
}

#[tokio::test]
async fn coordinator_is_woken_after_its_own_turn_error() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let coordinator = MemberName::coordinator();
    let model = builder_record(&broker, &coordinator).model;
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![
            Step::Fail("connection reset by peer"),
            Step::Fail("connection reset by peer"),
        ],
    ));
    let actor = spawn_actor(
        &broker,
        &executor,
        &coordinator,
        RoleId::Coordinator,
        &model,
        Seq::ZERO,
    );
    wait_until(|| posts_containing(&broker, "[done] finished") > 0).await;
    actor.stop().await;

    let seen = executor.seen();
    assert_eq!(
        seen.len(),
        3,
        "fail, retry fails and escalates, self-wake: {seen:?}"
    );
    assert_eq!(posts_containing(&broker, "@coordinator turn error"), 1);
    assert!(
        seen[2]
            .message
            .contains("previous turn ended with an error"),
        "{}",
        seen[2].message
    );
}

#[tokio::test]
async fn two_hop_failover_stays_on_a_driver_that_serves_the_model() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    // Default config: neon on `acp`, opus on `claude`, failover neon -> opus -> sonnet, and no
    // target names `sonnet`.
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        (0..8).map(|_| Step::QuotaExhausted).collect(),
    ));

    run_builder_until(&broker, &executor, &added, || {
        posts_containing(&broker, "[done] finished") > 0
    })
    .await;

    let mut requests = executor.requests.lock().unwrap().clone();
    requests.dedup();
    assert_eq!(
        requests,
        vec![
            ("neon".to_owned(), "acp".to_owned()),
            ("opus".to_owned(), "claude".to_owned()),
            ("sonnet".to_owned(), "claude".to_owned()),
        ]
    );
    assert_eq!(builder_record(&broker, &added.name).model, "sonnet");
}

#[tokio::test]
async fn switching_to_another_harness_on_the_same_driver_drops_the_session() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = ModelsConfig::default();
    cfg.defaults.command = vec!["agy".to_owned(), "acp".to_owned()];
    cfg.roles.insert(
        "builder".to_owned(),
        RoleModelTarget {
            driver: "acp".to_owned(),
            provider: "antigravity".to_owned(),
            model: "neon".to_owned(),
            command: vec!["agy".to_owned(), "acp".to_owned()],
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        },
    );
    cfg.roles.insert(
        "spec_author".to_owned(),
        RoleModelTarget {
            driver: "acp".to_owned(),
            provider: "gemini".to_owned(),
            model: "gemini-pro".to_owned(),
            command: vec!["gemini".to_owned(), "--experimental-acp".to_owned()],
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        },
    );
    let broker = open_broker_with(&tmp, cfg);
    let added = add_builder(&broker);
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![Step::SucceedWithSession("agy-session-1")],
    ));
    let actor = spawn_actor(
        &broker,
        &executor,
        &added.name,
        added.role,
        &added.model,
        added.brief_seq,
    );
    wait_until(|| executor.turns() == 1 && posts_containing(&broker, "[done] finished") == 1).await;
    let releases_before = executor.releases.load(Ordering::SeqCst);

    broker
        .switch_model(&MemberName::coordinator(), Some("builder-1"), "gemini-pro")
        .unwrap();
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "@builder-1 next step",
        )
        .unwrap();
    wait_until(|| posts_containing(&broker, "[done] finished") == 2).await;
    actor.stop().await;

    let seen = executor.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(seen[0].command, vec!["agy", "acp"]);
    assert_eq!(seen[1].driver, "acp");
    assert_eq!(seen[1].command, vec!["gemini", "--experimental-acp"]);
    assert_eq!(
        seen[1].resume, None,
        "a session from one harness is not resumed on another"
    );
    assert!(
        executor.releases.load(Ordering::SeqCst) > releases_before,
        "the old harness's warm process is released"
    );
}

#[test]
fn retry_policy_ignores_member_names_and_never_backs_off_spawn_failures() {
    let policy = TurnRecoveryPolicy {
        idle_timeout: Duration::from_secs(60),
        retry_backoff: Duration::from_secs(2),
        rate_limit_backoff: Duration::from_secs(15),
        max_rate_limit_retries: 3,
    };
    let named_429 = ProviderError::Transport {
        member: "builder-429".to_owned(),
        reason: "stream closed (stderr: panicked at src/foo.rs:429:7)".to_owned(),
    };
    assert_eq!(
        policy.retry_delay(&named_429, false, 0),
        Some(Duration::from_secs(2))
    );
    assert_eq!(policy.retry_delay(&named_429, false, 1), None);

    let spawn = ProviderError::SpawnFailed {
        member: "builder-1".to_owned(),
        reason: "HTTP 429 rate limit while authenticating".to_owned(),
    };
    assert_eq!(
        policy.retry_delay(&spawn, false, 0),
        Some(Duration::from_secs(2))
    );
    assert_eq!(policy.retry_delay(&spawn, false, 1), None);
}

fn spawn_coordinator(
    broker: &Arc<SwarmBroker>,
    executor: &Arc<ScriptedExecutor>,
    model: &str,
) -> RunningActor {
    spawn_actor(
        broker,
        executor,
        &MemberName::coordinator(),
        RoleId::Coordinator,
        model,
        Seq::ZERO,
    )
}

#[tokio::test]
async fn coordinator_does_not_self_wake_after_quota_runs_out_on_the_last_model() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    // `sonnet` is last in the default failover chain, so there is nothing to fail over to.
    broker
        .switch_model(&MemberName::coordinator(), Some("coordinator"), "sonnet")
        .unwrap();
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        (0..12).map(|_| Step::QuotaExhausted).collect(),
    ));
    let actor = spawn_coordinator(&broker, &executor, "sonnet");
    wait_until(|| posts_containing(&broker, "[quota]") > 0).await;
    // Far longer than the 10 ms test backoffs a self-wake would need.
    tokio::time::sleep(Duration::from_millis(500)).await;
    actor.stop().await;

    assert_eq!(
        executor.turns(),
        4,
        "first attempt plus 3 same-model retries"
    );
    assert_eq!(posts_containing(&broker, "[quota]"), 1);
}

#[tokio::test]
async fn second_coordinator_self_wake_wraps_the_original_message_once() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let model = builder_record(&broker, &MemberName::coordinator()).model;
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        (0..4)
            .map(|_| Step::Fail("connection reset by peer"))
            .collect(),
    ));
    let actor = spawn_coordinator(&broker, &executor, &model);
    wait_until(|| posts_containing(&broker, "[done] finished") > 0).await;
    actor.stop().await;

    let seen = executor.seen();
    assert_eq!(
        seen.len(),
        5,
        "two failed rounds, then the second self-wake: {seen:?}"
    );
    let wake = &seen[4].message;
    assert_eq!(
        wake.matches("previous turn ended with an error").count(),
        1,
        "{wake}"
    );
    assert_eq!(wake.matches(ASSIGNMENT).count(), 1, "{wake}");
}

#[tokio::test]
async fn recovery_message_keeps_the_task_when_the_retry_was_expected_to_resume() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let executor = Arc::new(ScriptedExecutor::new(
        &broker,
        vec![
            Step::SucceedWithSession("sess-1"),
            Step::PostThenFail("stream closed"),
        ],
    ));
    let actor = spawn_actor(
        &broker,
        &executor,
        &added.name,
        added.role,
        &added.model,
        added.brief_seq,
    );
    wait_until(|| posts_containing(&broker, "[done] finished") == 1).await;
    broker
        .post_message(
            &MemberName::coordinator(),
            Some("main"),
            "@builder-1 second task: add the endpoint",
        )
        .unwrap();
    wait_until(|| posts_containing(&broker, "[done] finished") == 2).await;
    actor.stop().await;

    let seen = executor.seen();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert_eq!(seen[2].resume.as_deref(), Some("sess-1"));
    let retry = &seen[2].message;
    assert!(retry.contains("interrupted by an error"), "{retry}");
    assert!(
        retry.contains("second task: add the endpoint"),
        "a resume can fall back to a new session, so the task is always included: {retry}"
    );
}

#[tokio::test]
async fn tool_call_heartbeat_stops_at_its_cap() {
    let tmp = TempDir::new().unwrap();
    let broker = open_broker(&tmp);
    let added = add_builder(&broker);
    let start = std::time::Instant::now();
    let _guard = broker.tool_call_heartbeat_every(
        &added.name,
        Duration::from_millis(10),
        Duration::from_millis(100),
    );
    tokio::time::sleep(Duration::from_millis(800)).await;
    let last = broker.last_member_activity(&added.name).unwrap();
    assert!(
        last < start + Duration::from_millis(400),
        "heartbeat kept running past its cap: {:?}",
        last - start
    );
}

mod driver_override {
    use super::super::super::turn_model::TurnModel;
    use super::*;

    fn target(driver: &str, model: &str, command: &[&str]) -> RoleModelTarget {
        RoleModelTarget {
            driver: driver.to_owned(),
            provider: String::new(),
            model: model.to_owned(),
            command: command.iter().map(|&c| c.to_owned()).collect(),
            reasoning_effort: None,
            billing: None,
            fallbacks: Vec::new(),
        }
    }

    fn config() -> ModelsConfig {
        let mut cfg = ModelsConfig::default();
        cfg.roles
            .insert("builder".to_owned(), target("acp", "neon", &["agy", "acp"]));
        cfg.defaults = target("claude", "opus", &["claude"]);
        cfg
    }

    #[test]
    fn override_matching_the_target_driver_keeps_its_command() {
        let tmp = TempDir::new().unwrap();
        let broker = open_broker_with(&tmp, config());
        let added = add_builder(&broker);
        let mut model = TurnModel::new(
            &config(),
            RoleId::Builder,
            Some("acp".to_owned()),
            "neon".to_owned(),
            Some(added.model.clone()),
        );
        let (t, _) = model.next_turn(&broker, &added.name, RoleId::Builder);
        assert_eq!(t.driver, "acp");
        assert_eq!(t.command, vec!["agy", "acp"]);
    }

    #[test]
    fn override_to_another_driver_drops_the_target_command() {
        let tmp = TempDir::new().unwrap();
        let broker = open_broker_with(&tmp, config());
        let added = add_builder(&broker);
        let mut model = TurnModel::new(
            &config(),
            RoleId::Builder,
            Some("pi".to_owned()),
            "neon".to_owned(),
            Some(added.model.clone()),
        );
        let (t, _) = model.next_turn(&broker, &added.name, RoleId::Builder);
        assert_eq!(t.driver, "pi");
        assert!(t.command.is_empty(), "another driver's command: {t:?}");
    }

    #[test]
    fn override_survives_a_switch_to_a_model_configured_on_another_driver() {
        let tmp = TempDir::new().unwrap();
        let broker = open_broker_with(&tmp, config());
        let added = add_builder(&broker);
        let mut model = TurnModel::new(
            &config(),
            RoleId::Builder,
            Some("acp".to_owned()),
            "neon".to_owned(),
            Some(added.model.clone()),
        );
        let (first, _) = model.next_turn(&broker, &added.name, RoleId::Builder);
        broker
            .set_member_state(&added.name, MemberState::Waiting, None)
            .unwrap();
        broker
            .switch_model(&MemberName::coordinator(), Some("builder-1"), "opus")
            .unwrap();
        let (second, changed) = model.next_turn(&broker, &added.name, RoleId::Builder);
        assert_eq!(model.current, "opus");
        assert_eq!(
            second, first,
            "`opus` runs on `claude`, but `--driver acp` wins"
        );
        assert!(!changed);
    }
}
