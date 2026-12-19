//! Declared child environment and stable `PATH` construction for checks and agents.
//!
//! No check or agent inherits the Hub launcher's arbitrary environment. Instead, every child
//! receives an explicit environment built from an allowlist (OS identity, toolchain variables,
//! agent CLI auth for agents only, and owner-configured `[env].passthrough`), plus an explicit
//! `PATH` that is stable whether the Hub started from a terminal, `launchd`, or another agent.

use std::collections::BTreeMap;
#[cfg(not(windows))]
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::OnceLock;

use swarm_core::config::EnvConfig;

use crate::platform::user_home_dir;

/// Which category of child subprocess is being launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildEnvKind {
    /// Verification check (jigs, `[checks]`, project checks, spec/red tests).
    /// Never receives agent provider API keys unless explicitly listed in owner `[env].passthrough`.
    Check,
    /// Coding agent CLI turn (Claude, Codex, Pi, ACP).
    Agent,
}

/// Core OS, locale, temp and XDG variables every child needs.
const CORE_OS_VARS: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
];

/// Windows OS and system-layout variables needed by builds, COM/registry lookups, and shells.
#[cfg(windows)]
const WINDOWS_OS_VARS: &[&str] = &[
    "USERPROFILE",
    "USERNAME",
    "USERDOMAIN",
    "HOMEDRIVE",
    "HOMEPATH",
    "PUBLIC",
    "APPDATA",
    "LOCALAPPDATA",
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "OS",
    "PROGRAMDATA",
    "ALLUSERSPROFILE",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "COMMONPROGRAMW6432",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_ARCHITEW6432",
    "NUMBER_OF_PROCESSORS",
];

/// Windows MSVC / Visual Studio Developer Prompt variables.
#[cfg(windows)]
const WINDOWS_TOOLCHAIN_VARS: &[&str] = &[
    "VCINSTALLDIR",
    "VSINSTALLDIR",
    "VCToolsInstallDir",
    "VCToolsVersion",
    "VSCMD_ARG_TGT_ARCH",
    "VSCMD_ARG_HOST_ARCH",
    "WindowsSdkDir",
    "WindowsSDKVersion",
    "UCRTVersion",
    "LIB",
    "INCLUDE",
    "LINK",
    "CL",
];

/// Toolchain, build, TLS certificate and proxy variables needed by builds and checks.
const TOOLCHAIN_VARS: &[&str] = &[
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "RUSTC_WRAPPER",
    "SCCACHE_DIR",
    "SCCACHE_CACHE_SIZE",
    "CC",
    "CXX",
    "AR",
    "SDKROOT",
    "DEVELOPER_DIR",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "NVM_DIR",
    "VOLTA_HOME",
    "FNM_DIR",
    "PYENV_ROOT",
    "GOPATH",
    "GOMODCACHE",
    "JAVA_HOME",
    "TLA2TOOLS_JAR",
    "PKG_CONFIG_PATH",
    "CPATH",
    "LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
];

/// Agent CLI provider auth and config variables (passed to agents, never checks).
const AGENT_PROVIDER_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CONFIG_DIR",
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "CODEX_HOME",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENROUTER_API_KEY",
    "DEEPSEEK_API_KEY",
    "XAI_API_KEY",
    "MISTRAL_API_KEY",
    "GROQ_API_KEY",
    "CEREBRAS_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "PI_CODING_AGENT_DIR",
];

static LOGIN_PATH_CACHE: OnceLock<String> = OnceLock::new();

/// Whether [`login_shell_path`] has already been probed and cached in this process.
pub fn is_login_shell_path_warm() -> bool {
    LOGIN_PATH_CACHE.get().is_some()
}

/// The `PATH` children run with, computed once per process: the user's login-shell `PATH`
/// (probed cleanly even when `$SHELL` is unset, as under `launchd`), then standard user tool
/// dirs (`~/.bun/bin`, `~/.cargo/bin`, `~/.local/bin`, `~/.volta/bin`, `~/.npm-global/bin`,
/// `~/.opencode/bin`, shims, rustup toolchains, Homebrew, system), then non-transient entries
/// of this process's `PATH`. Transient entries under `/tmp`, `/var/folders` or `.t3/userdata`
/// are dropped so sandboxed children or launcher sessions never pollute it.
pub fn login_shell_path() -> String {
    LOGIN_PATH_CACHE.get_or_init(compute_path).clone()
}

