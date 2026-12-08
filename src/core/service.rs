//! Pure service-definition helpers for persistent OS daemon management (macOS `launchd`).

pub const SERVICE_LABEL: &str = "dev.swarm-runner.hub";

/// Maximum number of `launchctl bootstrap` attempts before failing.
pub const MAX_BOOTSTRAP_ATTEMPTS: usize = 3;

/// Delay in milliseconds between `launchctl bootstrap` retry attempts.
pub const BOOTSTRAP_RETRY_BACKOFF_MS: u64 = 250;

/// Polling interval in milliseconds while waiting for `launchctl bootout` to settle.
pub const BOOTOUT_POLL_INTERVAL_MS: u64 = 100;

/// Maximum time in milliseconds to wait for `launchctl bootout` to unload the service.
pub const BOOTOUT_WAIT_TIMEOUT_MS: u64 = 3000;

/// Returns whether a failed `launchctl bootstrap` invocation should be retried.
///
/// Contract (`INV-L2`):
/// - Returns `true` when `attempt < max_attempts` AND the failure is a transient macOS
///   `launchctl` I/O race: `exit_code == Some(5)` OR `stderr` contains `"Input/output error"`
///   (matched case-insensitively).
/// - With `max_attempts == MAX_BOOTSTRAP_ATTEMPTS` (`3`), `attempt` values `0`, `1`, and `2`
///   are retryable while `attempt >= 3` always returns `false`.
/// - Returns `false` when `attempt >= max_attempts` (including `max_attempts == 0`) or for
///   non-transient exit codes (e.g. `Some(0)`, `Some(1)`, `Some(2)`, `Some(64)`, `None`) whose
///   `stderr` does not contain `"Input/output error"`.
pub fn should_retry_launchctl_bootstrap(
    exit_code: Option<i32>,
    stderr: &str,
    attempt: usize,
    max_attempts: usize,
) -> bool {
    if attempt >= max_attempts || exit_code == Some(0) {
        return false;
    }
    exit_code == Some(5) || stderr.to_ascii_lowercase().contains("input/output error")
}

/// Returns `true` when a `PATH` segment belongs to a transient or sandbox directory that must
/// not be persisted into a `launchd` daemon `PATH`.
///
/// Contract (`INV-L3`):
/// - Returns `true` for entries containing `/.t3/userdata/` or `.t3/userdata`,
///   entries equal to `"/tmp"` or starting with `"/tmp/"`,
///   entries equal to `"/private/tmp"` or starting with `"/private/tmp/"`,
///   and entries starting with `"/var/folders/"`.
/// - Returns `false` for durable directories such as `/custom/bin`,
///   `/Users/alice/.cargo/bin`, `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin`, `/bin`,
///   as well as prefix-similar durable directories like `/tmpfiles/bin` or `/private/tmpfs/bin`.
pub fn is_transient_daemon_path_entry(entry: &str) -> bool {
    let trimmed = entry.trim();
    trimmed.contains(".t3/userdata")
        || trimmed == "/tmp"
        || trimmed.starts_with("/tmp/")
        || trimmed == "/private/tmp"
        || trimmed.starts_with("/private/tmp/")
        || trimmed.starts_with("/var/folders/")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchdConfig {
    pub label: String,
    pub binary_path: String,
    pub port: u16,
    pub hub_home: String,
    pub log_path: String,
    pub path_env: String,
    pub home_env: String,
}

/// Escapes XML special characters for safe embedding inside a `launchd` `.plist` file.
pub fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Ensures standard user/Bun/Homebrew/Cargo binary directories are present in a daemon `PATH`
/// without duplicating entries, while stripping transient/sandbox directories and preserving
/// durable custom entries from the user's current `PATH`.
pub fn augment_daemon_path(current_path: &str, home_dir: &str) -> String {
    let mut entries: Vec<String> = Vec::new();
    for segment in current_path
        .split(':')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_transient_daemon_path_entry(s))
    {
        if !entries.iter().any(|existing| existing == segment) {
            entries.push(segment.to_owned());
        }
    }

    let extras = [
        format!("{home_dir}/.bun/bin"),
        format!("{home_dir}/.cargo/bin"),
        format!("{home_dir}/.local/bin"),
        "/opt/homebrew/bin".to_owned(),
        "/opt/homebrew/sbin".to_owned(),
        "/usr/local/bin".to_owned(),
        "/usr/bin".to_owned(),
        "/bin".to_owned(),
    ];
    for extra in extras {
        if !entries.iter().any(|existing| existing == &extra) {
            entries.push(extra);
        }
    }
    entries.join(":")
}

