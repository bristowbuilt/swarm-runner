//! Pure-core PR babysitting domain model, single-watcher exclusivity registry,
//! check-gate snapshot & two-poll stability debounce, bot/noise classification,
//! bounded autonomous repair policy, outbound secret sanitization, strict
//! pre-merge safety gate, and crash-safe event-diff state machine (GH #58).
//!
//! Pure core isolation: zero filesystem, subprocess, network, async, or DB imports.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;
use crate::core::github::{GitHubCheckRun, validate_safe_branch_name};
use crate::core::jev::PrCommentDisposition;
use crate::core::secrets::redact_text_with_secrets;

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

fn is_valid_owner_segment(owner: &str) -> bool {
    let bytes = owner.as_bytes();
    if bytes.is_empty() || bytes.len() > 39 {
        return false;
    }
    if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' || owner.contains("--") {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn is_valid_repo_segment(repo: &str) -> bool {
    let bytes = repo.as_bytes();
    if bytes.is_empty() || bytes.len() > 100 {
        return false;
    }
    if repo == "." || repo.contains("..") {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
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
    pub fn new(owner: &str, repo: &str, pr_number: u64) -> Result<Self, CoreError> {
        if pr_number == 0 {
            return Err(CoreError::InvalidConfig(
                "PR watcher pr_number must be greater than 0".to_owned(),
            ));
        }
        if !is_valid_owner_segment(owner) {
            return Err(CoreError::InvalidConfig(format!(
                "invalid GitHub owner '{owner}' for PR watcher key"
            )));
        }
        if !is_valid_repo_segment(repo) {
            return Err(CoreError::InvalidConfig(format!(
                "invalid GitHub repo '{repo}' for PR watcher key"
            )));
        }
        Ok(Self {
            owner: owner.to_ascii_lowercase(),
            repo: repo.to_ascii_lowercase(),
            pr_number,
        })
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
    pub fn try_acquire(&mut self, key: PrWatcherKey, owner_token: &str) -> Result<(), CoreError> {
        let token = owner_token.trim();
        if token.is_empty() {
            return Err(CoreError::InvalidConfig(
                "PR watcher owner token must not be blank".to_owned(),
            ));
        }
        if let Some(existing) = self.active.get(&key) {
            return Err(CoreError::InvalidConfig(format!(
                "PR watcher '{}' is already owned by '{existing}'",
                key.canonical_id()
            )));
        }
        self.active.insert(key, token.to_owned());
        Ok(())
    }

    /// Releases the lease for `key` only when currently held by `owner_token`.
    /// Returns `true` if released, `false` if absent or held by a different owner.
    pub fn release(&mut self, key: &PrWatcherKey, owner_token: &str) -> bool {
        let token = owner_token.trim();
        if token.is_empty() {
            return false;
        }
        if self.active.get(key).is_some_and(|cur| cur == token) {
            self.active.remove(key);
            true
        } else {
            false
        }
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
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "clean" => Self::Clean,
            "behind" => Self::Behind,
            "dirty" => Self::Dirty,
            "unstable" => Self::Unstable,
            "blocked" => Self::Blocked,
            "has_hooks" | "hashooks" => Self::HasHooks,
            "draft" => Self::Draft,
            _ => Self::Unknown,
        }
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

/// Pure review-gating summary shared between poll ticks and live pre-merge gate checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewGateSummary {
    pub pending_gating_bots: Vec<String>,
    pub finished_gating_bots: Vec<String>,
    pub finished_advisory_bots: Vec<String>,
    pub unresolved_blocking_threads: usize,
}

/// Maps GitHub check-run `(status, conclusion)` to severity bucket (`Fail > Cancel > Pending > Pass > Skipping`).
/// Fails closed to `Pending` on unknown/incomplete statuses.
pub fn classify_check_bucket(status: &str, conclusion: Option<&str>) -> CheckBucket {
    let st = status.trim().to_ascii_lowercase();
    if st != "completed" {
        return CheckBucket::Pending;
    }
    match conclusion
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("failure" | "timed_out" | "action_required" | "startup_failure" | "stale") => {
            CheckBucket::Fail
        }
        Some("cancelled" | "canceled") => CheckBucket::Cancel,
        Some("success") => CheckBucket::Pass,
        Some("skipped" | "neutral") => CheckBucket::Skipping,
        _ => CheckBucket::Pending,
    }
}

/// Collapses duplicate check runs by check name to the worst severity bucket (`Fail > Cancel > Pending > Pass > Skipping`).
pub fn collapse_checks(checks: &[GitHubCheckRun]) -> BTreeMap<String, CollapsedCheck> {
    let mut out: BTreeMap<String, CollapsedCheck> = BTreeMap::new();
    for check in checks {
        let bucket = classify_check_bucket(&check.status, check.conclusion.as_deref());
        out.entry(check.name.clone())
            .and_modify(|existing| {
                if bucket > existing.bucket {
                    existing.bucket = bucket;
                    existing.html_url.clone_from(&check.html_url);
                } else if bucket == existing.bucket {
                    match (&existing.html_url, &check.html_url) {
                        (None, Some(url)) => existing.html_url = Some(url.clone()),
                        (Some(cur), Some(cand)) if cand < cur => {
                            existing.html_url = Some(cand.clone());
                        }
                        _ => {}
                    }
                }
            })
            .or_insert_with(|| CollapsedCheck {
                name: check.name.clone(),
                bucket,
                html_url: check.html_url.clone(),
            });
    }
    out
}

/// Builds a deterministic gating-check snapshot for `head_sha`.
/// When `required_checks` is non-empty, every required check is included and any missing required
/// check is synthesized as `CheckBucket::Pending`. When `required_checks` is empty, all non-review-bot
/// CI checks gate.
pub fn build_check_gate_snapshot(
    head_sha: &str,
    checks: &[GitHubCheckRun],
    required_checks: &[String],
) -> CheckGateSnapshot {
    let collapsed = collapse_checks(checks);
    let mut gating_checks = BTreeMap::new();
    let reqs: Vec<&str> = required_checks
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if reqs.is_empty() {
        for (name, cc) in collapsed {
            if gating_bot_family(&name).is_none() && advisory_bot_family(&name).is_none() {
                gating_checks.insert(name, cc.bucket);
            }
        }
    } else {
        for req in reqs {
            let bucket = collapsed
                .get(req)
                .map_or(CheckBucket::Pending, |cc| cc.bucket);
            gating_checks.insert(req.to_owned(), bucket);
        }
    }
    CheckGateSnapshot {
        head_sha: head_sha.to_owned(),
        gating_checks,
    }
}

/// Evaluates check gate status with strict two-poll stability debouncing:
/// only returns `Green` when all gating checks are `Pass`/`Skipping` AND `previous == Some(current)`.
pub fn evaluate_check_gate_status(
    current: &CheckGateSnapshot,
    previous: Option<&CheckGateSnapshot>,
) -> CheckGateStatus {
    if current
        .gating_checks
        .values()
        .any(|b| matches!(b, CheckBucket::Fail | CheckBucket::Cancel))
    {
        return CheckGateStatus::Failing;
    }
    if current
        .gating_checks
        .values()
        .any(|b| *b == CheckBucket::Pending)
    {
        return CheckGateStatus::Pending;
    }
    if previous == Some(current) {
        CheckGateStatus::Green
    } else {
        CheckGateStatus::Debouncing
    }
}

/// Classifies a GitHub actor login relative to `pr_author` and optional authenticated `viewer`.
pub fn classify_actor(login: &str, pr_author: &str, viewer: Option<&str>) -> ActorKind {
    let norm = login.trim().to_ascii_lowercase();
    if !norm.is_empty() {
        let author_norm = pr_author.trim().to_ascii_lowercase();
        if !author_norm.is_empty() && norm == author_norm {
            return ActorKind::SelfActor;
        }
        if let Some(v) = viewer
            && !v.trim().is_empty()
            && norm == v.trim().to_ascii_lowercase()
        {
            return ActorKind::SelfActor;
        }
    }
    if gating_bot_family(&norm).is_some() {
        return ActorKind::GatingReviewBot;
    }
    if advisory_bot_family(&norm).is_some() {
        return ActorKind::AdvisoryReviewBot;
    }
    if is_status_deploy_bot(&norm) {
        return ActorKind::StatusDeployBot;
    }
    ActorKind::Human
}

fn is_status_deploy_bot(norm: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "github-actions",
        "vercel",
        "netlify",
        "railway",
        "cloudflare",
    ];
    PREFIXES.iter().any(|p| norm.starts_with(p))
}

