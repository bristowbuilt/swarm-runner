//! Integration tests for macOS `launchd` adapter teardown polling, `launchctl enable`,
//! and bounded retry handling on transient exit code `5` (`Input/output error`) failures.

use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use swarm_runner::adapters::service::{
    LaunchctlOutput, LaunchctlRunner, bootstrap_launchd_with_retry, install_launchd_with_runner,
    wait_for_launchd_bootout,
};
use swarm_runner::core::service::{
    BOOTOUT_POLL_INTERVAL_MS, BOOTOUT_WAIT_TIMEOUT_MS, BOOTSTRAP_RETRY_BACKOFF_MS,
    MAX_BOOTSTRAP_ATTEMPTS,
};

#[derive(Debug, Default)]
struct FakeLaunchctlRunner {
    responses: VecDeque<LaunchctlOutput>,
    calls: Vec<Vec<String>>,
    sleeps: Vec<Duration>,
}

impl FakeLaunchctlRunner {
    fn with_responses(responses: Vec<LaunchctlOutput>) -> Self {
        Self {
            responses: responses.into(),
            calls: Vec::new(),
            sleeps: Vec::new(),
        }
    }
}

impl LaunchctlRunner for FakeLaunchctlRunner {
    fn run(&mut self, args: &[&str]) -> Result<LaunchctlOutput, String> {
        self.calls
            .push(args.iter().map(|s| (*s).to_owned()).collect());
        self.responses
            .pop_front()
            .ok_or_else(|| format!("unexpected launchctl call: {}", args.join(" ")))
    }

    fn sleep(&mut self, duration: Duration) {
        self.sleeps.push(duration);
    }
}

