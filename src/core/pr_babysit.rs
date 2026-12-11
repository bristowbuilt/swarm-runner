//! Pure-core PR babysitting domain model, single-watcher exclusivity registry,
//! check-gate snapshot & two-poll stability debounce, bot/noise classification,
//! bounded autonomous repair policy, outbound secret sanitization, strict
//! pre-merge safety gate, and crash-safe event-diff state machine (GH #58).
//!
//! Pure core isolation: zero filesystem, subprocess, network, async, or DB imports.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::github::GitHubCheckRun;

/// Default bounded autonomous CI/review repair budget per PR (`3` rounds).
pub const DEFAULT_BABYSIT_MAX_FIX_ROUNDS: u32 = 3;

/// Hard upper bound for `babysit_max_fix_rounds` to enforce bounded autonomy.
pub const MAX_BABYSIT_FIX_ROUNDS: u32 = 20;

/// 6-hour staleness threshold (`STALE_STATE_SECONDS = 6 * 3600`): a fresh or
/// stale state runs its first poll in baseline mode, silently recording
/// pre-existing state so only subsequent events trigger wakes.
pub const STALE_STATE_SECONDS: i64 = 6 * 3600;

/// Built-in PR babysitting lifecycle mode configured per GitHub repo binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrBabysitMode {
    #[default]
    Off,
    UntilGreen,
    UntilReady,
    AutoMerge,
}

impl PrBabysitMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::UntilGreen => "until_green",
            Self::UntilReady => "until_ready",
            Self::AutoMerge => "auto_merge",
        }
    }

    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

pub(crate) const fn default_babysit_max_fix_rounds() -> u32 {
    DEFAULT_BABYSIT_MAX_FIX_ROUNDS
}

/// Validated, case-normalized identity key for a GitHub PR watcher: `(owner, repo, pr_number)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PrWatcherKey {
    owner: String,
    repo: String,
    pr_number: u64,
}

impl PrWatcherKey {
    /// Validates `owner`, `repo`, and `pr_number > 0`, normalizing `owner` and `repo`
    /// to ASCII lowercase so casing variations always map to the same canonical key.
    #[allow(
        clippy::todo,
        reason = "PDD spec outline awaiting builder-t1 implementation"
    )]
    pub fn new(_owner: &str, _repo: &str, _pr_number: u64) -> Result<Self, CoreError> {
        todo!("GH #58: validate and normalize PrWatcherKey")
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub const fn pr_number(&self) -> u64 {
        self.pr_number
    }

    /// Canonical persistence/lock identifier: `<owner>__<repo>__<pr_number>`.
    pub fn canonical_id(&self) -> String {
        format!("{}__{}__{}", self.owner, self.repo, self.pr_number)
    }
}

/// Pure in-process single-watcher exclusivity registry keyed by canonical `PrWatcherKey`.
/// Enforces that at most one active babysitter runs per `(owner, repo, pr_number)` at any time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrWatcherRegistry {
    active: BTreeMap<PrWatcherKey, String>,
}

impl PrWatcherRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires an exclusive lease for `key` owned by `owner_token`.
    /// Fails closed if `owner_token` is blank or if `key` is already actively watched.
    #[allow(
        clippy::todo,
        reason = "PDD spec outline awaiting builder-t1 implementation"
    )]
    pub fn try_acquire(&mut self, _key: PrWatcherKey, _owner_token: &str) -> Result<(), CoreError> {
        todo!("GH #58: acquire exclusive PR watcher lease")
    }

    /// Releases the lease for `key` only when currently held by `owner_token`.
    /// Returns `true` if released, `false` if absent or held by a different owner.
    #[allow(
        clippy::todo,
        reason = "PDD spec outline awaiting builder-t1 implementation"
    )]
    pub fn release(&mut self, _key: &PrWatcherKey, _owner_token: &str) -> bool {
        todo!("GH #58: release PR watcher lease only for matching owner")
    }

    pub fn is_active(&self, key: &PrWatcherKey) -> bool {
        self.active.contains_key(key)
    }

    pub fn active_owner(&self, key: &PrWatcherKey) -> Option<&str> {
        self.active.get(key).map(String::as_str)
    }

    pub fn active_count(&self) -> usize {
        self.active.len()
    }
}

/// Normalized CI check severity bucket ordered strictly by `RANK`:
/// `Skipping (0) < Pass (1) < Pending (2) < Cancel (3) < Fail (4)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckBucket {
    Skipping = 0,
    Pass = 1,
    Pending = 2,
    Cancel = 3,
    Fail = 4,
}

/// Collapsed check entry after reducing duplicate check names to worst severity bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollapsedCheck {
    pub name: String,
    pub bucket: CheckBucket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
}

