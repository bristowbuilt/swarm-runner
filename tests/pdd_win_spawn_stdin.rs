//! PDD Layer 1 proof suite for T1 (`campaign-t1-review-fix-a-3-10-11-12-18-co`), Proof Tier: `Stateful`.
//! - `INV-T1-1/2`: `%dp0%`/`%~dp0` `.exe`, `.js`/`.mjs`/`.cjs`, and one-line `@IF EXIST ... ELSE (...)` shims unwrap cleanly.
//! - `INV-T1-3`: Seeded `proptest` over shim paths, quoting, comments, and one-line `@IF EXIST`.
//! - `INV-T1-4`: Claude keeps argv `< 2048` B, unconditionally writes prompt files on disk, closes stdin cleanly.
//! - `INV-T1-5`: Spawn failures name both program and `(resolved: <path>)` without masking OS errors.
//! - `INV-T1-6`: `#[cfg(windows)]` live `.cmd` -> `.exe` spawn with > 40 KB multi-line stdin.
//! - `INV-T1-7`: Codex passes `-` on tiny argv (`< 2048` B) and delivers 64 KB+ prompts via stdin (fresh & resume).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for counterexample diagnostics"
)]

use std::{
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

use proptest::{prelude::*, test_runner::RngSeed};
use tempfile::TempDir;

use swarm_runner::adapters::drivers::claude_cli::{
    ClaudeCliDriver, compose_claude_user_prompt, prepare_claude_command,
};
use swarm_runner::adapters::drivers::codex_cli::build_codex_exec_args;
#[cfg(unix)]
use swarm_runner::adapters::drivers::codex_cli::{CodexCliDriver, compose_codex_prompt};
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
const ONE_LINE_IF_JS_SHIM: &str = "@IF EXIST \"%~dp0\\node.exe\" (\"%~dp0\\node.exe\" \
--no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*) ELSE \
(node --no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*)\r\n";
const ONE_LINE_IF_EXE_SHIM: &str = "@IF EXIST \
\"%~dp0\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" \
(\"%~dp0\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" %*) ELSE (exit /b 1)\r\n";

/// Join a `/`-separated relative path one component at a time, so Windows gets `\` separators.
fn join_rel(base: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(base.to_path_buf(), |p, c| p.join(c))
}

fn cmdline_len(cmd: &std::process::Command) -> usize {
    let args: usize = cmd.get_args().map(|a| a.to_string_lossy().len() + 3).sum();
    cmd.get_program().to_string_lossy().len() + args
}

fn turn_req(dir: &Path, member: MemberName, sys: &str, user: &str) -> TurnRequest {
    TurnRequest {
        member,
        role: RoleId::Builder,
        driver: "claude".to_owned(),
        model: "sonnet".to_owned(),
        acp_command: Vec::new(),
        billing: Some(Billing::ApiKey),
        cwd: dir.to_path_buf(),
        run_dir: dir.join("run"),
        system_prompt: sys.to_owned(),
        user_message: user.to_owned(),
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

fn coord_req(dir: &Path, sys: &str, user: &str) -> TurnRequest {
    turn_req(dir, MemberName::coordinator(), sys, user)
}

fn write_file(path: &Path, content: &[u8]) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).expect("mkdir");
    }
    fs::write(path, content).expect("write");
}

fn write_shim(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, body).expect("write shim");
    p
}

fn resolve_no_node(shim: &Path) -> Option<(PathBuf, Vec<OsString>)> {
    resolve_windows_cmd_shim(shim, || None)
}

#[cfg(unix)]
fn sh_dump_cmd(argv: &Path, stdin: &Path, jsonl: &str, bin: &str) -> Vec<String> {
    let (a, s) = (argv.display(), stdin.display());
    let script = format!("printf '%s\\n' \"$@\" > \"{a}\"\ncat > \"{s}\"\n{jsonl}");
    vec!["sh".into(), "-c".into(), script, bin.into()]
}

