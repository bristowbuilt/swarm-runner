pub mod acp;
pub mod claude_cli;
pub mod codex_cli;
pub mod pi_rpc;

use std::path::{Path, PathBuf};
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::adapters::drivers::acp::AcpDriver;
use crate::adapters::drivers::claude_cli::ClaudeCliDriver;
use crate::adapters::drivers::codex_cli::CodexCliDriver;
use crate::adapters::drivers::pi_rpc::PiRpcDriver;
use crate::adapters::provider::ProviderError;
use crate::core::providers::Billing;
use crate::core::reasoning::ReasoningEffort;
use crate::core::types::{MemberName, RoleId};

/// Real-time worker activity delta streamed from ACP, Claude, Codex, or Pi drivers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityEvent {
    pub kind: String,
    pub summary: String,
}

/// Image attachment persisted on disk for multimodal delivery to ACP / Claude CLI drivers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAttachment {
    pub filename: String,
    pub mime_type: String,
    pub path: PathBuf,
    pub size_bytes: usize,
}

/// Input for a single worker turn (either initial cold/forked turn or subsequent board wakeup).
#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub member: MemberName,
    pub role: RoleId,
    pub driver: String,
    pub model: String,
    pub acp_command: Vec<String>,
    /// Subscription or API key for this turn; `None` is automatic.
    pub billing: Option<Billing>,
    pub cwd: PathBuf,
    pub run_dir: PathBuf,
    pub system_prompt: String,
    pub user_message: String,
    pub attachments: Vec<TurnAttachment>,
    pub mcp_url: String,
    pub mcp_token: String,
    pub resume_session_id: Option<String>,
    pub fork_session: bool,
    pub read_only: bool,
    pub keep_warm: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub activity_tx: Option<mpsc::UnboundedSender<ActivityEvent>>,
}

impl TurnRequest {
    /// Whether this turn runs with no shell at all and only read/search tools: a scout's, or a
    /// blind council member's ([`crate::core::council::is_blind_council_member`]). Other
    /// read-only turns, such as the Advisor's, keep a shell for read-only commands.
    pub fn is_shell_denied(&self) -> bool {
        self.role == RoleId::Scout
            || crate::core::council::is_blind_council_member(self.member.as_str())
    }
}

/// Outcome of a single worker turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub session_id: Option<String>,
    pub final_text: String,
    pub quota_exhausted: bool,
}

pub type BoxTurnFuture<'a> =
    Pin<Box<dyn Future<Output = Result<TurnOutcome, ProviderError>> + Send + 'a>>;

pub type BoxUnitFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// Object-safe async turn executor so `SwarmSupervisor` works with real Claude/ACP drivers
/// AND deterministic mock drivers in tests.
pub trait TurnExecutor: Send + Sync {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_>;

    /// Optionally binds this executor to an explicit `hub_home` directory (for example when
    /// `SwarmHub::open` is launched with `--hub-home <dir>`). Default is a no-op so custom
    /// and mock executors require no changes.
    fn bind_hub_home(&self, _hub_home: &Path) {}

    /// Releases and terminates any warm long-lived worker subprocess for `(run_dir, member)`.
    fn release_worker<'a>(
        &'a self,
        _run_dir: &'a Path,
        _member: &'a MemberName,
    ) -> BoxUnitFuture<'a> {
        Box::pin(async {})
    }

    /// Releases and terminates all warm worker subprocesses belonging to `run_dir`.
    fn shutdown_run<'a>(&'a self, _run_dir: &'a Path) -> BoxUnitFuture<'a> {
        Box::pin(async {})
    }
}

/// Resolved runtime driver backing a worker or advisor turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedDriverKind {
    Acp,
    Claude,
    Codex,
    Pi,
}