fn matches_bot_prefix_or_segment(raw: &str, family: &str) -> bool {
    let norm = raw.trim().to_ascii_lowercase();
    if norm.starts_with(family) {
        return true;
    }
    if norm.contains(' ') || norm.contains('/') {
        return norm
            .split([' ', '/'])
            .any(|seg| !seg.is_empty() && seg.starts_with(family));
    }
    false
}

/// Returns the canonical gating review bot family (`"greptile"` or `"macroscope"`) if matched.
pub fn gating_bot_family(login_or_check_name: &str) -> Option<&'static str> {
    if matches_bot_prefix_or_segment(login_or_check_name, "greptile") {
        Some("greptile")
    } else if matches_bot_prefix_or_segment(login_or_check_name, "macroscope") {
        Some("macroscope")
    } else {
        None
    }
}

/// Returns the canonical advisory review bot family (`"coderabbit"`) if matched.
pub fn advisory_bot_family(login_or_check_name: &str) -> Option<&'static str> {
    if matches_bot_prefix_or_segment(login_or_check_name, "coderabbit") {
        Some("coderabbit")
    } else {
        None
    }
}

/// Computes a deterministic 12-char lowercase hex digest (SHA-1 prefix) of normalized review-bot
/// summary text so semantic summary edits trigger an event while whitespace-only churn does not.
pub fn normalize_bot_summary_digest(body: &str) -> String {
    let normalized = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let digest = sha1_digest(normalized.as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut schedule = [0u32; 80];
        for (idx, word) in chunk.chunks_exact(4).enumerate() {
            schedule[idx] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for idx in 16..80 {
            schedule[idx] =
                (schedule[idx - 3] ^ schedule[idx - 8] ^ schedule[idx - 14] ^ schedule[idx - 16])
                    .rotate_left(1);
        }
        let [mut v0, mut v1, mut v2, mut v3, mut v4] = state;
        for (idx, &word) in schedule.iter().enumerate() {
            let (func, k_const) = match idx {
                0..=19 => ((v1 & v2) | ((!v1) & v3), 0x5a82_7999),
                20..=39 => (v1 ^ v2 ^ v3, 0x6ed9_eba1),
                40..=59 => ((v1 & v2) | (v1 & v3) | (v2 & v3), 0x8f1b_bcdc),
                _ => (v1 ^ v2 ^ v3, 0xca62_c1d6),
            };
            let temp = v0
                .rotate_left(5)
                .wrapping_add(func)
                .wrapping_add(v4)
                .wrapping_add(k_const)
                .wrapping_add(word);
            v4 = v3;
            v3 = v2;
            v2 = v1.rotate_left(30);
            v1 = v0;
            v0 = temp;
        }
        state[0] = state[0].wrapping_add(v0);
        state[1] = state[1].wrapping_add(v1);
        state[2] = state[2].wrapping_add(v2);
        state[3] = state[3].wrapping_add(v3);
        state[4] = state[4].wrapping_add(v4);
    }

    let mut out = [0u8; 20];
    for (idx, word) in state.iter().enumerate() {
        let bytes = word.to_be_bytes();
        out[idx * 4..idx * 4 + 4].copy_from_slice(&bytes);
    }
    out
}

fn normalize_rel_path(raw: &str) -> Option<String> {
    let replaced = raw.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    while let Some(rest) = s.strip_prefix('/') {
        s = rest;
    }
    if s.is_empty() {
        None
    } else {
        Some(s.to_owned())
    }
}

/// Computes sorted, deduplicated normalized file-path overlap between PR files and base diff files.
pub fn detect_base_file_overlap(pr_files: &[String], base_changed_files: &[String]) -> Vec<String> {
    let pr_set: BTreeSet<String> = pr_files
        .iter()
        .filter_map(|p| normalize_rel_path(p))
        .collect();
    let base_set: BTreeSet<String> = base_changed_files
        .iter()
        .filter_map(|p| normalize_rel_path(p))
        .collect();
    pr_set.intersection(&base_set).cloned().collect()
}

/// Evaluates the strict pre-merge safety gate before executing opt-in auto-merge.
pub fn evaluate_merge_gate(input: &MergeGateInput) -> MergeGateDecision {
    let mut reasons = Vec::new();
    if !input.auto_merge_enabled {
        reasons.push(MergeBlockReason::AutoMergeDisabled);
    }
    if !input.pr_state.trim().eq_ignore_ascii_case("open") {
        reasons.push(MergeBlockReason::PrNotOpen);
    }
    if input.is_draft {
        reasons.push(MergeBlockReason::PrIsDraft);
    }
    if input.expected_head_sha.trim().is_empty()
        || input.live_head_sha.trim().is_empty()
        || input.expected_head_sha.trim() != input.live_head_sha.trim()
    {
        reasons.push(MergeBlockReason::HeadShaChanged);
    }
    match input.merge_state {
        MergeStateStatus::Clean | MergeStateStatus::HasHooks => {}
        MergeStateStatus::Dirty => reasons.push(MergeBlockReason::MergeStateDirty),
        MergeStateStatus::Behind => reasons.push(MergeBlockReason::MergeStateBehind),
        MergeStateStatus::Unstable
        | MergeStateStatus::Blocked
        | MergeStateStatus::Draft
        | MergeStateStatus::Unknown => {
            reasons.push(MergeBlockReason::MergeStateBlockedOrUnstable);
        }
    }
    if input.check_gate_status != CheckGateStatus::Green {
        reasons.push(MergeBlockReason::ChecksNotGreen);
    }
    if input.unresolved_blocking_threads > 0 {
        reasons.push(MergeBlockReason::UnresolvedReviewThreads {
            count: input.unresolved_blocking_threads,
        });
    }
    if !input.pending_gating_bots.is_empty() {
        reasons.push(MergeBlockReason::PendingGatingReviewBots {
            bots: input.pending_gating_bots.clone(),
        });
    }
    let overlap = detect_base_file_overlap(&input.pr_files, &input.post_green_base_changed_files);
    if !overlap.is_empty() {
        reasons.push(MergeBlockReason::PostGreenBaseFileOverlap { files: overlap });
    }
    if reasons.is_empty() {
        MergeGateDecision::AllowMerge
    } else {
        MergeGateDecision::Refuse { reasons }
    }
}

/// Decides whether to dispatch the next bounded fix round (`<= max_fix_rounds`) or escalate to
/// an `AwaitingUser` Decision Card.
pub fn decide_fix_or_escalate(
    fix_rounds_used: u32,
    max_fix_rounds: u32,
    blocker: ActionableBlocker,
) -> BabysitAction {
    if matches!(blocker, ActionableBlocker::PrClosed) {
        return BabysitAction::EscalateToUser {
            reason: "Pull request was closed without merging.".to_owned(),
            blocker,
        };
    }
    if matches!(blocker, ActionableBlocker::ProductAmbiguity { .. }) {
        return BabysitAction::EscalateToUser {
            reason: "Product ambiguity requires an owner decision.".to_owned(),
            blocker,
        };
    }
    if fix_rounds_used >= max_fix_rounds {
        return BabysitAction::EscalateToUser {
            reason: format!(
                "Autonomous PR fix budget exhausted ({fix_rounds_used}/{max_fix_rounds} rounds used)."
            ),
            blocker,
        };
    }
    BabysitAction::DispatchFixRound {
        round: fix_rounds_used + 1,
        max_rounds: max_fix_rounds,
        blocker,
    }
}

/// Increments `fix_rounds_used` and transitions `status` to `Fixing`, failing closed if the budget
/// is already exhausted (`fix_rounds_used >= max_fix_rounds`).
pub fn record_fix_round_dispatched(state: &PrBabysitState) -> Result<PrBabysitState, CoreError> {
    if state.fix_rounds_used >= state.max_fix_rounds {
        return Err(CoreError::InvalidConfig(format!(
            "PR babysit fix budget exhausted ({}/{})",
            state.fix_rounds_used, state.max_fix_rounds
        )));
    }
    let mut next = state.clone();
    next.fix_rounds_used += 1;
    next.status = PrBabysitStatus::Fixing;
    Ok(next)
}

/// Scrubs all known secrets (delegating to `crate::core::secrets::redact_text_with_secrets`,
/// never duplicating its matching loop) and common embedded token patterns (`ghp_*`,
/// `github_pat_*`, `gho_*`, `ghu_*`, `ghs_*`, `sk-*`, `Bearer ...`, `x-access-token:...@`)
/// from outbound PR comments/notices.
pub fn sanitize_outbound_pr_text(raw: &str, known_secrets: &[&str]) -> String {
    let step1 = redact_text_with_secrets(raw, known_secrets);
    let step2 = scrub_x_access_token(&step1);
    let step3 = scrub_bearer_tokens(&step2);
    scrub_prefixed_tokens(&step3)
}

fn scrub_x_access_token(text: &str) -> String {
    const MARKER: &str = "x-access-token:";
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if rest
            .as_bytes()
            .get(..MARKER.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(MARKER.as_bytes()))
        {
            out.push_str(&rest[..MARKER.len()]);
            let after = &rest[MARKER.len()..];
            if let Some(at_pos) = after.find('@') {
                let candidate = &after[..at_pos];
                if !candidate.chars().any(char::is_whitespace) {
                    out.push_str("[REDACTED]@");
                    i += MARKER.len() + at_pos + 1;
                    continue;
                }
            }
            i += MARKER.len();
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn scrub_bearer_tokens(text: &str) -> String {
    const MARKER: &str = "bearer ";
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        let at_word_boundary = i == 0
            || text[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        if at_word_boundary
            && rest.len() > MARKER.len()
            && rest
                .as_bytes()
                .get(..MARKER.len())
                .is_some_and(|b| b.eq_ignore_ascii_case(MARKER.as_bytes()))
        {
            let prefix = &rest[..MARKER.len()];
            let after = &rest[MARKER.len()..];
            let tok_len = after
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ',' | ';'))
                .unwrap_or(after.len());
            let token = &after[..tok_len];
            if !token.is_empty() && token != "[REDACTED]" {
                out.push_str(prefix);
                out.push_str("[REDACTED]");
                i += MARKER.len() + tok_len;
                continue;
            }
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn scrub_prefixed_tokens(text: &str) -> String {
    const PREFIXES: &[(&str, usize)] = &[
        ("github_pat_", 8),
        ("ghp_", 8),
        ("gho_", 8),
        ("ghu_", 8),
        ("ghs_", 8),
        ("ghr_", 8),
        ("sk-", 12),
    ];
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        let mut matched_len: Option<usize> = None;
        for &(prefix, min_tail) in PREFIXES {
            if let Some(after) = rest.strip_prefix(prefix) {
                let tail_len = after
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'-'))
                    .count();
                if tail_len >= min_tail {
                    matched_len = Some(prefix.len() + tail_len);
                    break;
                }
            }
        }
        if let Some(len) = matched_len {
            out.push_str("[REDACTED]");
            i += len;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn normalize_fs_path_for_compare(raw: &str) -> String {
    let mut s = raw.trim().replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

/// Validates that autonomous fix commits/rebases target a `swarm/*` branch (never the base branch)
/// inside a dedicated worktree strictly distinct from the user's primary repo checkout.
pub fn validate_babysit_worktree_target(
    branch: &str,
    base_branch: &str,
    worktree_path: &str,
    user_repo_root: &str,
) -> Result<(), CoreError> {
    let b = branch.trim();
    let base = base_branch.trim();
    validate_safe_branch_name(b)?;
    let Some(suffix) = b.strip_prefix("swarm/") else {
        return Err(CoreError::InvalidConfig(format!(
            "PR babysit fix branch '{b}' must start with 'swarm/'"
        )));
    };
    if suffix.trim().is_empty() {
        return Err(CoreError::InvalidConfig(
            "PR babysit fix branch must include a non-empty name after 'swarm/'".to_owned(),
        ));
    }
    if !base.is_empty() && b == base {
        return Err(CoreError::InvalidConfig(format!(
            "PR babysit fix branch '{b}' must not equal base branch '{base}'"
        )));
    }
    let wt = normalize_fs_path_for_compare(worktree_path);
    let root = normalize_fs_path_for_compare(user_repo_root);
    if wt.is_empty() || root.is_empty() || wt == "." || wt == "/" {
        return Err(CoreError::InvalidConfig(
            "PR babysit worktree path and user repo root must be non-empty paths".to_owned(),
        ));
    }
    if wt == root {
        return Err(CoreError::InvalidConfig(format!(
            "PR babysit worktree '{wt}' must be strictly distinct from user repo checkout '{root}'"
        )));
    }
    Ok(())
}

/// Returns `true` if `state` has never polled or is older than `STALE_STATE_SECONDS` (6 hours).
pub fn is_state_stale(state: &PrBabysitState, now_epoch_secs: i64) -> bool {
    match state.last_poll_epoch_secs {
        None => true,
        Some(last) => now_epoch_secs.saturating_sub(last) >= STALE_STATE_SECONDS,
    }
}

/// Evaluates gating review bot completion, advisory bot completion, and unresolved blocking
/// thread count for a PR observation or live pre-merge gate check.
pub fn evaluate_review_gate_summary(
    head_sha: &str,
    pr_author: &str,
    viewer: Option<&str>,
    checks: &[GitHubCheckRun],
    comments: &[PrCommentSignal],
    reviews: &[PrReviewSignal],
    review_threads: &[PrReviewThread],
) -> ReviewGateSummary {
    let head_short = head_sha.get(..head_sha.len().min(7)).unwrap_or("");

    let mut present_gating: BTreeSet<&'static str> = BTreeSet::new();
    let mut pending_gating_check: BTreeSet<&'static str> = BTreeSet::new();
    let mut completed_gating_check: BTreeSet<&'static str> = BTreeSet::new();
    let mut pending_advisory_check: BTreeSet<&'static str> = BTreeSet::new();
    let mut completed_advisory_check: BTreeSet<&'static str> = BTreeSet::new();

    for check in checks {
        let bucket = classify_check_bucket(&check.status, check.conclusion.as_deref());
        if let Some(fam) = gating_bot_family(&check.name) {
            present_gating.insert(fam);
            if bucket == CheckBucket::Pending {
                pending_gating_check.insert(fam);
            } else {
                completed_gating_check.insert(fam);
            }
        } else if let Some(fam) = advisory_bot_family(&check.name) {
            if bucket == CheckBucket::Pending {
                pending_advisory_check.insert(fam);
            } else {
                completed_advisory_check.insert(fam);
            }
        }
    }

    let mut head_gating_reviewed: BTreeSet<&'static str> = BTreeSet::new();
    let mut head_advisory_reviewed: BTreeSet<&'static str> = BTreeSet::new();

    for comment in comments {
        let mentions_head = comment.commit_sha.as_deref() == Some(head_sha)
            || (!head_short.is_empty() && comment.body.contains(head_short));
        if let Some(fam) = gating_bot_family(&comment.author) {
            present_gating.insert(fam);
            if mentions_head {
                head_gating_reviewed.insert(fam);
            }
        } else if let Some(fam) = advisory_bot_family(&comment.author)
            && mentions_head
        {
            head_advisory_reviewed.insert(fam);
        }
    }

    for review in reviews {
        let on_head = review.commit_sha.as_deref() == Some(head_sha);
        if let Some(fam) = gating_bot_family(&review.author) {
            present_gating.insert(fam);
            if on_head {
                head_gating_reviewed.insert(fam);
            }
        } else if let Some(fam) = advisory_bot_family(&review.author)
            && on_head
        {
            head_advisory_reviewed.insert(fam);
        }
    }

    let mut unresolved_blocking_threads = 0usize;
    for thread in review_threads {
        if let Some(fam) = gating_bot_family(&thread.author) {
            present_gating.insert(fam);
        }
        if !thread.is_resolved {
            let kind = classify_actor(&thread.author, pr_author, viewer);
            if matches!(kind, ActorKind::Human | ActorKind::GatingReviewBot) {
                unresolved_blocking_threads += 1;
            }
        }
    }

    let mut finished_gating_bots = Vec::new();
    let mut pending_gating_bots = Vec::new();
    for fam in present_gating {
        let is_done = !pending_gating_check.contains(fam)
            && (completed_gating_check.contains(fam) || head_gating_reviewed.contains(fam));
        if is_done {
            finished_gating_bots.push(fam.to_owned());
        } else {
            pending_gating_bots.push(fam.to_owned());
        }
    }

    let mut finished_advisory_set: BTreeSet<&'static str> = BTreeSet::new();
    for fam in completed_advisory_check
        .iter()
        .chain(&head_advisory_reviewed)
    {
        if !pending_advisory_check.contains(fam) {
            finished_advisory_set.insert(*fam);
        }
    }
    let finished_advisory_bots: Vec<String> = finished_advisory_set
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();

    ReviewGateSummary {
        pending_gating_bots,
        finished_gating_bots,
        finished_advisory_bots,
        unresolved_blocking_threads,
    }
}

fn emit_once(
    events: &mut Vec<PrWatcherEvent>,
    reported: &mut BTreeSet<String>,
    baseline: bool,
    key: String,
    event: PrWatcherEvent,
) {
    if reported.insert(key) && !baseline {
        events.push(event);
    }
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
pub fn apply_poll_observation(
    state: &PrBabysitState,
    obs: &PrPollObservation,
) -> PrPollStepOutcome {
    let baseline = is_state_stale(state, obs.now_epoch_secs);
    let mut next = state.clone();
    let mut events = Vec::new();

    let current_snapshot =
        build_check_gate_snapshot(&obs.head_sha, &obs.checks, &obs.required_checks);
    let check_gate_status =
        evaluate_check_gate_status(&current_snapshot, state.last_snapshot.as_ref());

    next.head_sha.clone_from(&obs.head_sha);
    next.base_oid.clone_from(&obs.base_oid);
    next.merge_state = obs.merge_state;
    next.last_snapshot = Some(current_snapshot.clone());
    next.last_poll_epoch_secs = Some(obs.now_epoch_secs);

    if let Some(terminal) =
        handle_terminal_pr_state(&mut next, obs, baseline, &mut events, check_gate_status)
    {
        return terminal;
    }

    let failing_check_names = emit_check_events(
        &mut next,
        obs,
        baseline,
        &mut events,
        &current_snapshot,
        check_gate_status,
    );
    let review_summary = evaluate_review_gate_summary(
        &obs.head_sha,
        &obs.pr_author,
        obs.viewer.as_deref(),
        &obs.checks,
        &obs.comments,
        &obs.reviews,
        &obs.review_threads,
    );
    emit_bot_completion_events(&mut next, obs, baseline, &mut events, &review_summary);
    let new_actionable_comments = emit_comment_events(&mut next, obs, baseline, &mut events);
    let overlapping_files = emit_drift_events(state, &mut next, obs, baseline, &mut events);

    let recommended_action = compute_recommended_action(
        &mut next,
        obs,
        baseline,
        &mut events,
        check_gate_status,
        failing_check_names,
        &review_summary,
        new_actionable_comments,
        overlapping_files,
    );

    PrPollStepOutcome {
        next_state: next,
        baseline_suppressed: baseline,
        events,
        check_gate_status,
        pending_gating_bots: review_summary.pending_gating_bots,
        unresolved_blocking_threads: review_summary.unresolved_blocking_threads,
        recommended_action,
    }
}

fn handle_terminal_pr_state(
    next: &mut PrBabysitState,
    obs: &PrPollObservation,
    baseline: bool,
    events: &mut Vec<PrWatcherEvent>,
    check_gate_status: CheckGateStatus,
) -> Option<PrPollStepOutcome> {
    if obs.merged {
        emit_once(
            events,
            &mut next.reported_keys,
            baseline,
            format!("merged:{}", obs.head_sha),
            PrWatcherEvent::PrMerged {
                head_sha: obs.head_sha.clone(),
            },
        );
        next.status = PrBabysitStatus::Merged;
        return Some(PrPollStepOutcome {
            next_state: next.clone(),
            baseline_suppressed: baseline,
            events: std::mem::take(events),
            check_gate_status,
            pending_gating_bots: Vec::new(),
            unresolved_blocking_threads: 0,
            recommended_action: BabysitAction::MarkMerged,
        });
    }
    if !obs.pr_state.trim().eq_ignore_ascii_case("open") {
        emit_once(
            events,
            &mut next.reported_keys,
            baseline,
            format!("closed:{}", obs.head_sha),
            PrWatcherEvent::PrClosed {
                head_sha: obs.head_sha.clone(),
            },
        );
        next.status = PrBabysitStatus::Stopped;
        let action = decide_fix_or_escalate(
            next.fix_rounds_used,
            next.max_fix_rounds,
            ActionableBlocker::PrClosed,
        );
        return Some(PrPollStepOutcome {
            next_state: next.clone(),
            baseline_suppressed: baseline,
            events: std::mem::take(events),
            check_gate_status,
            pending_gating_bots: Vec::new(),
            unresolved_blocking_threads: 0,
            recommended_action: action,
        });
    }
    None
}

fn emit_check_events(
    next: &mut PrBabysitState,
    obs: &PrPollObservation,
    baseline: bool,
    events: &mut Vec<PrWatcherEvent>,
    current_snapshot: &CheckGateSnapshot,
    check_gate_status: CheckGateStatus,
) -> Vec<String> {
    let collapsed = collapse_checks(&obs.checks);
    let mut failing_check_names = Vec::new();
    for (name, &bucket) in &current_snapshot.gating_checks {
        if matches!(bucket, CheckBucket::Fail | CheckBucket::Cancel) {
            failing_check_names.push(name.clone());
            let html_url = collapsed.get(name).and_then(|c| c.html_url.clone());
            let key = format!(
                "fail:{}:{}:{}",
                obs.head_sha,
                name,
                html_url.as_deref().unwrap_or("")
            );
            emit_once(
                events,
                &mut next.reported_keys,
                baseline,
                key,
                PrWatcherEvent::CheckFailed {
                    head_sha: obs.head_sha.clone(),
                    check_name: name.clone(),
                    bucket,
                    html_url,
                },
            );
        }
    }
    if check_gate_status == CheckGateStatus::Green {
        emit_once(
            events,
            &mut next.reported_keys,
            baseline,
            format!("checks:{}", obs.head_sha),
            PrWatcherEvent::ChecksGreen {
                head_sha: obs.head_sha.clone(),
            },
        );
    }
    failing_check_names
}

fn emit_bot_completion_events(
    next: &mut PrBabysitState,
    obs: &PrPollObservation,
    baseline: bool,
    events: &mut Vec<PrWatcherEvent>,
    review_summary: &ReviewGateSummary,
) {
    for bot in &review_summary.finished_gating_bots {
        emit_once(
            events,
            &mut next.reported_keys,
            baseline,
            format!("bot:{bot}:{}", obs.head_sha),
            PrWatcherEvent::GatingBotFinished {
                bot: bot.clone(),
                head_sha: obs.head_sha.clone(),
            },
        );
    }
    for bot in &review_summary.finished_advisory_bots {
        emit_once(
            events,
            &mut next.reported_keys,
            baseline,
            format!("advisory:{bot}:{}", obs.head_sha),
            PrWatcherEvent::AdvisoryBotFinished {
                bot: bot.clone(),
                head_sha: obs.head_sha.clone(),
            },
        );
    }
}

fn emit_comment_events(
    next: &mut PrBabysitState,
    obs: &PrPollObservation,
    baseline: bool,
    events: &mut Vec<PrWatcherEvent>,
) -> usize {
    let mut new_actionable = 0usize;
    for comment in &obs.comments {
        let kind = classify_actor(&comment.author, &obs.pr_author, obs.viewer.as_deref());
        match kind {
            ActorKind::SelfActor | ActorKind::StatusDeployBot | ActorKind::AdvisoryReviewBot => {}
            ActorKind::GatingReviewBot => {
                let digest = normalize_bot_summary_digest(&comment.body);
                let cid_key = comment.id.to_string();
                match next.bot_summaries.get(&cid_key) {
                    Some(prev_digest) if prev_digest != &digest => {
                        next.bot_summaries.insert(cid_key, digest.clone());
                        let bot = gating_bot_family(&comment.author)
                            .unwrap_or("gating_bot")
                            .to_owned();
                        emit_once(
                            events,
                            &mut next.reported_keys,
                            baseline,
                            format!("summary:{}:{digest}", comment.id),
                            PrWatcherEvent::GatingBotSummaryEdited {
                                comment_id: comment.id,
                                bot,
                                digest,
                            },
                        );
                    }
                    Some(_) => {}
                    None => {
                        next.bot_summaries.insert(cid_key, digest);
                    }
                }
            }
            ActorKind::Human => {
                if next.reported_keys.insert(format!("c:{}", comment.id)) && !baseline {
                    new_actionable += 1;
                    events.push(PrWatcherEvent::CommentReceived {
                        comment_id: comment.id,
                        author: comment.author.clone(),
                        actor_kind: kind,
                    });
                }
            }
        }
    }
    new_actionable
}

fn emit_drift_events(
    prev_state: &PrBabysitState,
    next: &mut PrBabysitState,
    obs: &PrPollObservation,
    baseline: bool,
    events: &mut Vec<PrWatcherEvent>,
) -> Vec<String> {
    let overlapping_files = detect_base_file_overlap(&obs.pr_files, &obs.base_diff_files);
    if !obs.base_oid.is_empty()
        && obs.base_oid != prev_state.base_oid
        && !overlapping_files.is_empty()
    {
        emit_once(
            events,
            &mut next.reported_keys,
            baseline,
            format!("base:{}", obs.base_oid),
            PrWatcherEvent::BaseOverlapDetected {
                base_oid: obs.base_oid.clone(),
                overlapping_files: overlapping_files.clone(),
            },
        );
    }
    if matches!(
        obs.merge_state,
        MergeStateStatus::Behind | MergeStateStatus::Dirty
    ) && obs.merge_state != prev_state.merge_state
    {
        emit_once(
            events,
            &mut next.reported_keys,
            baseline,
            format!(
                "merge:{:?}:{}:{}",
                obs.merge_state, obs.head_sha, obs.base_oid
            ),
            PrWatcherEvent::MergeStateTransition {
                merge_state: obs.merge_state,
                head_sha: obs.head_sha.clone(),
                base_oid: obs.base_oid.clone(),
            },
        );
    }
    overlapping_files
}

/// Deterministic deduplication key for the active set of unresolved blocking review threads
/// on `head_sha`, preventing repeated `ReviewFeedback` fix rounds from burning budget on the
/// exact same already-handled thread set.
pub fn review_feedback_handled_key(
    head_sha: &str,
    review_threads: &[PrReviewThread],
    pr_author: &str,
    viewer: Option<&str>,
) -> Option<String> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for thread in review_threads {
        if !thread.is_resolved
            && matches!(
                classify_actor(&thread.author, pr_author, viewer),
                ActorKind::Human | ActorKind::GatingReviewBot
            )
        {
            let tid = if thread.id.trim().is_empty() {
                format!(
                    "{}:{}:{}",
                    thread.author,
                    thread.path.as_deref().unwrap_or(""),
                    thread.line.unwrap_or(0)
                )
            } else {
                thread.id.trim().to_owned()
            };
            ids.insert(tid);
        }
    }
    if ids.is_empty() {
        None
    } else {
        let joined = ids.into_iter().collect::<Vec<_>>().join(",");
        Some(format!("review_handled:{}:{joined}", head_sha.trim()))
    }
}

fn decide_or_block(next: &mut PrBabysitState, blocker: ActionableBlocker) -> BabysitAction {
    let action = decide_fix_or_escalate(next.fix_rounds_used, next.max_fix_rounds, blocker);
    if matches!(action, BabysitAction::EscalateToUser { .. }) {
        next.status = PrBabysitStatus::Blocked;
    }
    action
}

fn emit_pr_ready(
    next: &mut PrBabysitState,
    head_sha: &str,
    baseline: bool,
    events: &mut Vec<PrWatcherEvent>,
) {
    emit_once(
        events,
        &mut next.reported_keys,
        baseline,
        format!("ready:{head_sha}"),
        PrWatcherEvent::PrReady {
            head_sha: head_sha.to_owned(),
        },
    );
}

#[allow(
    clippy::too_many_arguments,
    reason = "pure state-transition action selection across all PR poll signals"
)]
fn compute_recommended_action(
    next: &mut PrBabysitState,
    obs: &PrPollObservation,
    baseline: bool,
    events: &mut Vec<PrWatcherEvent>,
    check_gate_status: CheckGateStatus,
    failing_check_names: Vec<String>,
    review_summary: &ReviewGateSummary,
    new_actionable_comments: usize,
    overlapping_files: Vec<String>,
) -> BabysitAction {
    if check_gate_status == CheckGateStatus::Failing {
        return decide_or_block(
            next,
            ActionableBlocker::CiFailure {
                check_names: failing_check_names,
                is_infra_flake: false,
            },
        );
    }
    if obs.merge_state == MergeStateStatus::Dirty
        || (obs.merge_state == MergeStateStatus::Behind && !overlapping_files.is_empty())
    {
        return decide_or_block(
            next,
            ActionableBlocker::BaseDriftConflict {
                is_dirty: obs.merge_state == MergeStateStatus::Dirty,
                overlapping_files,
            },
        );
    }
    if check_gate_status != CheckGateStatus::Green {
        return BabysitAction::ContinueWatching;
    }

    match next.mode {
        PrBabysitMode::Off => BabysitAction::ContinueWatching,
        PrBabysitMode::UntilGreen => {
            next.status = PrBabysitStatus::Ready;
            emit_pr_ready(next, &obs.head_sha, baseline, events);
            BabysitAction::MarkReady
        }
        PrBabysitMode::UntilReady | PrBabysitMode::AutoMerge => {
            if review_summary.unresolved_blocking_threads > 0 {
                if let Some(handled_key) = review_feedback_handled_key(
                    &obs.head_sha,
                    &obs.review_threads,
                    &obs.pr_author,
                    obs.viewer.as_deref(),
                ) && next.reported_keys.contains(&handled_key)
                {
                    return BabysitAction::ContinueWatching;
                }
                return decide_or_block(
                    next,
                    ActionableBlocker::ReviewFeedback {
                        thread_count: review_summary.unresolved_blocking_threads,
                        comment_count: new_actionable_comments,
                    },
                );
            }
            if !review_summary.pending_gating_bots.is_empty() {
                return BabysitAction::ContinueWatching;
            }
            if obs.merge_state == MergeStateStatus::Behind {
                return decide_or_block(
                    next,
                    ActionableBlocker::BaseDriftConflict {
                        is_dirty: false,
                        overlapping_files,
                    },
                );
            }
            if next.mode == PrBabysitMode::AutoMerge && next.auto_merge_enabled {
                if !obs.is_draft
                    && matches!(
                        obs.merge_state,
                        MergeStateStatus::Clean | MergeStateStatus::HasHooks
                    )
                {
                    emit_pr_ready(next, &obs.head_sha, baseline, events);
                    return BabysitAction::AttemptAutoMerge;
                }
                return BabysitAction::ContinueWatching;
            }
            next.status = PrBabysitStatus::Ready;
            emit_pr_ready(next, &obs.head_sha, baseline, events);
            BabysitAction::MarkReady
        }
    }
}

/// Resolved PR-open and babysitting lifecycle plan derived from CLI `run` flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CliPrBabysitPlan {
    pub open_pr: bool,
    pub mode: PrBabysitMode,
    pub auto_merge_enabled: bool,
    pub max_fix_rounds: u32,
}

/// Pure resolver for CLI PR-open and babysitting flags (`--open-pr`, `--babysit-pr`,
/// `--no-babysit-pr`, `--babysit-max-fix-rounds`).
///
/// Defaults to safe watch+fix mode (`PrBabysitMode::UntilReady`, `auto_merge_enabled == false`)
/// whenever a PR is opened or babysitting is enabled, preserves explicit `--no-babysit-pr`
/// opt-out as `PrBabysitMode::Off`, never enables silent auto-merge, and rejects contradictory
/// flags or out-of-range fix-round budgets.
pub fn resolve_cli_pr_babysit_plan(
    open_pr: bool,
    babysit_pr: bool,
    no_babysit_pr: bool,
    max_fix_rounds: Option<u32>,
) -> Result<CliPrBabysitPlan, CoreError> {
    if babysit_pr && no_babysit_pr {
        return Err(CoreError::InvalidConfig(
            "cannot combine --babysit-pr and --no-babysit-pr".to_owned(),
        ));
    }
    if let Some(rounds) = max_fix_rounds
        && rounds > MAX_BABYSIT_FIX_ROUNDS
    {
        return Err(CoreError::InvalidConfig(format!(
            "babysit_max_fix_rounds ({rounds}) exceeds maximum allowed ({MAX_BABYSIT_FIX_ROUNDS})"
        )));
    }

    let mode = if no_babysit_pr {
        PrBabysitMode::Off
    } else if open_pr || babysit_pr {
        PrBabysitMode::UntilReady
    } else {
        PrBabysitMode::Off
    };

    Ok(CliPrBabysitPlan {
        open_pr,
        mode,
        auto_merge_enabled: false,
        max_fix_rounds: max_fix_rounds.unwrap_or(DEFAULT_BABYSIT_MAX_FIX_ROUNDS),
    })
}

/// Triage verdict for a single unresolved PR review thread, using T1's
/// [`crate::core::jev::PrCommentDisposition`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrCommentTriageVerdict {
    pub thread_id: String,
    pub disposition: PrCommentDisposition,
    pub confidence: f64,
    pub locked: bool,
    pub fallback_used: bool,
}

/// Result of applying confidence-gated PR-comment triage verdicts onto a `PrPollObservation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCommentTriageOutcome {
    pub observation: PrPollObservation,
    pub skipped_nit_thread_ids: Vec<String>,
    pub human_answer_threads: Vec<String>,
    pub actionable_thread_ids: Vec<String>,
    pub fallback_thread_ids: Vec<String>,
}