/// The explicit `PATH` reaching checks and agents: owner `[env].path` directories prepended
/// onto [`login_shell_path`], deduplicated.
pub fn declared_path(extra_dirs: &[String]) -> String {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let mut entries: Vec<String> = Vec::new();
    for dir in extra_dirs {
        let dir = dir.trim();
        if !dir.is_empty() && !entries.iter().any(|e| e == dir) {
            entries.push(dir.to_owned());
        }
    }
    for dir in login_shell_path().split(sep) {
        let dir = dir.trim();
        if !dir.is_empty() && !entries.iter().any(|e| e == dir) {
            entries.push(dir.to_owned());
        }
    }
    entries.join(sep)
}

/// Builds the complete declared environment for a child process of `kind` from the current
/// host environment, owner `cfg` (`[env]`), and caller `extra_env`.
pub fn declared_env(
    kind: ChildEnvKind,
    cfg: &EnvConfig,
    extra_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let base_path = declared_path(&cfg.path);
    declared_env_from(kind, cfg, extra_env, |k| std::env::var(k).ok(), &base_path)
}

/// Pure core of [`declared_env`]: reads host values via `host_lookup`, keeping it testable
/// without mutating process globals.
pub fn declared_env_from<F>(
    kind: ChildEnvKind,
    cfg: &EnvConfig,
    extra_env: &BTreeMap<String, String>,
    host_lookup: F,
    base_path: &str,
) -> BTreeMap<String, String>
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = BTreeMap::new();
    let mut allow = |name: &str| {
        if let Some(val) = host_lookup(name) {
            out.insert(name.to_owned(), val);
        }
    };
    for &var in CORE_OS_VARS {
        allow(var);
    }
    for &var in TOOLCHAIN_VARS {
        allow(var);
    }
    #[cfg(windows)]
    for &var in WINDOWS_OS_VARS.iter().chain(WINDOWS_TOOLCHAIN_VARS) {
        allow(var);
    }
    if kind == ChildEnvKind::Agent {
        for &var in AGENT_PROVIDER_VARS {
            allow(var);
        }
    }
    for var in &cfg.passthrough {
        let name = var.trim();
        if !name.is_empty() {
            allow(name);
        }
    }
    if !base_path.is_empty() {
        out.insert("PATH".to_owned(), base_path.to_owned());
    }
    for (k, v) in extra_env {
        out.insert(k.clone(), v.clone());
    }
    #[cfg(windows)]
    if out.get("PATHEXT").is_none_or(String::is_empty) {
        out.insert("PATHEXT".to_owned(), crate::win::DEFAULT_PATHEXT.to_owned());
    }
    out
}

/// Sorted variable names present in `env` (never values, which may hold secrets).
pub fn env_var_names(env: &BTreeMap<String, String>) -> Vec<String> {
    env.keys().cloned().collect()
}