fn is_transient_windows_path_entry(entry: &str) -> bool {
    let norm = entry.trim().replace('/', "\\").to_ascii_lowercase();
    let trimmed = norm.trim_end_matches('\\');
    let matches_dir = |needle: &str| {
        trimmed.ends_with(needle)
            || trimmed.contains(&format!("{needle}\\"))
            || trimmed == needle.trim_start_matches('\\')
    };
    trimmed.contains(".t3\\userdata")
        || matches_dir("\\appdata\\local\\temp")
        || matches_dir("\\windows\\temp")
}

/// Cross-platform daemon/tool `PATH` augmentation.
///
/// - When `is_windows == false`, preserves the exact Unix contract of [`augment_daemon_path`]
///   (`:` delimiter, strips Unix transient dirs, appends standard Unix user/Homebrew/system dirs).
/// - When `is_windows == true`, splits and joins on `;` (preserving `C:\...` drive letters),
///   strips Windows transient temp directories (`\AppData\Local\Temp`, `\Windows\Temp`,
///   `.t3\userdata` / `.t3/userdata`, matched case-insensitively at path-segment boundaries),
///   deduplicates entries case-insensitively while preserving first-seen order and casing, and
///   appends standard Windows user tool directories (`<home>\.bun\bin`, `<home>\.cargo\bin`,
///   `<home>\.local\bin`) when `home_dir` is non-empty.
pub fn augment_path_for_platform(current_path: &str, home_dir: &str, is_windows: bool) -> String {
    if !is_windows {
        return augment_daemon_path(current_path, home_dir);
    }

    let mut entries: Vec<String> = Vec::new();
    for segment in current_path
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_transient_windows_path_entry(s))
    {
        if !entries
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(segment))
        {
            entries.push(segment.to_owned());
        }
    }

    let clean_home = home_dir.trim().trim_end_matches(['\\', '/']);
    if !clean_home.is_empty() {
        let extras = [
            format!(r"{clean_home}\.bun\bin"),
            format!(r"{clean_home}\.cargo\bin"),
            format!(r"{clean_home}\.local\bin"),
        ];
        for extra in extras {
            if !entries
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&extra))
            {
                entries.push(extra);
            }
        }
    }

    entries.join(";")
}

/// Expands a leading `~`, `~/...`, or `~\...` against `home`, leaving absolute Windows
/// (`C:\...`, `\\server\...`), Unix (`/path`), other-user (`~bob/...`), and relative paths intact.
///
/// Trims surrounding whitespace on `raw`. When `home` is empty or whitespace-only, returns
/// `raw.trim()`. Strips redundant trailing separators from `home` before joining so no double
/// separator is introduced, using `\` when `home` is a Windows-style path (contains `\` or drive
/// prefix) and `/` otherwise.
pub fn expand_home_tilde(raw: &str, home: &str) -> String {
    let trimmed = raw.trim();
    let clean_home = home.trim().trim_end_matches(['\\', '/']);
    if clean_home.is_empty() {
        return trimmed.to_owned();
    }

    let is_windows_home = clean_home.contains('\\')
        || (clean_home.len() >= 2
            && clean_home.as_bytes()[0].is_ascii_alphabetic()
            && clean_home.as_bytes()[1] == b':');

    if trimmed == "~" {
        return clean_home.to_owned();
    }

    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix(r"~\"))
    {
        let clean_rest = rest.trim_start_matches(['/', '\\']);
        if clean_rest.is_empty() {
            return clean_home.to_owned();
        }
        if is_windows_home {
            let normalized = clean_rest.replace('/', "\\");
            return format!(r"{clean_home}\{normalized}");
        }
        let normalized = clean_rest.replace('\\', "/");
        return format!("{clean_home}/{normalized}");
    }

    trimmed.to_owned()
}

/// Renders a valid macOS `launchd` property list (`~/Library/LaunchAgents/<label>.plist`)
/// with `RunAtLoad = true`, `KeepAlive = { SuccessfulExit = false }` (restart only after a
/// crash or non-zero exit), and a 2-second crash throttle.
pub fn render_launchd_plist(cfg: &LaunchdConfig) -> String {
    render_launchd_plist_with_bind(cfg, None)
}

/// Renders a macOS `launchd` property list with an optional `--bind <addr>` argument
/// persisted in `ProgramArguments` (omitted when `None` or `"127.0.0.1"` so localhost
/// remains the strict default).
pub fn render_launchd_plist_with_bind(cfg: &LaunchdConfig, bind_addr: Option<&str>) -> String {
    let label = xml_escape(&cfg.label);
    let binary = xml_escape(&cfg.binary_path);
    let port = cfg.port;
    let hub_home = xml_escape(&cfg.hub_home);
    let log_path = xml_escape(&cfg.log_path);
    let path_env = xml_escape(&cfg.path_env);
    let home_env = xml_escape(&cfg.home_env);

    let bind_args = match bind_addr.map(str::trim) {
        Some(addr) if !addr.is_empty() && addr != "127.0.0.1" => {
            let escaped = xml_escape(addr);
            format!("\n    <string>--bind</string>\n    <string>{escaped}</string>")
        }
        _ => String::new(),
    };

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{binary}</string>
    <string>ui</string>
    <string>--port</string>
    <string>{port}</string>
    <string>--hub-home</string>
    <string>{hub_home}</string>{bind_args}
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string>{path_env}</string>
    <key>HOME</key>
    <string>{home_env}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>2</integer>
  <key>StandardOutPath</key>
  <string>{log_path}</string>
  <key>StandardErrorPath</key>
  <string>{log_path}</string>
</dict>
</plist>
"#
    )
}

