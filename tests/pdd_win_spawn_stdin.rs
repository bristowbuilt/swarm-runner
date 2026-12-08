//! PDD Layer 1 proof suite for T1 (`campaign-t1-batch-1-5-10-11-windows-npm-e`):
//! Windows npm `.exe` shim unwrapping (#10) and bounded-argv stdin prompt delivery (#11).
//!
//! Proof Tier: `Stateful`
//! - `INV-T1-1`: `%dp0%`/`%~dp0` `.exe` shims (incl. real Claude Code `.cmd`) unwrap directly to
//!   `(exe_path, prefix_args)` without `cmd.exe` or Node; missing/commented/IF-EXIST/non-batch fail.
//! - `INV-T1-2`: `.js`/`.mjs`/`.cjs` shims keep resolving to `(node_exe, [flags..., script])` even
//!   with a sibling `node.exe` and `IF EXIST "%dp0%\node.exe"` guard.
//! - `INV-T1-3`: Seeded `proptest` invariants over shim paths, quoting, whitespace, and comments.
//! - `INV-T1-4`: `prepare_claude_command` & `ClaudeCliDriver::run_turn` keep argv `< 2048` bytes
//!   even for 64 KB+ multi-line prompts, isolate per-member prompt files, and close stdin cleanly.
//! - `INV-T1-5`: `format_spawn_error` & `ClaudeCliDriver::run_turn` report both program and
//!   `(resolved: <path>)` without masking `os error 206` or batch-argument errors.
//! - `INV-T1-6`: `#[cfg(windows)]` live `.cmd` -> `.exe` spawn with > 40 KB multi-line stdin.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for counterexample diagnostics"
)]

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::drivers::claude_cli::{
    ClaudeCliDriver, compose_claude_user_prompt, prepare_claude_command,
};
use swarm_runner::adapters::drivers::{TurnAttachment, TurnRequest};
use swarm_runner::adapters::platform::format_spawn_error;
use swarm_runner::adapters::platform::win_cmd_shim::{
    Dp0Target, extract_dp0_target_from_line, is_windows_batch_script, resolve_windows_cmd_shim,
};
use swarm_runner::adapters::provider::ProviderError;
use swarm_runner::core::providers::Billing;
use swarm_runner::core::types::{MemberName, RoleId};

const MAX_ARGV_BYTES: usize = 2048;

const REAL_CLAUDE_EXE_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\n\
EXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\nendLocal & goto #_undefined_# 2>NUL || \
title %COMSPEC% & \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" %*\r\n";

const REAL_CODEX_JS_SHIM: &str = "@ECHO off\r\nGOTO start\r\n:find_dp0\r\nSET dp0=%~dp0\r\n\
EXIT /b\r\n:start\r\nSETLOCAL\r\nCALL :find_dp0\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  \
SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n)\r\nendLocal & goto \
#_undefined_# 2>NUL || title %COMSPEC% & \"%_prog%\"  \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n";

const PNPM_NODE_JS_SHIM: &str = "@IF EXIST \"%~dp0\\node.exe\" (\r\n  \"%~dp0\\node.exe\" \
--no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n) ELSE (\r\n  \
node --no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n)\r\n";

fn cmdline_len(cmd: &std::process::Command) -> usize {
    cmd.get_program().to_string_lossy().len()
        + cmd
            .get_args()
            .map(|a| a.to_string_lossy().len() + 3)
            .sum::<usize>()
}

fn turn_req(dir: &Path, member: MemberName, sys: String, user: String) -> TurnRequest {
    TurnRequest {
        member,
        role: RoleId::Builder,
        driver: "claude".to_owned(),
        model: "sonnet".to_owned(),
        acp_command: Vec::new(),
        billing: Some(Billing::ApiKey),
        cwd: dir.to_path_buf(),
        run_dir: dir.join("run"),
        system_prompt: sys,
        user_message: user,
        attachments: Vec::new(),
        mcp_url: "http://127.0.0.1:1/mcp".to_owned(),
        mcp_token: "tok-test".to_owned(),
        resume_session_id: None,
        fork_session: false,
        read_only: false,
        keep_warm: false,
        reasoning_effort: None,
        activity_tx: None,
    }
}

