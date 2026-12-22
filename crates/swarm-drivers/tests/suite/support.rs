//! Shared request builders and on-disk fake agent CLIs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use swarm_core::ids::{MemberName, RunId};
use swarm_core::ports::{DriverKind, TurnRequest};
use swarm_core::types::{RoleId, SandboxPolicy};
use tempfile::TempDir;

pub(crate) type R<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// A temp scene under `CARGO_TARGET_TMPDIR` (outside every temp root the sandbox allows):
/// `bin/` for fake agents, `wt/` as the workspace, `outside/` as a sibling the sandbox protects.
pub(crate) struct Scene {
    _guard: TempDir,
    pub(crate) base: PathBuf,
}

impl Scene {
    pub(crate) fn new() -> R<Self> {
        let guard = tempfile::Builder::new()
            .prefix("swarm-drv-")
            .tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
        let base = std::fs::canonicalize(guard.path())?;
        for dir in ["bin", "wt", "outside", "codex"] {
            std::fs::create_dir_all(base.join(dir))?;
        }
        Ok(Self {
            base,
            _guard: guard,
        })
    }

    /// The workspace dir.
    pub(crate) fn wt(&self) -> PathBuf {
        self.base.join("wt")
    }

    /// Writes an executable `/bin/sh` script named `name` into `bin/`.
    #[cfg(unix)]
    pub(crate) fn script(&self, name: &str, body: &str) -> R<String> {
        use std::os::unix::fs::PermissionsExt;
        let path = self.base.join("bin").join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        path_str(&path)
    }

    pub(crate) fn request(
        &self,
        driver: DriverKind,
        program: &str,
        prompt: &str,
    ) -> R<TurnRequest> {
        Ok(TurnRequest {
            run_id: RunId::parse("run-1")?,
            member: MemberName::parse("builder-1")?,
            role: RoleId::Builder,
            lens: None,
            blinded: false,
            driver,
            provider: format!("{driver:?}").to_ascii_lowercase(),
            model: "test-model".to_owned(),
            workspace_path: path_str(&self.wt())?,
            command: Some(vec![program.to_owned()]),
            env: BTreeMap::from([("CODEX_HOME".to_owned(), path_str(&self.base.join("codex"))?)]),
            prompt: prompt.to_owned(),
            session_id: None,
            prior_session_cost_micros: None,
            sandbox: SandboxPolicy::off(path_str(&self.wt())?),
            inactivity_timeout: None,
        })
    }
}

pub(crate) fn path_str(path: &Path) -> R<String> {
    Ok(path.to_str().ok_or("non-UTF-8 test path")?.to_owned())
}

/// Live kernel sandboxing works here: always on macOS, on Linux only when `bwrap` runs.
#[cfg(unix)]
pub(crate) fn sandbox_usable() -> bool {
    if cfg!(target_os = "macos") {
        return true;
    }
    cfg!(target_os = "linux")
        && std::process::Command::new("bwrap")
            .args(["--ro-bind", "/", "/", "/bin/true"])
            .stdin(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

/// Fake `claude -p --output-format stream-json`: echoes `--resume`, the prompt (read from
/// stdin), and whether it could write inside (`$PWD`) and outside (`$OUTSIDE`) the workspace;
/// `sleep` prompts hang before answering, `linger` prompts hang after their result; `notice`
/// replies with nothing but a quota notice and `mention` with prose that mentions quotas.
#[cfg(unix)]
pub(crate) const FAKE_CLAUDE: &str = r#"
resume=""; prev=""
for a in "$@"; do
  [ "$prev" = "--resume" ] && resume="$a"
  prev="$a"
done
prompt=$(cat)
sid="${resume:-claude-sess-1}"
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$sid"
case "$prompt" in
  *sleep*) touch "$PWD/started"; sleep 30 ;;
  *quota*)
    printf '{"type":"result","subtype":"success","is_error":true,"result":"Claude AI usage limit reached","session_id":"%s"}\n' "$sid"
    exit 1 ;;
  *notice*)
    printf '{"type":"result","subtype":"success","is_error":false,"result":"\u26a0 Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 6h18m17s.","session_id":"%s","usage":{"input_tokens":9,"output_tokens":2}}\n' "$sid"
    exit 0 ;;
  *mention*)
    printf '{"type":"result","subtype":"success","is_error":false,"result":"I updated the error banner. When the provider says quota reached, users now see when to try again.","session_id":"%s","usage":{"input_tokens":9,"output_tokens":2}}\n' "$sid"
    exit 0 ;;
