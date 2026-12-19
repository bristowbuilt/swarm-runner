#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::process::ExitCode;
#[cfg(unix)]
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, IsTerminal},
    os::unix::{ffi::OsStringExt, process::CommandExt},
    process::{Command, Stdio},
    time::Duration,
};

use swarm_app::desktop_support::{DesktopLaunchMode, classify_desktop_launch};

fn classify_os_args<I>(args: I) -> DesktopLaunchMode
where
    I: IntoIterator<Item = OsString>,
{
    let normalized: Vec<String> = args
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    classify_desktop_launch(&normalized)
}

/// Set on the restarted app, so it does not ask the login shell again.
#[cfg(unix)]
const SHELL_PATH_ADOPTED: &str = "SWARM_RUNNER_SHELL_PATH_ADOPTED";
/// Printed just before the `PATH`, so whatever an rc file prints first is not taken for it.
#[cfg(unix)]
const SHELL_PATH_MARKER: &str = "__SWARM_RUNNER_PATH__";
#[cfg(unix)]
const SHELL_PATH_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs `shell -ilc` to print its `PATH` and returns it. `None` if the shell cannot be run,
/// has no `PATH`, or is not done within `timeout` (an rc file waiting for input, say).
#[cfg(unix)]
fn login_shell_path(shell: &OsStr, timeout: Duration) -> Option<OsString> {
    // The shell prints the variable itself: `env -0` would be simpler to trust, but macOS 11
    // and 12 do not have it. A NUL ends each piece, so the answer is read as soon as it is
    // printed, even if an rc file left something running that keeps the output open.
    let print_path = format!("printf '%s\\0' {SHELL_PATH_MARKER} \"$PATH\"");
    let mut child = Command::new(shell)
        .args(["-ilc", &print_path])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let path = BufReader::new(stdout)
            .split(b'\0')
            .map_while(Result::ok)
            .skip_while(|piece| !piece.ends_with(SHELL_PATH_MARKER.as_bytes()))
            .nth(1)
            .map(OsString::from_vec);
        let _ = tx.send(path);
    });
    let path = rx.recv_timeout(timeout).ok().flatten();
    let _ = child.kill();
    let _ = child.wait();
    path.filter(|p| !p.is_empty())
}

/// Whether to ask the login shell for its `PATH`: once only, and not when a terminal started
/// the app. That app already has the terminal's `PATH`, and an interactive shell would take
/// the terminal over.
#[cfg(unix)]
fn wants_login_shell_path(already_adopted: bool, has_terminal: bool) -> bool {
    !already_adopted && !has_terminal
}

/// The same program and arguments, with the login shell's `PATH` ahead of the one the app was
/// given, marked so it does not restart again.
#[cfg(unix)]
fn restart_command(
    exe: &std::path::Path,
    args: impl IntoIterator<Item = OsString>,
    shell_path: OsString,
    given_path: Option<OsString>,
) -> Command {
    let mut path = shell_path;
    if let Some(given) = given_path.filter(|p| !p.is_empty()) {
        path.push(":");
        path.push(given);
    }
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env("PATH", path)
        .env(SHELL_PATH_ADOPTED, "1");
    cmd
}

/// An app opened from Finder or a desktop launcher gets a bare `PATH`, without the folders the
/// user's terminal adds (nvm, mise, a custom npm prefix). Their agent tools, and the tools
/// their project's checks run, would not be found. So ask the login shell for its `PATH` and
/// start again with it; setting the variable in place needs `unsafe`, which this crate forbids.
#[cfg(unix)]
fn restart_with_login_shell_path() {
    let has_terminal = std::io::stdin().is_terminal() || std::fs::File::open("/dev/tty").is_ok();
    if !wants_login_shell_path(std::env::var_os(SHELL_PATH_ADOPTED).is_some(), has_terminal) {
        return;
    }
    let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
    let Some(shell_path) = login_shell_path(&shell, SHELL_PATH_TIMEOUT) else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // `exec` returns only if it failed; the app then carries on with the `PATH` it has.
    let err = restart_command(
        &exe,
        std::env::args_os().skip(1),
        shell_path,
        std::env::var_os("PATH"),
    )
    .exec();
    eprintln!("swarm-runner-desktop: could not restart with the login shell PATH: {err}");
}