#[test]
fn inv_t1_1_and_2_exe_js_and_one_line_if_exist_shims_unwrap_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let npm = tmp.path().join("npm");
    let exe = join_rel(
        &npm,
        "node_modules/@anthropic-ai/claude-code/bin/claude.exe",
    );
    let js = join_rel(&npm, "node_modules/@openai/codex/bin/codex.js");
    let node = npm.join("node.exe");
    write_file(&exe, b"MZ");
    write_file(&js, b"console.log('ok');");
    write_file(&node, b"MZ");

    let claude_cmd = write_shim(&npm, "claude.cmd", REAL_CLAUDE_EXE_SHIM);
    let mut node_called = false;
    let res = resolve_windows_cmd_shim(&claude_cmd, || {
        node_called = true;
        Some(PathBuf::from("node.exe"))
    });
    assert_eq!(res, Some((exe.clone(), Vec::new())));
    assert!(!node_called);

    // One-line `@IF EXIST ... (...) ELSE (...)` shims (Node .js and native .exe).
    let flag_js = vec![OsString::from("--no-warnings"), js.clone().into_os_string()];
    let one_js = write_shim(&npm, "one-js.cmd", ONE_LINE_IF_JS_SHIM);
    assert_eq!(
        resolve_no_node(&one_js),
        Some((node.clone(), flag_js.clone()))
    );
    let one_exe = write_shim(&npm, "one-exe.cmd", ONE_LINE_IF_EXE_SHIM);
    assert_eq!(resolve_no_node(&one_exe), Some((exe.clone(), Vec::new())));

    // Multi-line .js shims (npm + pnpm) stay intact with sibling node.exe.
    let codex_cmd = write_shim(&npm, "codex.cmd", REAL_CODEX_JS_SHIM);
    let want_c = Some((node.clone(), vec![js.into_os_string()]));
    assert_eq!(resolve_no_node(&codex_cmd), want_c);
    let pnpm_cmd = write_shim(&npm, "pnpm.cmd", PNPM_NODE_JS_SHIM);
    assert_eq!(resolve_no_node(&pnpm_cmd), Some((node, flag_js)));

    // Multi-line .BAT, ignored lines, and direct line extraction.
    let bat_body = "REM \"%dp0%\\a.exe\" %*\r\n:: \"%~dp0\\b.exe\" %*\r\n\
        @IF EXIST \"%~dp0\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" (\r\n  \
        \"%~dp0/node_modules/@anthropic-ai/claude-code/bin/claude.exe\" %*\r\n)\r\n";
    let bat = write_shim(&npm, "alt.BAT", bat_body);
    assert_eq!(resolve_no_node(&bat), Some((exe.clone(), Vec::new())));
    for line in [
        "REM \"%dp0%\\bin\\claude.exe\" %*",
        "  :: \"%~dp0\\bin\\claude.exe\" %*",
        "IF EXIST \"%dp0%\\node.exe\" (",
        "  SET \"_prog=%dp0%\\node.exe\"",
    ] {
        assert_eq!(extract_dp0_target_from_line(line), None, "{line}");
    }
    let both = "  \"%~dp0\\node.exe\" --no-warnings \"%~dp0\\node_modules\\@openai\\codex\\bin\\codex.js\" %*";
    let is_js = matches!(
        extract_dp0_target_from_line(both),
        Some(Dp0Target::NodeScript { flags, .. }) if flags == ["--no-warnings"]
    );
    assert!(is_js);

    // .mjs/.cjs fallback node + negative cases (missing, commented, non-batch).
    let clean = tmp.path().join("clean");
    for ext in ["mjs", "cjs"] {
        let s = clean.join("pkg").join(format!("cli.{ext}"));
        write_file(&s, b"export {};");
        let body = format!("\"%_prog%\" \"%dp0%\\pkg\\cli.{ext}\" %*\r\n");
        let sh = write_shim(&clean, &format!("t-{ext}.cmd"), &body);
        let fake = PathBuf::from(r"C:\Program Files\nodejs\node.exe");
        let got = resolve_windows_cmd_shim(&sh, || Some(fake.clone()));
        assert_eq!(got, Some((fake, vec![s.into_os_string()])));
    }
    let miss = write_shim(&npm, "miss.cmd", "\"%dp0%\\bin\\absent.exe\" %*\r\n");
    let rem_s = "REM \"%dp0%\\node_modules\\@anthropic-ai\\claude-code\\bin\\claude.exe\" %*\r\n";
    let rem = write_shim(&npm, "rem.cmd", rem_s);
    assert_eq!(resolve_no_node(&miss), None);
    assert_eq!(resolve_no_node(&rem), None);
    assert!(!is_windows_batch_script(&exe) && resolve_no_node(&exe).is_none());
}