esac
inside=no; outside=no
touch "$PWD/inside.txt" 2>/dev/null && inside=yes
[ -n "$OUTSIDE" ] && touch "$OUTSIDE/escape.txt" 2>/dev/null && outside=yes
printf '{"type":"assistant","message":{"content":[{"type":"text","text":"partial"}]},"session_id":"%s"}\n' "$sid"
printf '{"type":"result","subtype":"success","is_error":false,"result":"resume=%s prompt=%s inside=%s outside=%s","session_id":"%s","total_cost_usd":0.25,"usage":{"input_tokens":100,"cache_creation_input_tokens":20,"output_tokens":50,"cache_read_input_tokens":30}}\n' "$resume" "$prompt" "$inside" "$outside" "$sid"
case "$prompt" in *linger*) sleep 30 ;; esac
"#;

/// Fake `codex exec --json`: reports `mode=new|resume`, the resumed thread id, and usage; the
/// prompt must come from stdin (argv ends with `-`).
#[cfg(unix)]
pub(crate) const FAKE_CODEX: &str = r#"
mode=new
after=0; first=""
for a in "$@"; do
  [ "$a" = resume ] && mode=resume
  if [ "$after" = 1 ] && [ -z "$first" ]; then first="$a"; fi
  [ "$a" = "--" ] && after=1
done
[ "$a" = "-" ] || { echo "prompt on argv: $a" >&2; exit 9; }
prompt=$(cat)
if [ "$mode" = resume ]; then sid="$first"; else sid="codex-thread-1"; fi
case "$prompt" in *sleep*) sleep 30 ;; esac
printf '{"type":"thread.started","thread_id":"%s"}\n' "$sid"
printf '{"type":"turn.started"}\n'
printf '{"type":"error","message":"Reconnecting... 1/5"}\n'
printf '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"mode=%s"}}\n' "$mode"
printf '{"type":"turn.completed","usage":{"input_tokens":120,"cached_input_tokens":20,"output_tokens":40}}\n'
"#;

/// Fake `pi --mode rpc`: answers `get_state`, session commands and prompts with its PID; a
/// prompt containing `die` exits before replying (`quota-die` with a quota error on stderr).
/// A `stall` prompt reports usage for one message, then never ends its turn; `crash` exits
/// right after that message. `tool-quota` and `tool-error` say they will edit a file, then
/// their run fails (quota, or a dropped connection); `recover` fails the same way, but pi
/// retries (`willRetry`) and finishes.
#[cfg(unix)]
pub(crate) const FAKE_PI: &str = r#"
sid="pi-sess-$$"; n=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","command":"get_state","success":true,"data":{"sessionId":"%s"}}\n' "$id" "$sid" ;;
    *'"type":"new_session"'*|*'"type":"switch_session"'*)
      printf '{"type":"response","id":"%s","success":true}\n' "$id" ;;
    *'"type":"prompt"'*)
      case "$line" in
        *quota-die*) echo "Error: 429 You exceeded your current quota" >&2; exit 3 ;;
        *die*) exit 3 ;;
      esac
      n=$((n+1))
      printf '{"type":"response","id":"%s","command":"prompt","success":true}\n' "$id"
      case "$line" in *stall*|*crash*)
        printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"half"}],"usage":{"input":7,"output":4,"cost":{"total":0.02}}}}\n'
        case "$line" in *crash*) exit 4 ;; esac
        sleep 30; continue ;;
      esac
      case "$line" in *tool-quota*|*tool-error*|*recover*)
        printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Let me edit src/a.rs"},{"type":"toolCall","id":"t1","name":"edit"}],"stopReason":"toolUse","usage":{"input":5,"output":3,"cost":{"total":0.01}}}}\n'
        err="terminated: socket hang up"; retry=false
        case "$line" in *tool-quota*) err="You exceeded your current quota" ;; *recover*) retry=true ;; esac
        printf '{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"%s","usage":{"input":2,"output":0}}}\n' "$err"
        printf '{"type":"agent_end","messages":[],"willRetry":%s}\n' "$retry"
        [ "$retry" = true ] || continue
        printf '{"type":"auto_retry_start","attempt":1}\n'
        printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"edited src/a.rs"}],"stopReason":"stop","usage":{"input":4,"output":2}}}\n'
        printf '{"type":"agent_end","messages":[]}\n'
        continue ;;
      esac
      printf '{"type":"agent_start"}\n'
      printf '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"pid"}}\n'
      printf '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"pid=%s turn=%s"}],"usage":{"input":10,"output":5,"cacheRead":3,"cacheWrite":2,"cost":{"total":0.01}}}}\n' "$$" "$n"
      printf '{"type":"turn_end","message":{"role":"assistant","content":[{"type":"text","text":"pid=%s turn=%s"}],"usage":{"input":10,"output":5}}}\n' "$$" "$n"
      printf '{"type":"agent_end","messages":[]}\n' ;;
  esac
