#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::process::ExitCode;

use swarm_runner::core::desktop::{DesktopLaunchMode, classify_desktop_launch};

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

fn main() -> ExitCode {
    match classify_os_args(std::env::args_os().skip(1)) {
        DesktopLaunchMode::HeadlessCli => swarm_runner::cli::run_cli_from_env(),
        DesktopLaunchMode::Gui => match swarm_runner_desktop_lib::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("swarm-runner-desktop error: {err}");
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use swarm_runner::core::desktop::DesktopLaunchMode;

    use super::classify_os_args;

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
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
    }

    #[test]
    fn cli_subcommands_and_flags_dispatch_headlessly() {
        for args in [
            &["--version"][..],
            &["-V"][..],
            &["--help"][..],
            &["-h"][..],
            &["check", "--help"][..],
            &["ui", "--port", "7742", "--hub-home", "/tmp/hub"][..],
            &[
                "mcp-stdio",
                "--url",
                "http://127.0.0.1:7742/mcp",
                "--token",
                "tok_123",
            ][..],
            &["service", "install"][..],
        ] {
            assert_eq!(
                classify_os_args(os_args(args)),
                DesktopLaunchMode::HeadlessCli,
                "expected headless CLI dispatch for {args:?}"
            );
        }
    }
}