/// Runs `swarm-runner <args>` (the same CLI as the `swarm-runner` binary) without a window.
fn run_headless_cli() -> ExitCode {
    // Logs go to stderr: `hub-mcp` and `mcp-bridge` own stdout.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
    let result = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime.block_on(swarm_cli::run_cli(std::env::args_os())),
        Err(err) => Err(format!("cannot start the async runtime: {err}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("swarm-runner: {err}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    match classify_os_args(std::env::args_os().skip(1)) {
        DesktopLaunchMode::HeadlessCli => run_headless_cli(),
        DesktopLaunchMode::Gui => {
            #[cfg(unix)]
            restart_with_login_shell_path();
            match swarm_runner_desktop_lib::run() {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("swarm-runner-desktop error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use swarm_app::desktop_support::DesktopLaunchMode;

    use super::classify_os_args;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    /// The two tests below each write a script and run it. One at a time: Linux can refuse to
    /// run a file that another thread, mid-spawn, still holds open for writing.
    #[cfg(unix)]
    static FAKE_SHELL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Writes an executable stand-in for the user's shell and returns its path.
    #[cfg(unix)]
    fn fake_shell(name: &str, body: &str) -> std::io::Result<std::path::PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("swarm-runner-{}-{name}", std::process::id()));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    #[cfg(unix)]
    #[test]
    fn the_login_shell_path_is_read_past_rc_file_noise() -> std::io::Result<()> {
        use super::{SHELL_PATH_MARKER, login_shell_path};
        use std::time::Duration;

        let _one_at_a_time = FAKE_SHELL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // An rc file that prints a banner, then the answer, then leaves something running that
        // holds the output open: the banner is not the answer, and the answer does not wait.
        let shell = fake_shell(
            "chatty",
            &format!(
                "printf 'welcome\\n/from/a/banner\\n'\n\
                 printf '%s\\0' {SHELL_PATH_MARKER} '/home/dev/.nvm/bin:/usr/bin' '/printed/later'\n\
                 exec sleep 20"
            ),
        )?;
        let started = std::time::Instant::now();
        let path = login_shell_path(shell.as_os_str(), Duration::from_secs(10));
        std::fs::remove_file(&shell)?;
        assert_eq!(path, Some(OsString::from("/home/dev/.nvm/bin:/usr/bin")));
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "waited for the held-open output"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_that_hangs_or_has_no_path_gives_none() -> std::io::Result<()> {
        use super::{SHELL_PATH_MARKER, login_shell_path};
        use std::time::Duration;

        let _one_at_a_time = FAKE_SHELL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hung = fake_shell("hung", "exec sleep 20")?;
        let started = std::time::Instant::now();
        let path = login_shell_path(hung.as_os_str(), Duration::from_millis(300));
        std::fs::remove_file(&hung)?;
        assert_eq!(path, None);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "did not give up on a hung shell"
        );

        // An empty `PATH`: answered at once, not at the time limit.
        let empty = fake_shell(
            "empty",
            &format!("printf '%s\\0' {SHELL_PATH_MARKER} ''\nexec sleep 20"),
        )?;
        let started = std::time::Instant::now();
        let path = login_shell_path(empty.as_os_str(), Duration::from_secs(10));
        std::fs::remove_file(&empty)?;
        assert_eq!(path, None);
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "waited on an empty PATH"
        );

        assert_eq!(
            login_shell_path("/no/such/shell".as_ref(), Duration::from_secs(1)),
            None
        );
        Ok(())
    }

    /// The real shell on this machine answers too, not only the stand-ins above.
    #[cfg(unix)]
    #[test]
    fn a_real_shell_reports_the_path_it_was_given() {
        use super::login_shell_path;
        use std::time::Duration;

        // From a terminal an interactive shell can take the terminal over (dash does), which
        // is why the app itself does not ask there. Nor does this test.
        if std::fs::File::open("/dev/tty").is_ok() {
            return;
        }
        let path = login_shell_path("/bin/sh".as_ref(), Duration::from_secs(30));
        assert!(
            path.is_some_and(|p| !p.is_empty()),
            "/bin/sh -ilc printed no PATH"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_restart_happens_once_and_keeps_arguments_and_both_paths() {
        use super::{SHELL_PATH_ADOPTED, restart_command, wants_login_shell_path};
        use std::ffi::OsStr;

        // Asking again after a restart would restart for ever.
        assert!(wants_login_shell_path(false, false));
        assert!(!wants_login_shell_path(true, false));
        assert!(!wants_login_shell_path(false, true));

        let cmd = restart_command(
            "/Applications/Swarm Runner.app/Contents/MacOS/swarm-runner-desktop".as_ref(),
            os_args(&["-psn_0_12345"]),
            "/home/dev/.nvm/bin:/usr/bin".into(),
            Some("/usr/bin:/bin".into()),
        );
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["-psn_0_12345"]);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(
            envs.contains(&(
                OsStr::new("PATH"),
                Some(OsStr::new("/home/dev/.nvm/bin:/usr/bin:/usr/bin:/bin"))
            )),
            "{envs:?}"
        );
        assert!(
            envs.contains(&(OsStr::new(SHELL_PATH_ADOPTED), Some(OsStr::new("1")))),
            "{envs:?}"
        );

        let bare = restart_command("/app".as_ref(), os_args(&[]), "/shell/bin".into(), None);
        assert!(
            bare.get_envs()
                .any(|env| env == (OsStr::new("PATH"), Some(OsStr::new("/shell/bin"))))
        );
    }

    #[test]
    fn empty_and_finder_psn_args_launch_gui() {
        assert_eq!(classify_os_args(os_args(&[])), DesktopLaunchMode::Gui);
        assert_eq!(
            classify_os_args(os_args(&["-psn_0_12345"])),
            DesktopLaunchMode::Gui
        );
        assert_eq!(
            classify_os_args(os_args(&["-AppleLanguages", "(en)"])),
            DesktopLaunchMode::Gui
        );
        // v1's `ui` command is gone; it opens the app rather than failing as a CLI.
        assert_eq!(
            classify_os_args(os_args(&["ui", "--port", "7742"])),
            DesktopLaunchMode::Gui
        );
    }

    #[tokio::test]
    async fn the_headless_cli_is_the_v2_swarm_runner_cli() -> Result<(), String> {
        let run = |args: &[&str]| {
            let argv: Vec<OsString> = std::iter::once("swarm-runner")
                .chain(args.iter().copied())
                .map(OsString::from)
                .collect();
            swarm_cli::run_cli_output(argv)
        };
        let version = run(&["--version"]).await?.unwrap_or_default();
        assert!(version.contains("2.0.0-alpha.1"), "{version}");
        let help = run(&["--help"]).await?.unwrap_or_default();
        for command in ["hub", "mcp-bridge", "doctor", "service", "check"] {
            assert!(help.contains(command), "{command} missing from:\n{help}");
        }
        let check = run(&["check", "--help"]).await?.unwrap_or_default();
        assert!(check.contains("Usage"), "{check}");
        let service = run(&["service", "install", "--help"])
            .await?
            .unwrap_or_default();
        assert!(service.contains("Usage"), "{service}");
        Ok(())
    }

    #[test]
    fn cli_subcommands_and_flags_dispatch_headlessly() {
        for args in [
            &["--version"][..],
            &["-V"][..],
            &["--help"][..],
            &["-h"][..],
            &["check", "--help"][..],
            &["hub"][..],
            &["hub", "--port", "7742"][..],
            &["--hub-home", "/tmp/hub", "hub"][..],
            &["--hub-home", r"C:\Users\dev\.swarm-runner", "doctor"][..],
            &["--json", "--hub-url=http://127.0.0.1:7742", "status"][..],
            &["mcp-bridge"][..],
            &["hub-mcp"][..],
            &["doctor"][..],
            &["service", "install"][..],
            &["service", "status"][..],
        ] {
            assert_eq!(
                classify_os_args(os_args(args)),
                DesktopLaunchMode::HeadlessCli,
                "expected headless CLI dispatch for {args:?}"
            );
        }
    }
}