fn ok_out(stdout: &str) -> LaunchctlOutput {
    LaunchctlOutput {
        exit_code: Some(0),
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

fn err_out(code: Option<i32>, stderr: &str) -> LaunchctlOutput {
    LaunchctlOutput {
        exit_code: code,
        stdout: String::new(),
        stderr: stderr.to_owned(),
    }
}

#[test]
fn install_waits_for_bootout_then_enables_retries_bootstrap_and_kickstarts() {
    let domain = "gui/501";
    let target = "gui/501/dev.swarm-runner.hub";
    let plist = Path::new("/Users/dev/Library/LaunchAgents/dev.swarm-runner.hub.plist");

    let mut runner = FakeLaunchctlRunner::with_responses(vec![
        // 1. bootout
        ok_out(""),
        // 2-4. print polls: still loaded twice, then unloaded on third poll
        ok_out("state = running\npid = 111\n"),
        ok_out("state = spawning\n"),
        err_out(Some(113), "Could not find service"),
        // 5. enable
        ok_out(""),
        // 6-8. bootstrap: two transient exit-5 I/O failures, then success on attempt 3
        err_out(Some(5), "Bootstrap failed: 5: Input/output error"),
        err_out(Some(5), "Bootstrap failed: 5: Input/output error"),
        ok_out(""),
        // 9. kickstart -k
        ok_out(""),
        // 10. print PID after kickstart
        ok_out("gui/501/dev.swarm-runner.hub = {\n\tstate = running\n\tpid = 48210\n}\n"),
    ]);

    let result = install_launchd_with_runner(&mut runner, domain, target, plist);
    assert_eq!(result, Ok(Some(48210)));

    let plist_str = plist.to_string_lossy();
    let expected_calls: Vec<Vec<&str>> = vec![
        vec!["bootout", target],
        vec!["print", target],
        vec!["print", target],
        vec!["print", target],
        vec!["enable", target],
        vec!["bootstrap", domain, plist_str.as_ref()],
        vec!["bootstrap", domain, plist_str.as_ref()],
        vec!["bootstrap", domain, plist_str.as_ref()],
        vec!["kickstart", "-k", target],
        vec!["print", target],
    ];
    let actual_calls: Vec<Vec<&str>> = runner
        .calls
        .iter()
        .map(|call| call.iter().map(String::as_str).collect())
        .collect();
    assert_eq!(actual_calls, expected_calls);

    let expected_sleeps = vec![
        Duration::from_millis(BOOTOUT_POLL_INTERVAL_MS),
        Duration::from_millis(BOOTOUT_POLL_INTERVAL_MS),
        Duration::from_millis(BOOTSTRAP_RETRY_BACKOFF_MS),
        Duration::from_millis(BOOTSTRAP_RETRY_BACKOFF_MS),
    ];
    assert_eq!(runner.sleeps, expected_sleeps);
}

#[test]
fn bootstrap_fails_after_max_transient_attempts_and_skips_kickstart() {
    let domain = "gui/501";
    let target = "gui/501/dev.swarm-runner.hub";
    let plist = Path::new("/Users/dev/Library/LaunchAgents/dev.swarm-runner.hub.plist");

    let mut runner = FakeLaunchctlRunner::with_responses(vec![
        ok_out(""),                                                  // bootout
        err_out(Some(113), "Could not find service"),                // print -> unloaded
        ok_out(""),                                                  // enable
        err_out(Some(5), "Bootstrap failed: 5: Input/output error"), // attempt 1
        err_out(Some(5), "Bootstrap failed: 5: Input/output error"), // attempt 2
        err_out(Some(5), "Bootstrap failed: 5: Input/output error"), // attempt 3 (exhausted)
    ]);

    let err = install_launchd_with_runner(&mut runner, domain, target, plist);
    assert!(err.is_err(), "expected failure after exhausted retries");
    if let Err(msg) = err {
        assert!(msg.contains("Input/output error"));
        assert!(msg.contains("3 attempt(s)"));
    }

    let bootstrap_calls = runner
        .calls
        .iter()
        .filter(|c| c.first().map(String::as_str) == Some("bootstrap"))
        .count();
    assert_eq!(bootstrap_calls, MAX_BOOTSTRAP_ATTEMPTS);

    let kickstart_calls = runner
        .calls
        .iter()
        .filter(|c| c.first().map(String::as_str) == Some("kickstart"))
        .count();
    assert_eq!(kickstart_calls, 0);

    // Exactly MAX_BOOTSTRAP_ATTEMPTS - 1 backoff sleeps (between attempts 1->2 and 2->3).
    assert_eq!(
        runner.sleeps,
        vec![
            Duration::from_millis(BOOTSTRAP_RETRY_BACKOFF_MS),
            Duration::from_millis(BOOTSTRAP_RETRY_BACKOFF_MS),
        ]
    );
}

#[test]
fn bootstrap_does_not_retry_non_transient_errors() {
    let domain = "gui/501";
    let target = "gui/501/dev.swarm-runner.hub";
    let plist = Path::new("/Users/dev/Library/LaunchAgents/dev.swarm-runner.hub.plist");

    let mut runner = FakeLaunchctlRunner::with_responses(vec![
        ok_out(""), // enable
        err_out(
            Some(125),
            "Bootstrap failed: 125: Domain does not support specified action",
        ),
    ]);

    let res = bootstrap_launchd_with_retry(&mut runner, domain, target, plist);
    assert!(res.is_err());
    assert!(
        runner.sleeps.is_empty(),
        "non-transient error must not sleep"
    );
    let bootstrap_calls = runner
        .calls
        .iter()
        .filter(|c| c.first().map(String::as_str) == Some("bootstrap"))
        .count();
    assert_eq!(bootstrap_calls, 1);
}

#[test]
fn wait_for_launchd_bootout_caps_polling_at_timeout_window() {
    let target = "gui/501/dev.swarm-runner.hub";
    let max_polls =
        usize::try_from(BOOTOUT_WAIT_TIMEOUT_MS / BOOTOUT_POLL_INTERVAL_MS).unwrap_or(30) + 2;
    let responses = (0..max_polls)
        .map(|_| ok_out("state = running\n"))
        .collect();
    let mut runner = FakeLaunchctlRunner::with_responses(responses);

    let settled = wait_for_launchd_bootout(&mut runner, target);
    assert!(!settled, "still-loaded service must time out cleanly");

    let total_waited: Duration = runner.sleeps.iter().copied().sum();
    assert!(
        total_waited <= Duration::from_millis(BOOTOUT_WAIT_TIMEOUT_MS),
        "bootout wait {total_waited:?} exceeded timeout {BOOTOUT_WAIT_TIMEOUT_MS}ms"
    );
    assert!(
        !runner.sleeps.is_empty(),
        "expected polling sleeps before timeout"
    );
}