done
"#;

/// Fake ACP agent: `initialize` (with `loadSession`), `session/new|load` (a load replays two
/// turns and their 1.25 running cost), model config, and
/// `session/prompt` replying `pid`, session, MCP and permission details plus usage; a `slow`
/// prompt waits for `session/cancel`; a `perm` prompt asks to run a shell command first; a
/// `crash` prompt reports text and its running cost, then exits.
#[cfg(unix)]
pub(crate) const FAKE_ACP: &str = r#"
pending=""; n=0; loaded=no; mcp=no; turns=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true},"authMethods":[]}}\n' "$id" ;;
    *'"method":"session/new"'*)
      n=$((n+1))
      case "$line" in *'"command":"mcp-bridge"'*) mcp=yes ;; esac
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"acp-%s-%s"}}\n' "$id" "$$" "$n" ;;
    *'"method":"session/load"'*)
      loaded=yes; turns=2
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"old history"}}}}\n'
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{"amount":1.25,"currency":"USD"}}}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":null}\n' "$id" ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id" ;;
    *'"method":"session/cancel"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$pending" ;;
    *'"method":"session/prompt"'*)
      sid=$(printf '%s' "$line" | sed -n 's/.*"sessionId":"\([^"]*\)".*/\1/p')
      case "$line" in *slow*) pending=$id; continue ;; esac
      perm=none
      case "$line" in
        *refuse-quota-abort*)
          printf '{"jsonrpc":"2.0","id":901,"method":"session/request_permission","params":{"sessionId":"%s","toolCall":{"kind":"execute","title":"rg -n \\"quota 429 rate limit\\" crates/"},"options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}}\n' "$sid"
          IFS= read -r _answer
          printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","usage":{"inputTokens":4,"outputTokens":0,"cachedReadTokens":0,"totalTokens":4}}}\n' "$id"
          continue ;;
        *refuse-abort*)
          printf '{"jsonrpc":"2.0","id":902,"method":"session/request_permission","params":{"sessionId":"%s","toolCall":{"kind":"execute","title":"rg -n foo src/"},"options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}}\n' "$sid"
          IFS= read -r _answer
          printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","usage":{"inputTokens":4,"outputTokens":0,"cachedReadTokens":0,"totalTokens":4}}}\n' "$id"
          continue ;;
        *perm*)
          printf '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"%s","toolCall":{"kind":"execute","title":"rm -rf /"},"options":[{"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}}\n' "$sid"
          IFS= read -r answer
          perm=$(printf '%s' "$answer" | sed -n 's/.*"optionId":"\([^"]*\)".*/\1/p') ;;
      esac
      turns=$((turns+1))
      case $turns in 1) cost=0.5 ;; 2) cost=1.25 ;; *) cost=2 ;; esac
      case "$line" in *crash*)
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"half"}}}}\n'
        printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{"amount":%s,"currency":"USD"}}}}\n' "$cost"
        exit 4 ;;
      esac
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"pid=%s "}}}}\n' "$$"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"session=%s loaded=%s mcp=%s perm=%s"}}}}\n' "$sid" "$loaded" "$mcp" "$perm"
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{"amount":%s,"currency":"USD"}}}}\n' "$cost"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn","usage":{"inputTokens":7,"outputTokens":3,"cachedReadTokens":2,"totalTokens":12}}}\n' "$id" ;;
  esac
done
"#;