fn write_fixture(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, content).expect("write");
}

#[test]
fn inv_t1_1_claude_exe_shim_unwraps_directly_without_node_or_cmd() {
    let tmp = TempDir::new().expect("tempdir");
    let npm = tmp.path().join("npm");
    let exe = npm.join("node_modules/@anthropic-ai/claude-code/bin/claude.exe");
    write_fixture(&exe, b"MZ");
    write_fixture(&npm.join("node.exe"), b"MZ");

    let claude_cmd = npm.join("claude.cmd");
    fs::write(&claude_cmd, REAL_CLAUDE_EXE_SHIM).expect("write");
    let mut node_called = false;
    let res = resolve_windows_cmd_shim(&claude_cmd, || {
        node_called = true;
        Some(PathBuf::from("node.exe"))
    });
    assert_eq!(res, Some((exe.clone(), Vec::new())));
    assert!(!node_called, "native .exe shim must bypass find_node");

    let bat = npm.join("claude-alt.BAT");
    let bat_body = "REM \"%dp0%\\missing\\a.exe\" %*\r\n:: \"%~dp0\\missing\\b.exe\" %*\r\n\
        @IF EXIST \"%~dp0\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" (\r\n  \
        \"%~dp0/node_modules/@anthropic-ai/claude-code/bin/claude.exe\" %*\r\n)\r\n";
    fs::write(&bat, bat_body).expect("write");
    assert_eq!(
        resolve_windows_cmd_shim(&bat, || None),
        Some((exe.clone(), Vec::new()))
    );

    for ignored in [
        "REM \"%dp0%\\bin\\claude.exe\" %*",
        "  :: \"%~dp0\\bin\\claude.exe\" %*",
        "IF EXIST \"%dp0%\\node.exe\" (",
        "  SET \"_prog=%dp0%\\node.exe\"",
    ] {
        assert_eq!(extract_dp0_target_from_line(ignored), None, "{ignored}");
    }
    let exec_line = "endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" %*";
    match extract_dp0_target_from_line(exec_line) {
        Some(Dp0Target::NativeExe {
            rel_path,
            prefix_args,
        }) => {
            assert_eq!(
                rel_path.trim_start_matches(['\\', '/']),
                r"node_modules\@anthropic-ai\claude-code\bin\claude.exe"
            );
            assert_eq!(prefix_args, Vec::<String>::new());
        }
        other => panic!("expected NativeExe, got {other:?}"),
    }

    let missing = npm.join("missing.cmd");
    let commented = npm.join("commented.cmd");
    fs::write(&missing, "\"%dp0%\\bin\\absent.exe\" %*\r\n").expect("write");
    fs::write(
        &commented,
        "REM \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" %*\r\n",
    )
    .expect("write");
    assert_eq!(resolve_windows_cmd_shim(&missing, || None), None);
    assert_eq!(resolve_windows_cmd_shim(&commented, || None), None);
    assert!(!is_windows_batch_script(&exe));
    assert_eq!(resolve_windows_cmd_shim(&exe, || None), None);
}

#[test]
fn inv_t1_2_js_mjs_cjs_shims_remain_intact_even_with_sibling_node_exe() {
    let tmp = TempDir::new().expect("tempdir");
    let npm = tmp.path().join("npm");
    let local_node = npm.join("node.exe");
    let codex_js = npm.join("node_modules/@openai/codex/bin/codex.js");
    write_fixture(&local_node, b"MZ");
    write_fixture(&codex_js, b"console.log('ok');");

    let codex_cmd = npm.join("codex.cmd");
    fs::write(&codex_cmd, REAL_CODEX_JS_SHIM).expect("write");
    assert_eq!(
        resolve_windows_cmd_shim(&codex_cmd, || None),
        Some((local_node.clone(), vec![codex_js.clone().into_os_string()]))
    );

    let pnpm_cmd = npm.join("pnpm-codex.cmd");
    fs::write(&pnpm_cmd, PNPM_NODE_JS_SHIM).expect("write");
    assert_eq!(
        resolve_windows_cmd_shim(&pnpm_cmd, || None),
        Some((
            local_node,
            vec![OsString::from("--no-warnings"), codex_js.into_os_string()]
        ))
    );

    let both_line = "  \"%~dp0\\node.exe\" --no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*";
    match extract_dp0_target_from_line(both_line) {
        Some(Dp0Target::NodeScript { flags, rel_path }) => {
            assert_eq!(flags, vec!["--no-warnings".to_owned()]);
            assert_eq!(
                rel_path.trim_start_matches(['\\', '/']),
                r"node_modules\@openai\codex\bin\codex.js"
            );
        }
        other => panic!("expected NodeScript, got {other:?}"),
    }

    let clean = tmp.path().join("clean-npm");
    for ext in ["mjs", "cjs"] {
        let script = clean.join("pkg").join(format!("cli.{ext}"));
        write_fixture(&script, b"export {};");
        let shim = clean.join(format!("tool-{ext}.cmd"));
        fs::write(
            &shim,
            format!("\"%_prog%\" \"%dp0%\\pkg\\cli.{ext}\" %*\r\n"),
        )
        .expect("write");
        let fake_node = PathBuf::from(r"C:\Program Files\nodejs\node.exe");
        assert_eq!(
            resolve_windows_cmd_shim(&shim, || Some(fake_node.clone())),
            Some((fake_node, vec![script.into_os_string()]))
        );
    }
}

fn arb_seg() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9][a-zA-Z0-9._-]{0,10}",
        "@[a-z][a-z0-9-]{1,8}",
        "[a-zA-Z][a-zA-Z0-9]{1,5} [a-zA-Z0-9]{1,5}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 128, rng_seed: RngSeed::Fixed(0x5EED_0010_0001), failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_t1_3_shim_resolution_properties_over_paths_quoting_and_comments(
        dirs in prop::collection::vec(arb_seg(), 1..=3),
        stem in "[a-zA-Z][a-zA-Z0-9_-]{0,10}",
        ext in prop_oneof![Just("exe"), Just("EXE"), Just("js"), Just("mjs"), Just("cjs")],
        use_tilde in any::<bool>(),
        fwd_slash in any::<bool>(),
        indent_n in 0usize..=6,
        commented in any::<bool>(),
        exists in any::<bool>(),
        node_guard in any::<bool>(),
    ) {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path().join("npm");
        fs::create_dir_all(&dir).expect("mkdir");
        let mut target = dir.clone();
        for seg in &dirs { target.push(seg); }
        target.push(format!("{stem}.{ext}"));
        if exists { write_fixture(&target, b"x"); }
        if node_guard { write_fixture(&dir.join("node.exe"), b"MZ"); }

        let sep = if fwd_slash { "/" } else { "\\" };
        let rel = format!("{}{sep}{stem}.{ext}", dirs.join(sep));
        let tok = if use_tilde { "%~dp0" } else { "%dp0%" };
        let pad = " ".repeat(indent_n);
        let is_exe = ext.eq_ignore_ascii_case("exe");

        let mut body = String::from("@ECHO off\r\nREM \"%dp0%\\decoy\\x.exe\" %*\r\n:: \"%~dp0\\decoy\\x.js\" %*\r\n");
        if node_guard { body.push_str("IF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n)\r\n"); }
        let line = if is_exe { format!("{pad}\"{tok}{sep}{rel}\" %*\r\n") } else { format!("{pad}\"%_prog%\" --no-warnings \"{tok}{sep}{rel}\" %*\r\n") };
        if commented { body.push_str("REM "); }
        body.push_str(&line);

        let shim = dir.join("app.cmd");
        fs::write(&shim, &body).expect("write");
        let mut node_called = false;
        let fallback = PathBuf::from("resolved-node");
        let resolved = resolve_windows_cmd_shim(&shim, || { node_called = true; Some(fallback.clone()) });

        if commented || !exists {
            prop_assert_eq!(resolved, None);
        } else if is_exe {
            prop_assert!(!node_called);
            prop_assert_eq!(resolved, Some((target, Vec::new())));
        } else {
            let want_node = if node_guard { dir.join("node.exe") } else { fallback };
            prop_assert_eq!(resolved, Some((want_node, vec![OsString::from("--no-warnings"), target.into_os_string()])));
        }
    }
}