/// Deterministically resolves a configured `driver` identifier to one of the four supported
/// runtime drivers (`acp`, `claude`, `codex`, `pi`), defaulting unrecognized strings to `Claude`
/// for backward compatibility.
pub fn resolve_driver_kind(driver: &str) -> ResolvedDriverKind {
    match driver.trim().to_ascii_lowercase().as_str() {
        "acp" => ResolvedDriverKind::Acp,
        "codex" => ResolvedDriverKind::Codex,
        "pi" => ResolvedDriverKind::Pi,
        _ => ResolvedDriverKind::Claude,
    }
}

/// Production multi-driver router supporting ACP stdio binaries, Claude CLI, Codex CLI, and Pi RPC.
#[derive(Debug, Default)]
pub struct MultiDriverExecutor {
    claude: ClaudeCliDriver,
    acp: AcpDriver,
    codex: CodexCliDriver,
    pi: PiRpcDriver,
}

impl MultiDriverExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_hub_home(hub_home: PathBuf) -> Self {
        Self {
            claude: ClaudeCliDriver::with_hub_home(hub_home.clone()),
            acp: AcpDriver::with_hub_home(hub_home.clone()),
            codex: CodexCliDriver::with_hub_home(hub_home.clone()),
            pi: PiRpcDriver::with_hub_home(hub_home),
        }
    }
}

impl TurnExecutor for MultiDriverExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            match resolve_driver_kind(&req.driver) {
                ResolvedDriverKind::Acp => self.acp.run_turn(req).await,
                ResolvedDriverKind::Claude => self.claude.run_turn(req).await,
                ResolvedDriverKind::Codex => self.codex.run_turn(req).await,
                ResolvedDriverKind::Pi => self.pi.run_turn(req).await,
            }
        })
    }

    fn bind_hub_home(&self, hub_home: &Path) {
        self.claude.bind_hub_home(hub_home);
        self.acp.bind_hub_home(hub_home);
        self.codex.bind_hub_home(hub_home);
        self.pi.bind_hub_home(hub_home);
    }

    fn release_worker<'a>(
        &'a self,
        run_dir: &'a Path,
        member: &'a MemberName,
    ) -> BoxUnitFuture<'a> {
        Box::pin(async move {
            self.acp.release_worker(run_dir, member).await;
            self.pi.release_worker(run_dir, member).await;
        })
    }

    fn shutdown_run<'a>(&'a self, run_dir: &'a Path) -> BoxUnitFuture<'a> {
        Box::pin(async move {
            self.acp.shutdown_run(run_dir).await;
            self.pi.shutdown_run(run_dir).await;
        })
    }
}

/// Shared heuristic detecting model quota / credit exhaustion across CLI and ACP drivers.
///
/// The text cannot tell a short per-minute throttle that mentions "quota" (Gemini's
/// `429 RESOURCE_EXHAUSTED ... check quota`) from a used-up allowance, so the supervisor first
/// retries a quota error on the same model like a rate limit and fails the member over to the
/// next model only when the retries are used up.
pub fn looks_like_quota_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("quota") || lower.contains("credit balance") || lower.contains("usage limit")
}

/// Shared heuristic detecting transient provider throttling (rate limits, overload) that is not
/// quota exhaustion.
///
/// Pass the provider's own reason text, not a formatted error that embeds member names. A bare
/// `429` / `529` only counts in an HTTP or status context (`HTTP 429`, `HTTP/1.1 429`,
/// `status: 529`, `529 Overloaded`), so a worker named `builder-429` or a path like
/// `src/foo.rs:429` does not.
pub fn looks_like_rate_limit(text: &str) -> bool {
    if looks_like_quota_error(text) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let has_status_code = tokens.iter().enumerate().any(|(i, code)| {
        if !matches!(*code, "429" | "529") {
            return false;
        }
        // Skip an HTTP version (`HTTP/1.1 429`, `HTTP/2 429`) to the word before the code.
        let before = tokens[..i]
            .iter()
            .rev()
            .find(|t| !matches!(**t, "0" | "1" | "2" | "3"));
        before.is_some_and(|t| matches!(*t, "http" | "status" | "code" | "error" | "statuscode"))
            || tokens.get(i + 1) == Some(&"overloaded")
    });
    has_status_code
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("rate-limit")
        || lower.contains("too many requests")
        || lower.contains("resource_exhausted")
        || lower.contains("overloaded_error")
        || lower.contains("is overloaded")
        || lower.contains("is currently overloaded")
}