/// Pure confidence-gated application of `PrCommentTriageVerdict`s onto a live `PrPollObservation`.
///
/// - Locked verdicts (`!fallback_used && locked && confidence >= confidence_threshold`):
///   - `NonBlockingNit` / `Resolved`: marks the matching unresolved thread resolved so it does not
///     trigger a needless fix round, and records its id in `skipped_nit_thread_ids`.
///   - `ActionableFix`: keeps the thread unresolved/blocking and records its id in
///     `actionable_thread_ids`.
///   - `NeedsHumanAnswer`: records its id in `human_answer_threads` for clean escalation.
/// - Borderline (`confidence < confidence_threshold` or `!locked`) or `fallback_used == true`
///   verdicts NEVER suppress a thread: the thread remains untouched so deterministic
///   `classify_actor` / review-gate rules govern, and its id is recorded in `fallback_thread_ids`.
pub fn apply_comment_triage_to_observation(
    obs: &PrPollObservation,
    verdicts: &[PrCommentTriageVerdict],
    confidence_threshold: f64,
) -> PrCommentTriageOutcome {
    let mut observation = obs.clone();
    let mut skipped_nit_thread_ids = Vec::new();
    let mut human_answer_threads = Vec::new();
    let mut actionable_thread_ids = Vec::new();
    let mut fallback_thread_ids = Vec::new();

    let threshold_valid =
        confidence_threshold.is_finite() && (0.0..=1.0).contains(&confidence_threshold);

    for verdict in verdicts {
        let confidence_valid =
            verdict.confidence.is_finite() && (0.0..=1.0).contains(&verdict.confidence);
        let is_effective_lock = !verdict.fallback_used
            && verdict.locked
            && threshold_valid
            && confidence_valid
            && verdict.confidence >= confidence_threshold;

        if is_effective_lock {
            match verdict.disposition {
                PrCommentDisposition::NonBlockingNit | PrCommentDisposition::Resolved => {
                    for thread in &mut observation.review_threads {
                        if !thread.is_resolved && thread.id == verdict.thread_id {
                            thread.is_resolved = true;
                        }
                    }
                    if !skipped_nit_thread_ids.contains(&verdict.thread_id) {
                        skipped_nit_thread_ids.push(verdict.thread_id.clone());
                    }
                }
                PrCommentDisposition::ActionableFix => {
                    if !actionable_thread_ids.contains(&verdict.thread_id) {
                        actionable_thread_ids.push(verdict.thread_id.clone());
                    }
                }
                PrCommentDisposition::NeedsHumanAnswer => {
                    if !human_answer_threads.contains(&verdict.thread_id) {
                        human_answer_threads.push(verdict.thread_id.clone());
                    }
                }
            }
        } else if !fallback_thread_ids.contains(&verdict.thread_id) {
            fallback_thread_ids.push(verdict.thread_id.clone());
        }
    }

    PrCommentTriageOutcome {
        observation,
        skipped_nit_thread_ids,
        human_answer_threads,
        actionable_thread_ids,
        fallback_thread_ids,
    }
}