fn arb_seg() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9][a-zA-Z0-9._-]{0,10}",
        "@[a-z][a-z0-9-]{1,8}",
        "[a-zA-Z][a-zA-Z0-9]{1,5} [a-zA-Z0-9]{1,5}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, rng_seed: RngSeed::Fixed(0x5EED_0010_0001), failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn inv_t1_3_shim_resolution_properties_over_paths_quoting_comments_and_one_line_if(
        dirs in prop::collection::vec(arb_seg(), 1..=3), stem in "[a-zA-Z][a-zA-Z0-9_-]{0,10}",
        ext in prop_oneof![Just("exe"), Just("EXE"), Just("js"), Just("mjs"), Just("cjs")],
        use_tilde in any::<bool>(), fwd_slash in any::<bool>(), indent_n in 0usize..=6,
        commented in any::<bool>(), exists in any::<bool>(), node_guard in any::<bool>(), one_line_if in any::<bool>(),
    ) {
        let tmp = TempDir::new().expect("tempdir");
        let dir = tmp.path().join("npm");
        fs::create_dir_all(&dir).expect("mkdir");
        let mut target = dirs.iter().fold(dir.clone(), |p, s| p.join(s));
        target.push(format!("{stem}.{ext}"));
        if exists { write_file(&target, b"x"); }
        if node_guard { write_file(&dir.join("node.exe"), b"MZ"); }
        let (sep, tok, pad) = (if fwd_slash { "/" } else { "\\" }, if use_tilde { "%~dp0" } else { "%dp0%" }, " ".repeat(indent_n));
        let (rel, is_exe) = (format!("{}{sep}{stem}.{ext}", dirs.join(sep)), ext.eq_ignore_ascii_case("exe"));
        let mut body = String::from("@ECHO off\r\nREM \"%dp0%\\decoy\\x.exe\" %*\r\n:: \"%~dp0\\decoy\\x.js\" %*\r\n");
        if node_guard && !one_line_if { body.push_str("IF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n)\r\n"); }
        let line = match (is_exe, one_line_if) {
            (true, false) => format!("{pad}\"{tok}{sep}{rel}\" %*\r\n"),
            (true, true) => format!("{pad}@IF EXIST \"{tok}{sep}{rel}\" (\"{tok}{sep}{rel}\" %*) ELSE (exit /b 1)\r\n"),
            (false, false) => format!("{pad}\"%_prog%\" --no-warnings \"{tok}{sep}{rel}\" %*\r\n"),
            (false, true) => format!("{pad}@IF EXIST \"{tok}{sep}node.exe\" (\"{tok}{sep}node.exe\" --no-warnings \"{tok}{sep}{rel}\" %*) ELSE (node --no-warnings \"{tok}{sep}{rel}\" %*)\r\n"),
        };
        if commented { body.push_str("REM "); }
        body.push_str(&line);
        let shim = write_shim(&dir, "app.cmd", &body);
        let (mut node_called, fallback) = (false, PathBuf::from("resolved-node"));
        let resolved = resolve_windows_cmd_shim(&shim, || { node_called = true; Some(fallback.clone()) });
        if commented || !exists { prop_assert_eq!(resolved, None); }
        else if is_exe { prop_assert!(!node_called); prop_assert_eq!(resolved, Some((target, Vec::new()))); }
        else {
            let want_node = if node_guard { dir.join("node.exe") } else { fallback };
            prop_assert_eq!(resolved, Some((want_node, vec![OsString::from("--no-warnings"), target.into_os_string()])));
        }
    }

    #[test]
    fn inv_t1_4_proptest_argv_bounded_for_arbitrary_multiline_prompts(
        sys_unit in "[a-zA-Z0-9 \"'%\\r\\n]{8,40}", sys_n in 1usize..=2000,
        usr_unit in "[a-zA-Z0-9 \"'%\\r\\n]{8,40}", usr_n in 1usize..=2000,
    ) {
        let tmp = TempDir::new().expect("tempdir");
        let (sys, usr) = (format!("SYS_TAG_{}", sys_unit.repeat(sys_n)), format!("USR_TAG_{}", usr_unit.repeat(usr_n)));
        let req = coord_req(tmp.path(), &sys, &usr);
        let prep = prepare_claude_command(&req, &tmp.path().join("mcp.json"), &tmp.path().join("hub"), false).expect("prepare");
        prop_assert!(cmdline_len(prep.command.as_std()) < MAX_ARGV_BYTES);
        for arg in prep.command.as_std().get_args() {
            let s = arg.to_string_lossy();
            prop_assert!(!s.contains("SYS_TAG_") && !s.contains("USR_TAG_"));
        }
        prop_assert!(prep.stdin_payload.contains(&usr));
        let p = prep.system_prompt_file.expect("non-empty system prompt must create file");
        prop_assert!(p.is_file() && fs::read_to_string(p).expect("read") == sys);
    }

    #[test]
    fn inv_t1_7_codex_argv_bounded_and_uses_stdin_dash_for_fresh_and_resume(
        unit in "[a-zA-Z0-9 \"'%\\r\\n]{8,40}", repeat_n in 1usize..=2000,
        resume in prop::option::of("[a-z0-9-]{6,20}"),
    ) {
        let tmp = TempDir::new().expect("tempdir");
        let prompt = format!("CODEX_PROMPT_TAG_{}", unit.repeat(repeat_n));
        let mut req = coord_req(tmp.path(), "", &prompt);
        req.driver = "codex".to_owned(); req.model = "gpt-5".to_owned(); req.resume_session_id = resume.clone();
        let args = build_codex_exec_args(&req, None, &prompt);
        let argv_bytes: usize = args.iter().map(|a| a.len() + 3).sum();
        prop_assert!(argv_bytes < MAX_ARGV_BYTES, "argv too large: {argv_bytes}");
        prop_assert!(!args.iter().any(|a| a.contains("CODEX_PROMPT_TAG_")));
        prop_assert_eq!(args.last().map(String::as_str), Some("-"));
        if let Some(sid) = resume {
            prop_assert_eq!(args.first().map(String::as_str), Some("exec"));
            prop_assert_eq!(args.get(1).map(String::as_str), Some("resume"));
            prop_assert!(args.iter().position(|a| a == &sid).expect("resume sid") < args.len() - 1);
        }
    }
}