#[cfg(test)]
mod tests {
    use super::{
        ResolvedDriverKind, looks_like_quota_error, looks_like_rate_limit, resolve_driver_kind,
    };

    #[test]
    fn resolve_driver_kind_routes_all_four_drivers_deterministically() {
        assert_eq!(resolve_driver_kind("acp"), ResolvedDriverKind::Acp);
        assert_eq!(resolve_driver_kind(" ACP "), ResolvedDriverKind::Acp);
        assert_eq!(resolve_driver_kind("claude"), ResolvedDriverKind::Claude);
        assert_eq!(resolve_driver_kind("Claude"), ResolvedDriverKind::Claude);
        assert_eq!(resolve_driver_kind("codex"), ResolvedDriverKind::Codex);
        assert_eq!(resolve_driver_kind(" CODEX\n"), ResolvedDriverKind::Codex);
        assert_eq!(resolve_driver_kind("pi"), ResolvedDriverKind::Pi);
        assert_eq!(resolve_driver_kind("Pi"), ResolvedDriverKind::Pi);
        assert_eq!(resolve_driver_kind(""), ResolvedDriverKind::Claude);
        assert_eq!(resolve_driver_kind("unknown"), ResolvedDriverKind::Claude);
    }

    #[test]
    fn provider_errors_classify_as_rate_limit_quota_or_neither() {
        #[derive(Debug, PartialEq)]
        enum Kind {
            RateLimit,
            Quota,
            Neither,
            Both,
        }
        let classify =
            |text: &str| match (looks_like_quota_error(text), looks_like_rate_limit(text)) {
                (true, false) => Kind::Quota,
                (false, true) => Kind::RateLimit,
                (false, false) => Kind::Neither,
                (true, true) => Kind::Both,
            };
        let cases = [
            ("HTTP 429 Too Many Requests", Kind::RateLimit),
            ("HTTP/1.1 429 Too Many Requests", Kind::RateLimit),
            ("HTTP/2 429", Kind::RateLimit),
            ("status: 429", Kind::RateLimit),
            ("Error code: 529", Kind::RateLimit),
            ("API Error: 529 overloaded_error", Kind::RateLimit),
            ("529 Overloaded", Kind::RateLimit),
            ("The server is currently overloaded", Kind::RateLimit),
            (
                "The model is overloaded. Please try again later.",
                Kind::RateLimit,
            ),
            ("grpc status RESOURCE_EXHAUSTED", Kind::RateLimit),
            ("rate_limit_error", Kind::RateLimit),
            ("rate-limit exceeded, retry later", Kind::RateLimit),
            // Gemini's per-minute throttle mentions quota; it is retried before any failover.
            (
                "429 RESOURCE_EXHAUSTED: Resource has been exhausted (e.g. check quota).",
                Kind::Quota,
            ),
            (
                "Quota exceeded for quota metric 'Generate Content API requests per minute'",
                Kind::Quota,
            ),
            ("Error 429: insufficient_quota", Kind::Quota),
            ("Your credit balance is too low", Kind::Quota),
            ("Claude AI usage limit reached", Kind::Quota),
            (
                "transport error for '@builder-429': stream closed",
                Kind::Neither,
            ),
            ("panicked at src/foo.rs:429:7", Kind::Neither),
            ("input tokens: 429, output tokens: 529", Kind::Neither),
            ("trace-id=42900 transient retry", Kind::Neither),
            ("529 tests passed", Kind::Neither),
            ("warning: overloaded method `parse`", Kind::Neither),
            ("clean turn completed", Kind::Neither),
        ];
        for (text, want) in cases {
            assert_eq!(classify(text), want, "{text}");
        }
    }
}