fn disposition_cache_token(disposition: PrCommentDisposition) -> &'static str {
    match disposition {
        PrCommentDisposition::ActionableFix => "actionable_fix",
        PrCommentDisposition::NeedsHumanAnswer => "needs_human_answer",
        PrCommentDisposition::NonBlockingNit => "non_blocking_nit",
        PrCommentDisposition::Resolved => "resolved",
    }
}

/// Deterministic 128-bit FNV-1a fingerprint of a review thread's content so cached Jev
/// triage verdicts survive cold reopen while any new or edited comment on the same thread
/// invalidates the earlier cached verdict.
pub fn pr_thread_triage_fingerprint(thread: &PrReviewThread) -> String {
    const FNV_OFFSET_BASIS_128: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const FNV_PRIME_128: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    fn update(mut h: u128, bytes: &[u8]) -> u128 {
        for &b in bytes {
            h ^= u128::from(b);
            h = h.wrapping_mul(FNV_PRIME_128);
        }
        h ^= 0xff;
        h.wrapping_mul(FNV_PRIME_128)
    }

    let mut hash = FNV_OFFSET_BASIS_128;
    hash = update(hash, thread.author.trim().as_bytes());
    hash = update(hash, thread.path.as_deref().unwrap_or("").as_bytes());
    let line_str = thread.line.map_or_else(String::new, |l| l.to_string());
    hash = update(hash, line_str.as_bytes());
    hash = update(hash, thread.body.as_bytes());
    format!("{hash:032x}")
}