/// Deterministic, order-independent snapshot of gating checks for a `head_sha`,
/// used for two-poll stability debouncing (`current == previous`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckGateSnapshot {
    pub head_sha: String,
    pub gating_checks: BTreeMap<String, CheckBucket>,
}

/// Aggregate check-gate evaluation outcome including two-poll debounce state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckGateStatus {
    /// At least one gating check is `Fail` or `Cancel`.
    Failing,
    /// No failures, but at least one gating check is `Pending` (including missing required checks).
    Pending,
    /// All gating checks are `Pass` or `Skipping`, awaiting a second identical consecutive poll.
    Debouncing,
    /// All gating checks are `Pass` or `Skipping` AND `previous == Some(current)`.
    Green,
}

/// Classification of a GitHub actor login for PR babysitting noise suppression and review gating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    /// PR author or authenticated viewer (self-filtered, never triggers wakes).
    SelfActor,
    /// Gating review bot (`greptile`, `macroscope`).
    GatingReviewBot,
    /// Advisory review bot (`coderabbit`); never blocks `ready` or merge.
    AdvisoryReviewBot,
    /// Status/deploy bot (`github-actions`, `vercel`, `netlify`, `railway`, `cloudflare`); comments ignored.
    StatusDeployBot,
    /// Human reviewer or other non-suppressed actor.
    Human,
}

/// Normalized PR mergeability state (`mergeStateStatus` / `mergeable_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStateStatus {
    Clean,
    Behind,
    Dirty,
    Unstable,
    Blocked,
    HasHooks,
    Draft,
    #[default]
    Unknown,
}

impl MergeStateStatus {
    #[allow(
        clippy::todo,
        reason = "PDD spec outline awaiting builder-t1 implementation"
    )]
    pub fn parse(_raw: &str) -> Self {
        todo!("GH #58: parse GitHub mergeable_state / mergeStateStatus")
    }
}

/// Lifecycle status of a PR babysitter persisted in `AdvisorStore` and shown in Hub UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrBabysitStatus {
    #[default]
    Watching,
    Fixing,
    Ready,
    Blocked,
    Merged,
    Stopped,
}

impl PrBabysitStatus {
    /// Returns `true` when the babysitter is still active and should resume after Hub restart.
    pub const fn is_resumable(self) -> bool {
        matches!(self, Self::Watching | Self::Fixing)
    }
}

/// Minimal normalized representation of a PR comment for pure-core event diffing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCommentSignal {
    pub id: u64,
    pub author: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
}

/// Minimal normalized representation of a PR review for pure-core gating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReviewSignal {
    pub id: u64,
    pub author: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// Minimal normalized representation of an inline review thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrReviewThread {
    pub id: String,
    pub is_resolved: bool,
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub body: String,
}

/// Persistent PR babysitter state stored in `AdvisorStore` (`pr_babysit_state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrBabysitState {
    pub key: PrWatcherKey,
    pub run_id: String,
    pub branch: String,
    pub mode: PrBabysitMode,
    #[serde(default)]
    pub auto_merge_enabled: bool,
    pub head_sha: String,
    #[serde(default)]
    pub base_oid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_snapshot: Option<CheckGateSnapshot>,
    #[serde(default)]
    pub reported_keys: BTreeSet<String>,
    #[serde(default)]
    pub bot_summaries: BTreeMap<String, String>,
    #[serde(default)]
    pub merge_state: MergeStateStatus,
    #[serde(default)]
    pub fix_rounds_used: u32,
    #[serde(default = "default_babysit_max_fix_rounds")]
    pub max_fix_rounds: u32,
    #[serde(default)]
    pub status: PrBabysitStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_poll_epoch_secs: Option<i64>,
    pub updated_at_utc: String,
}

/// Actionable blocker detected during a poll cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionableBlocker {
    CiFailure {
        check_names: Vec<String>,
        is_infra_flake: bool,
    },
    ReviewFeedback {
        thread_count: usize,
        comment_count: usize,
    },
    BaseDriftConflict {
        is_dirty: bool,
        overlapping_files: Vec<String>,
    },
    PrClosed,
    ProductAmbiguity {
        summary: String,
    },
}

/// Bounded autonomous triage decision for the next babysitter step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BabysitAction {
    ContinueWatching,
    MarkReady,
    AttemptAutoMerge,
    MarkMerged,
    DispatchFixRound {
        round: u32,
        max_rounds: u32,
        blocker: ActionableBlocker,
    },
    EscalateToUser {
        reason: String,
        blocker: ActionableBlocker,
    },
}