#[test]
fn inv_t1_4_prepare_claude_command_keeps_argv_tiny_and_isolates_prompt_files() {
    let tmp = TempDir::new().expect("tempdir");
    let (mcp, hub) = (tmp.path().join("mcp.json"), tmp.path().join("hub"));
    let huge_sys = format!(
        "SYS-SENTINEL\n{}\nSYS-END",
        "Role rule \"q\" & %PATH%\r\n".repeat(3000)
    );
    let huge_usr = format!(
        "USR-SENTINEL\n{}\nUSR-END",
        "Multi-line prompt café\n".repeat(3000)
    );
    assert!(huge_sys.len() > 64 * 1024 && huge_usr.len() > 64 * 1024);

    let mut req = turn_req(
        tmp.path(),
        MemberName::coordinator(),
        huge_sys.clone(),
        huge_usr,
    );
    req.attachments.push(TurnAttachment {
        filename: "spec.png".to_owned(),
        mime_type: "image/png".to_owned(),
        path: tmp.path().join("spec.png"),
        size_bytes: 512,
    });
    let expected_user = compose_claude_user_prompt(&req.user_message, &req.attachments);
    let prep = prepare_claude_command(&req, &mcp, &hub, false).expect("prepare");
    assert!(cmdline_len(prep.command.as_std()) < MAX_ARGV_BYTES);
    assert_eq!(
        prep.resolved_program.as_os_str(),
        prep.command.as_std().get_program()
    );

    let args: Vec<String> = prep
        .command
        .as_std()
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(!args.iter().any(|a| a == "--append-system-prompt"));
    for s in ["SYS-SENTINEL", "USR-SENTINEL", "spec.png"] {
        assert!(!args.iter().any(|a| a.contains(s)), "leaked {s}");
    }
    assert!(prep.stdin_payload.contains(&expected_user));
    if let Some(sys_file) = &prep.system_prompt_file {
        let i = args
            .iter()
            .position(|a| a == "--append-system-prompt-file")
            .expect("flag");
        assert_eq!(args.get(i + 1).map(PathBuf::from).as_ref(), Some(sys_file));
        assert_eq!(fs::read_to_string(sys_file).expect("read"), huge_sys);
        assert_eq!(prep.stdin_payload, expected_user);
    } else {
        assert!(prep.stdin_payload.contains(&huge_sys));
    }

    let req2 = turn_req(
        tmp.path(),
        MemberName::parse_worker("builder-1").expect("m"),
        "WORKER-2-SYS".into(),
        "msg".into(),
    );
    let prep2 = prepare_claude_command(&req2, &mcp, &hub, false).expect("prepare 2");
    if let (Some(f1), Some(f2)) = (&prep.system_prompt_file, &prep2.system_prompt_file) {
        assert_ne!(f1, f2);
        assert_eq!(fs::read_to_string(f1).expect("f1"), huge_sys);
        assert_eq!(fs::read_to_string(f2).expect("f2"), "WORKER-2-SYS");
    }

    let empty = prepare_claude_command(
        &turn_req(
            tmp.path(),
            MemberName::coordinator(),
            " \r\n\t ".into(),
            "hi".into(),
        ),
        &mcp,
        &hub,
        false,
    )
    .expect("empty");
    assert_eq!(empty.system_prompt_file, None);
    assert!(!empty.command.as_std().get_args().any(|a| matches!(
        a.to_string_lossy().as_ref(),
        "--append-system-prompt" | "--append-system-prompt-file"
    )));
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, rng_seed: RngSeed::Fixed(0x5EED_0011_0001), failure_persistence: None, ..ProptestConfig::default() })]
    #[test]
    fn inv_t1_4_proptest_argv_bounded_for_arbitrary_multiline_prompts(
        sys_unit in "[a-zA-Z0-9 \"'%\\r\\n]{8,40}", sys_n in 1usize..=2000,
        usr_unit in "[a-zA-Z0-9 \"'%\\r\\n]{8,40}", usr_n in 1usize..=2000,
    ) {
        let tmp = TempDir::new().expect("tempdir");
        let sys = format!("SYS_TAG_{}", sys_unit.repeat(sys_n));
        let usr = format!("USR_TAG_{}", usr_unit.repeat(usr_n));
        let req = turn_req(tmp.path(), MemberName::coordinator(), sys.clone(), usr.clone());
        let prep = prepare_claude_command(&req, &tmp.path().join("mcp.json"), &tmp.path().join("hub"), false).expect("prepare");
        prop_assert!(cmdline_len(prep.command.as_std()) < MAX_ARGV_BYTES);
        for arg in prep.command.as_std().get_args() {
            let s = arg.to_string_lossy();
            prop_assert!(!s.contains("SYS_TAG_") && !s.contains("USR_TAG_"));
        }
        prop_assert!(prep.stdin_payload.contains(&usr));
        if let Some(p) = prep.system_prompt_file { prop_assert_eq!(fs::read_to_string(p).expect("read"), sys); }
        else { prop_assert!(prep.stdin_payload.contains(&sys)); }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn inv_t1_4_run_turn_delivers_64kb_prompt_over_stdin_with_clean_eof() {
    let tmp = TempDir::new().expect("tempdir");
    let (argv_dump, stdin_dump) = (tmp.path().join("argv.txt"), tmp.path().join("stdin.txt"));
    let huge_sys = format!("SYS-HEAD\n{}\nSYS-TAIL", "system line\n".repeat(6000));
    let huge_usr = format!("USR-HEAD\n{}\nUSR-TAIL", "user \"q\" %PATH%\n".repeat(6000));
    let script = format!(
        "printf '%s\\n' \"$@\" > \"{}\"\ncat > \"{}\"\nprintf '{{\"type\":\"result\",\"session_id\":\"s1\",\"result\":\"done\"}}\\n'\n",
        argv_dump.display(),
        stdin_dump.display()
    );
    let mut req = turn_req(
        tmp.path(),
        MemberName::coordinator(),
        huge_sys,
        huge_usr.clone(),
    );
    req.acp_command = vec!["sh".into(), "-c".into(), script, "claude".into()];
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        ClaudeCliDriver::with_hub_home(tmp.path().join("hub")).run_turn(req),
    )
    .await
    .expect("timed out waiting for stdin EOF")
    .expect("run_turn");
    assert_eq!(out.final_text, "done");
    assert!(
        fs::read_to_string(&stdin_dump)
            .expect("stdin")
            .contains(&huge_usr)
    );
    let got_argv = fs::read_to_string(&argv_dump).expect("argv");
    assert!(
        got_argv.len() < MAX_ARGV_BYTES
            && !got_argv.contains("USR-HEAD")
            && !got_argv.contains("SYS-HEAD")
    );
}