/// Encodes a persisted `state.reported_keys` cache entry for a locked Jev thread disposition.
pub fn encode_cached_triage_key(
    head_sha: &str,
    thread: &PrReviewThread,
    disposition: PrCommentDisposition,
) -> String {
    let fp = pr_thread_triage_fingerprint(thread);
    format!(
        "jev_triage_v1:{}:{}:{fp}:{}",
        head_sha.trim(),
        thread.id.trim(),
        disposition_cache_token(disposition)
    )
}

/// Looks up a previously locked Jev thread disposition from `state.reported_keys` for the exact
/// `(head_sha, thread_id, content_fingerprint)` tuple.
pub fn lookup_cached_triage_disposition(
    reported_keys: &BTreeSet<String>,
    head_sha: &str,
    thread: &PrReviewThread,
) -> Option<PrCommentDisposition> {
    let fp = pr_thread_triage_fingerprint(thread);
    let prefix = format!(
        "jev_triage_v1:{}:{}:{fp}:",
        head_sha.trim(),
        thread.id.trim()
    );
    reported_keys.iter().find_map(|key| {
        key.strip_prefix(&prefix)
            .and_then(PrCommentDisposition::parse)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_outbound_pr_text_handles_multibyte_utf8_across_marker_boundaries() {
        let input =
            "Actually, this panics on empty slices — please fix! bearer sk-1234567890abcdef";
        let scrubbed = sanitize_outbound_pr_text(input, &[]);
        assert!(scrubbed.contains("empty slices — please fix!"));
        assert!(!scrubbed.contains("sk-1234567890abcdef"));
    }

    #[test]
    fn cached_triage_key_hits_for_same_body_and_invalidates_on_edit() {
        let mut thread = PrReviewThread {
            id: "rt-1".to_owned(),
            is_resolved: false,
            author: "alice".to_owned(),
            path: Some("src/lib.rs".to_owned()),
            line: Some(10),
            body: "tiny nit".to_owned(),
        };
        let key = encode_cached_triage_key("abc123", &thread, PrCommentDisposition::NonBlockingNit);
        let mut reported = BTreeSet::new();
        reported.insert(key);

        assert_eq!(
            lookup_cached_triage_disposition(&reported, "abc123", &thread),
            Some(PrCommentDisposition::NonBlockingNit)
        );
        assert_eq!(
            lookup_cached_triage_disposition(&reported, "def456", &thread),
            None
        );

        thread.body = "Actually this panics — please fix!".to_owned();
        assert_eq!(
            lookup_cached_triage_disposition(&reported, "abc123", &thread),
            None
        );
    }
}