/// Inputs verified immediately before attempting opt-in auto-merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeGateInput {
    pub pr_state: String,
    pub is_draft: bool,
    pub merge_state: MergeStateStatus,
    pub check_gate_status: CheckGateStatus,
    pub expected_head_sha: String,
    pub live_head_sha: String,
    pub unresolved_blocking_threads: usize,
    pub pending_gating_bots: Vec<String>,
    pub pr_files: Vec<String>,
    pub post_green_base_changed_files: Vec<String>,
    pub auto_merge_enabled: bool,
}

/// Concrete reason(s) the pre-merge safety gate refused an auto-merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeBlockReason {
    AutoMergeDisabled,
    PrNotOpen,
    PrIsDraft,
    HeadShaChanged,
    MergeStateDirty,
    MergeStateBehind,
    MergeStateBlockedOrUnstable,
    ChecksNotGreen,
    UnresolvedReviewThreads { count: usize },
    PendingGatingReviewBots { bots: Vec<String> },
    PostGreenBaseFileOverlap { files: Vec<String> },
}

/// Result of evaluating the strict pre-merge safety gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeGateDecision {
    AllowMerge,
    Refuse { reasons: Vec<MergeBlockReason> },
}

/// Raw normalized poll observation fetched from GitHub for a single poll tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrPollObservation {
    pub now_epoch_secs: i64,
    pub pr_state: String,
    pub is_draft: bool,
    pub merged: bool,
    pub pr_author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer: Option<String>,
    pub head_sha: String,
    pub base_oid: String,
    pub merge_state: MergeStateStatus,
    pub checks: Vec<GitHubCheckRun>,
    pub required_checks: Vec<String>,
    pub comments: Vec<PrCommentSignal>,
    pub reviews: Vec<PrReviewSignal>,
    pub review_threads: Vec<PrReviewThread>,
    pub pr_files: Vec<String>,
    #[serde(default)]
    pub base_diff_files: Vec<String>,
}

/// Structured event emitted once per real state change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrWatcherEvent {
    CheckFailed {
        head_sha: String,
        check_name: String,
        bucket: CheckBucket,
        html_url: Option<String>,
    },
    ChecksGreen {
        head_sha: String,
    },
    CommentReceived {
        comment_id: u64,
        author: String,
        actor_kind: ActorKind,
    },
    GatingBotFinished {
        bot: String,
        head_sha: String,
    },
    GatingBotSummaryEdited {
        comment_id: u64,
        bot: String,
        digest: String,
    },
    AdvisoryBotFinished {
        bot: String,
        head_sha: String,
    },
    MergeStateTransition {
        merge_state: MergeStateStatus,
        head_sha: String,
        base_oid: String,
    },
    BaseOverlapDetected {
        base_oid: String,
        overlapping_files: Vec<String>,
    },
    PrReady {
        head_sha: String,
    },
    PrMerged {
        head_sha: String,
    },
    PrClosed {
        head_sha: String,
    },
}

/// Output of applying one poll observation to a persisted `PrBabysitState`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrPollStepOutcome {
    pub next_state: PrBabysitState,
    pub baseline_suppressed: bool,
    pub events: Vec<PrWatcherEvent>,
    pub check_gate_status: CheckGateStatus,
    pub pending_gating_bots: Vec<String>,
    pub unresolved_blocking_threads: usize,
    pub recommended_action: BabysitAction,
}

/// Maps GitHub check-run `(status, conclusion)` to severity bucket (`Fail > Cancel > Pending > Pass > Skipping`).
/// Fails closed to `Pending` on unknown/incomplete statuses.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn classify_check_bucket(_status: &str, _conclusion: Option<&str>) -> CheckBucket {
    todo!("GH #58: classify GitHub check status/conclusion into CheckBucket")
}

/// Collapses duplicate check runs by check name to the worst severity bucket (`Fail > Cancel > Pending > Pass > Skipping`).
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn collapse_checks(_checks: &[GitHubCheckRun]) -> BTreeMap<String, CollapsedCheck> {
    todo!("GH #58: collapse duplicate check runs to worst bucket")
}

/// Builds a deterministic gating-check snapshot for `head_sha`.
/// When `required_checks` is non-empty, every required check is included and any missing required
/// check is synthesized as `CheckBucket::Pending`. When `required_checks` is empty, all non-review-bot
/// CI checks gate.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn build_check_gate_snapshot(
    _head_sha: &str,
    _checks: &[GitHubCheckRun],
    _required_checks: &[String],
) -> CheckGateSnapshot {
    todo!("GH #58: build CheckGateSnapshot with missing required checks as Pending")
}

/// Evaluates check gate status with strict two-poll stability debouncing:
/// only returns `Green` when all gating checks are `Pass`/`Skipping` AND `previous == Some(current)`.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn evaluate_check_gate_status(
    _current: &CheckGateSnapshot,
    _previous: Option<&CheckGateSnapshot>,
) -> CheckGateStatus {
    todo!("GH #58: evaluate check gate status with two-poll debounce")
}