fn cmd_args(cmd: &std::process::Command) -> Vec<String> {
    cmd.get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

async fn within_15s<T>(fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(15), fut)
        .await
        .expect("timed out")
}

#[test]
fn inv_t1_4_prepare_claude_command_keeps_argv_tiny_and_writes_prompt_files() {
    const SYS_FLAG: &str = "--append-system-prompt-file";
    let tmp = TempDir::new().expect("tempdir");
    let d = tmp.path();
    let (mcp, hub) = (d.join("mcp.json"), d.join("hub"));
    let huge_sys = format!(
        "SYS-SENTINEL\n{}\nSYS-END",
        "Role \"q\" & %PATH%\r\n".repeat(4000)
    );
    let huge_usr = format!(
        "USR-SENTINEL\n{}\nUSR-END",
        "Multi-line café\n".repeat(4000)
    );
    assert!(huge_sys.len() > 64 * 1024 && huge_usr.len() > 64 * 1024);

    let mut req = coord_req(d, &huge_sys, &huge_usr);
    req.attachments.push(TurnAttachment {
        filename: "spec.png".to_owned(),
        mime_type: "image/png".to_owned(),
        path: d.join("spec.png"),
        size_bytes: 512,
    });
    let want_user = compose_claude_user_prompt(&req.user_message, &req.attachments);
    let prep = prepare_claude_command(&req, &mcp, &hub, false).expect("prepare");
    let std_cmd = prep.command.as_std();
    assert!(cmdline_len(std_cmd) < MAX_ARGV_BYTES);
    assert_eq!(prep.resolved_program.as_os_str(), std_cmd.get_program());

    let args = cmd_args(std_cmd);
    assert!(!args.iter().any(|a| a == "--append-system-prompt"));
    for s in ["SYS-SENTINEL", "USR-SENTINEL", "spec.png"] {
        assert!(!args.iter().any(|a| a.contains(s)), "leaked {s}");
    }
    let f1 = prep.system_prompt_file.expect("prompt file required");
    assert!(f1.is_file(), "system prompt file must exist on disk");
    let idx = args.iter().position(|a| a == SYS_FLAG).expect("flag");
    assert_eq!(args.get(idx + 1).map(PathBuf::from).as_ref(), Some(&f1));
    assert_eq!(fs::read_to_string(&f1).expect("read"), huge_sys);
    assert_eq!(prep.stdin_payload, want_user);

    let w1 = MemberName::parse_worker("builder-1").expect("m");
    let prep2 = prepare_claude_command(&turn_req(d, w1, "W2-SYS", "msg"), &mcp, &hub, false)
        .expect("prepare 2");
    let f2 = prep2.system_prompt_file.expect("worker 2 file required");
    assert!(f2.is_file() && f1 != f2);
    assert_eq!(fs::read_to_string(&f1).expect("f1"), huge_sys);
    assert_eq!(fs::read_to_string(&f2).expect("f2"), "W2-SYS");

    let empty =
        prepare_claude_command(&coord_req(d, " \r\n\t ", "hi"), &mcp, &hub, false).expect("empty");
    assert_eq!(empty.system_prompt_file, None);
    let eargs = cmd_args(empty.command.as_std());
    assert!(
        !eargs
            .iter()
            .any(|a| a == "--append-system-prompt" || a == SYS_FLAG)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn inv_t1_4_and_7_claude_and_codex_deliver_64kb_prompts_over_stdin() {
    let tmp = TempDir::new().expect("tempdir");
    let d = tmp.path();
    let huge_sys = format!("SYS-HEAD\n{}\nSYS-TAIL", "sys rule\n".repeat(6000));
    let huge_usr = format!("USR-HEAD\n{}\nUSR-TAIL", "usr \"q\" %PATH%\n".repeat(6000));
    let hub = d.join("hub");
    let ok_argv =
        |s: &str| s.len() < MAX_ARGV_BYTES && !s.contains("SYS-HEAD") && !s.contains("USR-HEAD");

    // 1. Claude live stdin EOF + tiny argv.
    let (ca, cs) = (d.join("c.a"), d.join("c.s"));
    let claude_jsonl =
        "printf '{\"type\":\"result\",\"session_id\":\"s1\",\"result\":\"done\"}\\n'\n";
    let mut creq = coord_req(d, &huge_sys, &huge_usr);
    creq.acp_command = sh_dump_cmd(&ca, &cs, claude_jsonl, "claude");
    let cdrv = ClaudeCliDriver::with_hub_home(hub.clone());
    let claude_res = within_15s(cdrv.run_turn(creq)).await.expect("claude");
    assert_eq!(claude_res.final_text, "done");
    assert!(fs::read_to_string(&cs).expect("stdin").contains(&huge_usr));
    assert!(ok_argv(&fs::read_to_string(&ca).expect("argv")));

    // 2. Codex live stdin EOF + `-` on tiny argv for BOTH fresh and resume turns.
    let xdrv = CodexCliDriver::with_hub_home(hub);
    let codex_jsonl = "printf '{\"type\":\"thread.started\",\"thread_id\":\"t1\"}\\n'\n\
                       printf '{\"type\":\"item.completed\",\"item\":{\"id\":\"i1\",\"type\":\"agent_message\",\"text\":\"codex-ok\"}}\\n'\n";
    let cases = [
        ("fresh", None),
        ("resume", Some("thread-resume-42".to_owned())),
    ];
    for (label, sid) in cases {
        let (xa, xs) = (d.join(format!("{label}.a")), d.join(format!("{label}.s")));
        let mut xreq = coord_req(d, &huge_sys, &huge_usr);
        xreq.driver = "codex".to_owned();
        xreq.model = "gpt-5".to_owned();
        xreq.mcp_url.clear();
        xreq.resume_session_id = sid.clone();
        xreq.acp_command = sh_dump_cmd(&xa, &xs, codex_jsonl, "codex");

        let expected = compose_codex_prompt(&huge_sys, &huge_usr, &[], sid.is_some());
        let codex_res = within_15s(xdrv.run_turn(xreq)).await.expect("codex");
        assert_eq!(codex_res.final_text, "codex-ok");
        let argv_text = fs::read_to_string(&xa).expect("argv");
        let lines: Vec<&str> = argv_text.lines().collect();
        assert!(
            ok_argv(&argv_text),
            "{label} argv too large: {}",
            argv_text.len()
        );
        assert_eq!(lines.last().copied(), Some("-"), "{label}: {lines:?}");
        if let Some(ref s) = sid {
            assert!(lines.contains(&"resume") && lines.contains(&s.as_str()));
        }
        let stdin_text = fs::read_to_string(&xs).expect("stdin");
        assert_eq!(
            stdin_text.trim_end_matches('\n'),
            expected.trim_end_matches('\n')
        );
    }
}

#[tokio::test]
async fn inv_t1_5_spawn_errors_name_resolved_path_and_preserve_os_errors() {
    let p = Path::new(r"C:\npm\node_modules\@anthropic-ai\claude-code\bin\claude.exe");
    let e206 = std::io::Error::from_raw_os_error(206);
    let m206 = format_spawn_error("claude", p, &e206);
    let r206 = format!("(resolved: {})", p.display());
    assert!(m206.contains("failed to spawn claude") && m206.contains(&e206.to_string()));
    assert!(m206.contains(&r206));

    let ebat = std::io::Error::new(ErrorKind::InvalidInput, "batch file arguments are invalid");
    let mbat = format_spawn_error("claude.cmd", Path::new(r"C:\npm\claude.cmd"), &ebat);
    let ok_bat = mbat.contains("failed to spawn claude.cmd")
        && mbat.contains(r"(resolved: C:\npm\claude.cmd)")
        && mbat.contains("batch file arguments are invalid");
    assert!(ok_bat, "{mbat}");

    let tmp = TempDir::new().expect("tempdir");
    let missing = tmp.path().join("definitely-missing-claude-bin");
    let mut req = coord_req(tmp.path(), "sys", "hi");
    req.acp_command = vec![missing.to_string_lossy().into_owned()];
    let drv = ClaudeCliDriver::with_hub_home(tmp.path().join("hub"));
    let err = drv.run_turn(req).await.expect_err("fail");
    let want = format!("(resolved: {})", missing.display());
    let ProviderError::SpawnFailed { reason, .. } = err else {
        panic!("expected SpawnFailed, got {err:?}")
    };
    assert!(
        reason.contains("failed to spawn") && reason.contains(&want),
        "{reason}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn inv_t1_6_windows_cmd_to_exe_shim_spawns_40kb_multiline_stdin_without_os_206() {
    const MOCK: &str = "use std::io::{Read,Write};fn main(){let a:Vec<String>=std::env::args().skip(1).collect();\
if a.first().map(String::as_str)==Some(\"auth\"){let _=std::io::stdout().write_all(b\"{\\\"loggedIn\\\":true,\\\"authMethod\\\":\\\"claude.ai\\\"}\\n\");return;}\
let mut b=String::new();let _=std::io::stdin().read_to_string(&mut b);let _=std::fs::write(__A__,a.join(\"\\n\"));\
let _=std::fs::write(__S__,&b);let _=std::io::stdout().write_all(b\"{\\\"type\\\":\\\"result\\\",\\\"session_id\\\":\\\"w1\\\",\\\"result\\\":\\\"ok\\\"}\\n\");}";
    use swarm_runner::adapters::platform::{background_std_command, resolve_command_for_execution};
    let tmp = TempDir::new().expect("tempdir");
    let d = tmp.path();
    let npm = d.join("npm");
    let exe = join_rel(
        &npm,
        "node_modules/@anthropic-ai/claude-code/bin/claude.exe",
    );
    fs::create_dir_all(exe.parent().expect("parent")).expect("mkdir");
    let (af, sf, src) = (d.join("a.txt"), d.join("s.txt"), d.join("m.rs"));
    let code = MOCK
        .replace("__A__", &format!("{:?}", af.to_string_lossy()))
        .replace("__S__", &format!("{:?}", sf.to_string_lossy()));
    fs::write(&src, code).expect("write rs");
    let out = std::process::Command::new("rustc")
        .args([&src, &PathBuf::from("-o"), &exe])
        .output()
        .expect("rustc");
    let err_s = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err_s}");

    let shim = write_shim(&npm, "claude.cmd", REAL_CLAUDE_EXE_SHIM);
    let resolved = resolve_command_for_execution(shim.as_os_str());
    assert_eq!(resolved, (exe, Vec::new()));
    let mut bg = background_std_command(&shim);
    let st = bg
        .arg("l1\nl2\r\nl3")
        .stdin(std::process::Stdio::null())
        .status();
    assert!(st.expect("spawn").success());

    let huge_sys = format!("WIN-SYS\n{}", "system \"x\" %PATH%\r\n".repeat(2500));
    let huge_usr = format!("WIN-USR\n{}", "user prompt line\r\n".repeat(2500));
    let mut req = coord_req(d, &huge_sys, &huge_usr);
    req.acp_command = vec![shim.to_string_lossy().into_owned()];
    let drv = ClaudeCliDriver::with_hub_home(d.join("hub"));
    let res = within_15s(drv.run_turn(req)).await.expect("run_turn");
    assert_eq!(res.final_text, "ok");
    assert!(fs::read_to_string(&sf).expect("stdin").contains(&huge_usr));
    let argv = fs::read_to_string(&af).expect("argv");
    assert!(argv.len() < MAX_ARGV_BYTES && !argv.contains("WIN-USR") && !argv.contains("WIN-SYS"));
}