/// Parses a `pid = 12345` line from `launchctl print gui/<uid>/<label>` output.
pub fn parse_launchctl_pid(output: &str) -> Option<u32> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("pid = ") {
            if let Ok(pid) = rest.trim().parse::<u32>() {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_renders_valid_launchd_xml_and_escapes_special_chars() {
        let cfg = LaunchdConfig {
            label: SERVICE_LABEL.to_owned(),
            binary_path: "/Users/me/.cargo/bin/swarm-runner".to_owned(),
            port: 7742,
            hub_home: "/Users/me/.swarm-runner & friends".to_owned(),
            log_path: "/Users/me/.swarm-runner/hub.log".to_owned(),
            path_env: "/opt/homebrew/bin:/usr/bin".to_owned(),
            home_env: "/Users/me".to_owned(),
        };
        let plist = render_launchd_plist(&cfg);
        assert!(plist.contains("<string>dev.swarm-runner.hub</string>"));
        assert!(plist.contains("<string>7742</string>"));
        assert!(plist.contains("<string>/Users/me/.swarm-runner &amp; friends</string>"));
        // A clean exit (e.g. another healthy hub already owns the port) must not be respawned;
        // a crash or non-zero exit still is.
        assert!(plist.contains(
            "<key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>"
        ));
        assert!(plist.contains("<key>RunAtLoad</key>\n  <true/>"));
        assert!(!plist.contains("--bind"));

        let remote_plist = render_launchd_plist_with_bind(&cfg, Some("0.0.0.0"));
        assert!(remote_plist.contains("<string>--bind</string>\n    <string>0.0.0.0</string>"));

        let loopback_plist = render_launchd_plist_with_bind(&cfg, Some("127.0.0.1"));
        assert!(!loopback_plist.contains("--bind"));
    }

    #[test]
    fn augment_path_preserves_existing_and_adds_standard_dirs_without_dupes() {
        let augmented = augment_daemon_path("/custom/bin:/usr/bin:/custom/bin:", "/Users/dev");
        assert!(augmented.starts_with("/custom/bin:/usr/bin:"));
        assert!(augmented.contains("/Users/dev/.bun/bin"));
        assert!(augmented.contains("/Users/dev/.cargo/bin"));
        assert!(augmented.contains("/Users/dev/.local/bin"));
        assert!(augmented.contains("/opt/homebrew/bin"));
        assert_eq!(augmented.matches("/usr/bin").count(), 1);
        assert_eq!(augmented.matches("/custom/bin").count(), 1);
        assert_eq!(augmented.matches("/Users/dev/.bun/bin").count(), 1);
        assert_eq!(augment_daemon_path(&augmented, "/Users/dev"), augmented);
    }

    #[test]
    fn augment_path_does_not_duplicate_existing_bun_bin() {
        let augmented = augment_daemon_path("/Users/dev/.bun/bin:/usr/bin", "/Users/dev");
        assert_eq!(augmented.matches("/Users/dev/.bun/bin").count(), 1);
        assert!(augmented.starts_with("/Users/dev/.bun/bin:/usr/bin:"));
    }

    #[test]
    fn parses_pid_from_launchctl_print_output() {
        let sample = "gui/501/dev.swarm-runner.hub = {\n\tstate = running\n\tpid = 42918\n}\n";
        assert_eq!(parse_launchctl_pid(sample), Some(42918));
        assert_eq!(parse_launchctl_pid("state = not running\n"), None);
    }
}