/// Classifies a GitHub actor login relative to `pr_author` and optional authenticated `viewer`.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn classify_actor(_login: &str, _pr_author: &str, _viewer: Option<&str>) -> ActorKind {
    todo!("GH #58: classify GitHub actor for bot/noise discipline")
}

/// Returns the canonical gating review bot family (`"greptile"` or `"macroscope"`) if matched.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn gating_bot_family(_login_or_check_name: &str) -> Option<&'static str> {
    todo!("GH #58: detect gating review bot family")
}

/// Returns the canonical advisory review bot family (`"coderabbit"`) if matched.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn advisory_bot_family(_login_or_check_name: &str) -> Option<&'static str> {
    todo!("GH #58: detect advisory review bot family")
}

/// Computes a deterministic 12-char lowercase hex digest of normalized review-bot summary text
/// so semantic summary edits trigger an event while whitespace-only churn does not.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn normalize_bot_summary_digest(_body: &str) -> String {
    todo!("GH #58: compute 12-char hex digest of normalized bot summary")
}

/// Computes sorted, deduplicated normalized file-path overlap between PR files and base diff files.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn detect_base_file_overlap(
    _pr_files: &[String],
    _base_changed_files: &[String],
) -> Vec<String> {
    todo!("GH #58: detect normalized base-branch file overlap")
}

/// Evaluates the strict pre-merge safety gate before executing opt-in auto-merge.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn evaluate_merge_gate(_input: &MergeGateInput) -> MergeGateDecision {
    todo!("GH #58: evaluate strict pre-merge safety gate")
}

/// Decides whether to dispatch the next bounded fix round (`<= max_fix_rounds`) or escalate to
/// an `AwaitingUser` Decision Card.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn decide_fix_or_escalate(
    _fix_rounds_used: u32,
    _max_fix_rounds: u32,
    _blocker: ActionableBlocker,
) -> BabysitAction {
    todo!("GH #58: enforce bounded autonomous fix budget and escalation")
}

/// Increments `fix_rounds_used` and transitions `status` to `Fixing`, failing closed if the budget
/// is already exhausted (`fix_rounds_used >= max_fix_rounds`).
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn record_fix_round_dispatched(_state: &PrBabysitState) -> Result<PrBabysitState, CoreError> {
    todo!("GH #58: increment fix_rounds_used with strict budget cap")
}

/// Scrubs all known secrets (delegating to `crate::core::secrets::redact_text_with_secrets`,
/// never duplicating its matching loop) and common embedded token patterns (`ghp_*`,
/// `github_pat_*`, `gho_*`, `ghu_*`, `ghs_*`, `sk-*`, `Bearer ...`, `x-access-token:...@`)
/// from outbound PR comments/notices.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn sanitize_outbound_pr_text(_raw: &str, _known_secrets: &[&str]) -> String {
    todo!("GH #58: redact secrets and token patterns from outbound PR text")
}

/// Validates that autonomous fix commits/rebases target a `swarm/*` branch (never the base branch)
/// inside a dedicated worktree strictly distinct from the user's primary repo checkout.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn validate_babysit_worktree_target(
    _branch: &str,
    _base_branch: &str,
    _worktree_path: &str,
    _user_repo_root: &str,
) -> Result<(), CoreError> {
    todo!("GH #58: validate isolated worktree and swarm branch target")
}

/// Returns `true` if `state` has never polled or is older than `STALE_STATE_SECONDS` (6 hours).
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn is_state_stale(_state: &PrBabysitState, _now_epoch_secs: i64) -> bool {
    todo!("GH #58: evaluate 6-hour staleness threshold")
}

/// Pure stateful event-diff transition for one PR poll cycle.
/// Enforces:
/// - Baseline event suppression on fresh/stale (`>= 6h`) state while STILL computing
///   `recommended_action` from the live current state (never swallowing an already-failing check).
/// - Per-`head_sha` deduplication across short restarts (`< 6h`) so a new push to a new `head_sha`
///   re-emits `CheckFailed` and advances fix rounds while handled failures on the same head never replay.
/// - Two-poll check stability debounce using `state.last_snapshot` (fresh and head-change polls
///   start in `Debouncing`, never `Green`).
/// - Bot/noise discipline, base-overlap alerting, per-mode/terminal outcomes, and bounded action
///   selection without double-counting `fix_rounds_used`.
#[allow(
    clippy::todo,
    reason = "PDD spec outline awaiting builder-t1 implementation"
)]
pub fn apply_poll_observation(
    _state: &PrBabysitState,
    _obs: &PrPollObservation,
) -> PrPollStepOutcome {
    todo!("GH #58: apply stateful PR poll observation")
}