#[cfg(not(windows))]
fn compute_path() -> String {
    let home_path = user_home_dir();
    let home = home_path.as_ref().map(|h| h.to_string_lossy().into_owned());
    let mut standard: Vec<String> = home
        .iter()
        .flat_map(|h| {
            [
                ".bun/bin",
                ".cargo/bin",
                ".local/bin",
                ".volta/bin",
                ".npm-global/bin",
                ".opencode/bin",
                ".asdf/shims",
                ".mise/shims",
                ".pyenv/shims",
            ]
            .map(|r| format!("{h}/{r}"))
        })
        .collect();
    if let Some(home_dir) = &home_path {
        standard.extend(rustup_toolchain_bins(home_dir));
    }
    standard.extend(
        [
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .map(str::to_owned),
    );
    let login = discover_login_shell_path().unwrap_or_default();
    let current = std::env::var("PATH").unwrap_or_default();
    let mut entries: Vec<String> = Vec::new();
    let all = login
        .split(':')
        .map(str::to_owned)
        .chain(standard)
        .chain(current.split(':').map(str::to_owned));
    for entry in all {
        let entry = entry.trim().to_owned();
        if entry.starts_with('/') && !is_transient_unix_entry(&entry) && !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    entries.join(":")
}

#[cfg(windows)]
fn compute_path() -> String {
    let var = |k: &str| std::env::var(k).ok();
    let home = user_home_dir().map(|h| h.to_string_lossy().into_owned());
    let pf = var("ProgramFiles").or_else(|| var("PROGRAMFILES"));
    crate::win::augment_windows_path(
        &var("PATH").unwrap_or_default(),
        home.as_deref(),
        var("APPDATA").as_deref(),
        pf.as_deref(),
    )
}

#[cfg(not(windows))]
#[doc(hidden)]
pub fn rustup_toolchain_bins(home: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(home.join(".rustup").join("toolchains")) else {
        return Vec::new();
    };
    let mut bins: Vec<(bool, String, String)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let canon = std::fs::canonicalize(e.path().join("bin")).ok()?;
            let path = canon
                .is_dir()
                .then(|| canon.to_string_lossy().into_owned())?;
            (!is_transient_unix_entry(&path)).then_some((!name.starts_with("stable"), name, path))
        })
        .collect();
    bins.sort();
    let mut out = Vec::with_capacity(bins.len());
    for (_, _, path) in bins {
        if !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

#[cfg(not(windows))]
fn is_transient_unix_entry(entry: &str) -> bool {
    let under = |root: &str| entry == root || entry.starts_with(&format!("{root}/"));
    entry.contains(".t3/userdata")
        || under("/tmp")
        || under("/private/tmp")
        || under("/var/folders")
        || under("/private/var/folders")
}

/// Resolves the user's login shell: `$SHELL`, else `/bin/zsh` (macOS default), `/bin/bash`,
/// `/bin/sh` so `launchd` (which leaves `$SHELL` unset) still discovers the login `PATH`.
#[cfg(not(windows))]
fn login_shell_binary() -> Option<PathBuf> {
    if let Some(shell) = std::env::var_os("SHELL").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(shell);
        if crate::platform::is_executable_file(&p) {
            return Some(p);
        }
    }
    ["/bin/zsh", "/bin/bash", "/bin/sh"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| crate::platform::is_executable_file(p))
}

/// Runs the user's login shell once in a clean minimal environment to read its `PATH`; `None`
/// on any failure or timeout.
#[cfg(not(windows))]
fn discover_login_shell_path() -> Option<String> {
    const PATH_MARKER: &str = "__SWARM_SANDBOX_PATH__";
    const LOGIN_SHELL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    let shell = login_shell_binary()?;
    let script = format!("printf '\\n{PATH_MARKER}%s{PATH_MARKER}\\n' \"$PATH\"");
    let mut cmd = std::process::Command::new(&shell);
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("TERM", "dumb");
    for key in ["HOME", "USER", "LOGNAME"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("SHELL", &shell);
    let mut child = cmd
        .args(["-l", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + LOGIN_SHELL_TIMEOUT;
    while child.try_wait().ok()?.is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            tracing::warn!("login shell PATH discovery timed out; using fallback PATH");
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let out = child.wait_with_output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let start = text.find(PATH_MARKER)? + PATH_MARKER.len();
    let len = text.get(start..)?.find(PATH_MARKER)?;
    text.get(start..start + len).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_env_drops_unlisted_vars_and_separates_check_from_agent() {
        let host = BTreeMap::from([
            ("HOME".to_owned(), "/Users/dev".to_owned()),
            ("CARGO_HOME".to_owned(), "/Users/dev/.cargo".to_owned()),
            ("ANTHROPIC_API_KEY".to_owned(), "sk-ant-test".to_owned()),
            ("CLAUDECODE".to_owned(), "1".to_owned()),
            ("T3_SESSION_SECRET".to_owned(), "leak".to_owned()),
            ("MY_CUSTOM_FLAG".to_owned(), "yes".to_owned()),
        ]);
        let cfg = EnvConfig {
            passthrough: vec!["MY_CUSTOM_FLAG".to_owned()],
            path: vec!["/custom/bin".to_owned()],
        };
        let lookup = |k: &str| host.get(k).cloned();
        let extra = BTreeMap::from([("SWARM_CHECK_MODE".to_owned(), "full".to_owned())]);

        let check = declared_env_from(
            ChildEnvKind::Check,
            &cfg,
            &extra,
            lookup,
            "/custom/bin:/usr/bin",
        );
        assert_eq!(check.get("HOME").map(String::as_str), Some("/Users/dev"));
        assert_eq!(
            check.get("CARGO_HOME").map(String::as_str),
            Some("/Users/dev/.cargo")
        );
        assert_eq!(check.get("MY_CUSTOM_FLAG").map(String::as_str), Some("yes"));
        assert_eq!(
            check.get("PATH").map(String::as_str),
            Some("/custom/bin:/usr/bin")
        );
        assert!(!check.contains_key("CLAUDECODE"));
        assert!(!check.contains_key("T3_SESSION_SECRET"));
        assert!(
            !check.contains_key("ANTHROPIC_API_KEY"),
            "checks must not receive agent API keys unless listed"
        );

        let agent = declared_env_from(
            ChildEnvKind::Agent,
            &cfg,
            &BTreeMap::new(),
            lookup,
            "/custom/bin:/usr/bin",
        );
        assert_eq!(
            agent.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-ant-test")
        );
        assert_eq!(agent.get("MY_CUSTOM_FLAG").map(String::as_str), Some("yes"));
        assert!(!agent.contains_key("CLAUDECODE"));
        assert!(!agent.contains_key("T3_SESSION_SECRET"));

        let names = env_var_names(&check);
        assert!(names.contains(&"HOME".to_owned()));
        assert!(!names.iter().any(|n| n.contains("sk-ant") || n == "yes"));
    }
}