#[test]
fn inv_t1_5_format_spawn_error_names_resolved_path_and_preserves_os_errors() {
    let path = Path::new(r"C:\npm\node_modules\@anthropic-ai\claude-code\bin\claude.exe");
    let err_206 = std::io::Error::from_raw_os_error(206);
    let msg_206 = format_spawn_error("claude", path, &err_206);
    assert!(
        msg_206.contains("failed to spawn claude")
            && msg_206.contains(&format!("(resolved: {})", path.display()))
            && msg_206.contains(&err_206.to_string()),
        "{msg_206}"
    );

    let err_batch =
        std::io::Error::new(ErrorKind::InvalidInput, "batch file arguments are invalid");
    let msg_batch = format_spawn_error("claude.cmd", Path::new(r"C:\npm\claude.cmd"), &err_batch);
    assert!(
        msg_batch.contains("failed to spawn claude.cmd")
            && msg_batch.contains(r"(resolved: C:\npm\claude.cmd)")
            && msg_batch.contains("batch file arguments are invalid"),
        "{msg_batch}"
    );
}

#[tokio::test]
async fn inv_t1_5_run_turn_spawn_failure_names_resolved_executable_path() {
    let tmp = TempDir::new().expect("tempdir");
    let missing = tmp.path().join("definitely-missing-claude-bin");
    let mut req = turn_req(
        tmp.path(),
        MemberName::coordinator(),
        "sys".into(),
        "hi".into(),
    );
    req.acp_command = vec![missing.to_string_lossy().into_owned()];
    let err = ClaudeCliDriver::with_hub_home(tmp.path().join("hub"))
        .run_turn(req)
        .await
        .expect_err("spawn must fail");
    match err {
        ProviderError::SpawnFailed { reason, .. } => {
            assert!(
                reason.contains("failed to spawn")
                    && reason.contains(&format!("(resolved: {})", missing.display())),
                "{reason}"
            );
        }
        other => panic!("expected SpawnFailed, got {other:?}"),
    }
}

#[cfg(windows)]
#[tokio::test]
async fn inv_t1_6_windows_cmd_to_exe_shim_spawns_40kb_multiline_stdin_without_os_206() {
    let tmp = TempDir::new().expect("tempdir");
    let npm = tmp.path().join("npm");
    let exe = npm.join("node_modules/@anthropic-ai/claude-code/bin/claude.exe");
    fs::create_dir_all(exe.parent().expect("parent")).expect("mkdir");
    let (argv_file, stdin_file, src) = (
        tmp.path().join("win_argv.txt"),
        tmp.path().join("win_stdin.txt"),
        tmp.path().join("mock_claude.rs"),
    );
    const MOCK_CLAUDE_TEMPLATE: &str = r#"use std::io::{Read, Write};
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.first().map(String::as_str) == Some("auth") {
        let _ = std::io::stdout().write_all(b"{\"loggedIn\":true,\"authMethod\":\"claude.ai\"}\n");
        return;
    }
    let mut b = String::new();
    let _ = std::io::stdin().read_to_string(&mut b);
    let _ = std::fs::write(__ARGV__, a.join("\n"));
    let _ = std::fs::write(__STDIN__, &b);
    let _ = std::io::stdout().write_all(b"{\"type\":\"result\",\"session_id\":\"w1\",\"result\":\"ok\"}\n");
}
"#;
    let mock = MOCK_CLAUDE_TEMPLATE
        .replace("__ARGV__", &format!("{:?}", argv_file.to_string_lossy()))
        .replace("__STDIN__", &format!("{:?}", stdin_file.to_string_lossy()));
    fs::write(&src, mock).expect("write rs");
    let out = std::process::Command::new("rustc")
        .arg(&src)
        .arg("-o")
        .arg(&exe)
        .output()
        .expect("rustc");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let cmd_shim = npm.join("claude.cmd");
    fs::write(&cmd_shim, REAL_CLAUDE_EXE_SHIM).expect("write claude.cmd");
    assert_eq!(
        swarm_runner::adapters::platform::resolve_command_for_execution(cmd_shim.as_os_str()),
        (exe, Vec::new())
    );

    let st = swarm_runner::adapters::platform::background_std_command(&cmd_shim)
        .arg("line1\nline2\r\nline3")
        .stdin(std::process::Stdio::null())
        .status()
        .expect("spawn multiline");
    assert!(st.success());

    let huge_sys = format!("WIN-SYS\n{}", "system \"x\" %PATH%\r\n".repeat(2500));
    let huge_usr = format!("WIN-USR\n{}", "user prompt line\r\n".repeat(2500));
    assert!(huge_sys.len() > 40_000 && huge_usr.len() > 40_000);
    let mut req = turn_req(
        tmp.path(),
        MemberName::coordinator(),
        huge_sys,
        huge_usr.clone(),
    );
    req.acp_command = vec![cmd_shim.to_string_lossy().into_owned()];
    let res = tokio::time::timeout(
        Duration::from_secs(15),
        ClaudeCliDriver::with_hub_home(tmp.path().join("hub")).run_turn(req),
    )
    .await
    .expect("timed out")
    .expect("run_turn");
    assert_eq!(res.final_text, "ok");
    assert!(
        fs::read_to_string(&stdin_file)
            .expect("stdin")
            .contains(&huge_usr)
    );
    let got_argv = fs::read_to_string(&argv_file).expect("argv");
    assert!(
        got_argv.len() < MAX_ARGV_BYTES
            && !got_argv.contains("WIN-USR")
            && !got_argv.contains("WIN-SYS")
    );
}
