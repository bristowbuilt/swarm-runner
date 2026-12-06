#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration tests assert external process, jig, CLI, and MCP contracts directly"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::response::Html;
use axum::routing::get;
use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::adapters::visual_qa::{
    VisualQaError, VisualQaOptions, resolve_visual_qa_out_dir, run_visual_qa,
};
use swarm_runner::core::mentions::{ScreenshotFlag, parse_post_signals};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, RoleId, WorkspaceMode};
use swarm_runner::core::visual_qa::{VisualQaReport, VisualQaStatus};

#[cfg(unix)]
fn write_executable_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create script parent dir");
    }
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod 755");
}

/// Adds an independent visual critic and returns its MCP token; only such roles may run
/// `run_visual_qa`.
fn add_visual_critic(broker: &SwarmBroker) -> String {
    broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "critic".to_owned(),
                role: RoleId::VisualCritic,
                brief: "visual QA".to_owned(),
                model: None,
                workspace: WorkspaceMode::Inherit,
                channels: vec!["main".to_owned()],
                fork: None,
                owned_paths: Vec::new(),
            },
        )
        .expect("add critic");
    broker
        .list_members_with_tokens()
        .expect("members")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == "critic")
        .map(|(_, token)| token)
        .expect("critic token")
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_swarm-runner"))
}

fn init_git_repo(dir: &Path) {
    let init = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .expect("git init");
    assert!(init.success(), "git init must succeed");
    let _ = Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(dir)
        .status();
    let _ = Command::new("git")
        .args(["config", "user.name", "Test User"])
        .current_dir(dir)
        .status();
}

// ---------------------------------------------------------------------------
// 1. POSIX Syntax, Permissions & PacksLoader Embedded Precedence
// ---------------------------------------------------------------------------

#[test]
fn typescript_and_python_jigs_pass_sh_syntax_and_embedded_packs_loader() {
    let ts_path = manifest_dir().join("packs/jigs/typescript/check");
    let py_path = manifest_dir().join("packs/jigs/python/check");
    assert!(ts_path.is_file(), "packs/jigs/typescript/check must exist");
    assert!(py_path.is_file(), "packs/jigs/python/check must exist");

    for script in [&ts_path, &py_path] {
        let out = Command::new("sh")
            .arg("-n")
            .arg(script)
            .output()
            .expect("run sh -n");
        assert!(
            out.status.success(),
            "sh -n failed for {}: {}",
            script.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(script).expect("meta").permissions().mode();
            assert_eq!(
                mode & 0o111,
                0o111,
                "jig script {} must be executable (0o755)",
                script.display()
            );
        }
    }

    assert!(PacksLoader::verify_embedded_packs_available());

    let tmp = TempDir::new().expect("tempdir");
    let target = tmp.path().join("target-repo");
    fs::create_dir_all(&target).expect("mkdir target");

    // Tier 3: embedded fallback when packs_root does not exist.
    let embedded_loader = PacksLoader::new(tmp.path().join("missing-packs"));
    for jig in ["typescript", "python", "rust"] {
        let resolved = embedded_loader
            .resolve_jig_check_script(&target, &[], jig)
            .expect("embedded jig must resolve");
        assert!(resolved.is_file());
        assert!(!resolved.starts_with(&target));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&resolved).expect("meta").permissions().mode();
            assert_eq!(mode & 0o111, 0o111);
        }
    }

    // Tier 2: on-disk packs_root overrides embedded.
    let disk_packs = tmp.path().join("disk-packs");
    let disk_ts = disk_packs.join("jigs/typescript/check");
    #[cfg(unix)]
    write_executable_script(&disk_ts, "#!/bin/sh\necho disk-pack\nexit 0\n");
    let disk_loader = PacksLoader::new(disk_packs);
    assert_eq!(
        disk_loader.resolve_jig_check_script(&target, &[], "typescript"),
        Some(disk_ts)
    );

    // Tier 1: <target>/.swarm/jigs/<name>/check overrides both disk packs and embedded.
    let local_override = target.join(".swarm/jigs/typescript/check");
    #[cfg(unix)]
    write_executable_script(&local_override, "#!/bin/sh\necho local-override\nexit 0\n");
    assert_eq!(
        disk_loader.resolve_jig_check_script(&target, &[], "typescript"),
        Some(local_override)
    );
}

// ---------------------------------------------------------------------------
// 2. Executable TypeScript Jig End-to-End Semantics (0 / 1 / 2)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn typescript_jig_enforces_exit_codes_and_lockfile_detection() {
    let tmp = TempDir::new().expect("tempdir");
    let loader = PacksLoader::new(tmp.path().join("missing-packs"));
    let project = tmp.path().join("web-app");
    fs::create_dir_all(&project).expect("mkdir project");
    init_git_repo(&project);

    let script = loader
        .resolve_jig_check_script(&project, &[], "typescript")
        .expect("resolve embedded typescript jig");

    // Lockfile pins pnpm; fake bin directory provides deterministic pnpm stub.
    fs::write(project.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").expect("write lockfile");
    fs::write(
        project.join("package.json"),
        r#"{
  "name": "fixture-web",
  "scripts": {
    "typecheck": "tsc --noEmit",
    "lint": "eslint .",
    "test": "vitest run"
  }
}"#,
    )
    .expect("write package.json");

    let fake_bin = tmp.path().join("fake-bin");
    let stub_pnpm = fake_bin.join("pnpm");
    write_executable_script(
        &stub_pnpm,
        "#!/bin/sh\n\
         if [ \"${FAKE_PNPM_FAIL:-}\" = \"$2\" ]; then\n\
           echo \"simulated failure in $2\"\n\
           exit 1\n\
         fi\n\
         echo \"pnpm ok: $*\"\n\
         exit 0\n",
    );
    let base_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let path_with_fake = format!("{}:{base_path}", fake_bin.display());

    // 1. Invalid --base -> exit 2.
    let bad_base = Command::new(&script)
        .args(["--base", "deadbeef00000000"])
        .arg(&project)
        .env("PATH", &path_with_fake)
        .output()
        .expect("run ts jig bad base");
    assert_eq!(bad_base.status.code(), Some(2));

    // 2. Missing detected package manager (`yarn.lock` with stripped PATH) -> exit 2.
    let missing_proj = tmp.path().join("missing-pm");
    fs::create_dir_all(&missing_proj).expect("mkdir missing_proj");
    fs::write(missing_proj.join("yarn.lock"), "# yarn lockfile v1\n").expect("write yarn.lock");
    let missing_pm = Command::new(&script)
        .arg(&missing_proj)
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("run ts jig missing pm");
    assert_eq!(
        missing_pm.status.code(),
        Some(2),
        "expected exit 2 for missing yarn, got stderr={}",
        String::from_utf8_lossy(&missing_pm.stderr)
    );

    // 3. All scripts pass -> exit 0.
    let pass = Command::new(&script)
        .arg(&project)
        .env("PATH", &path_with_fake)
        .output()
        .expect("run ts jig pass");
    assert_eq!(
        pass.status.code(),
        Some(0),
        "expected exit 0, got stdout={} stderr={}",
        String::from_utf8_lossy(&pass.stdout),
        String::from_utf8_lossy(&pass.stderr)
    );

    // 4. Failing lint script -> exit 1 with diagnostic output.
    let fail = Command::new(&script)
        .arg(&project)
        .env("PATH", &path_with_fake)
        .env("FAKE_PNPM_FAIL", "lint")
        .output()
        .expect("run ts jig fail");
    assert_eq!(fail.status.code(), Some(1));
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&fail.stdout),
        String::from_utf8_lossy(&fail.stderr)
    );
    assert!(
        combined.contains("simulated failure in lint"),
        "expected failure tail in output: {combined}"
    );
}

// ---------------------------------------------------------------------------
// 3. Executable Python Jig End-to-End Semantics (0 / 1 / 2)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn python_jig_enforces_exit_codes_and_venv_detection() {
    let tmp = TempDir::new().expect("tempdir");
    let loader = PacksLoader::new(tmp.path().join("missing-packs"));
    let project = tmp.path().join("py-app");
    fs::create_dir_all(&project).expect("mkdir py-app");
    init_git_repo(&project);

    let script = loader
        .resolve_jig_check_script(&project, &[], "python")
        .expect("resolve embedded python jig");

    // Set up deterministic .venv/bin stubs inside the project.
    let venv_bin = project.join(".venv/bin");
    write_executable_script(&venv_bin.join("python3"), "#!/bin/sh\nexit 0\n");
    write_executable_script(
        &venv_bin.join("ruff"),
        "#!/bin/sh\n\
         if [ \"${FAKE_RUFF_FAIL:-}\" = \"1\" ]; then\n\
           echo \"E999 synthetic ruff lint error\"\n\
           exit 1\n\
         fi\n\
         exit 0\n",
    );
    write_executable_script(
        &venv_bin.join("pytest"),
        "#!/bin/sh\n\
         if [ \"${FAKE_PYTEST_FAIL:-}\" = \"1\" ]; then\n\
           echo \"FAILED test_math.py::test_add\"\n\
           exit 1\n\
         fi\n\
         exit 0\n",
    );

    // 1. Invalid --base -> exit 2.
    let bad_base = Command::new(&script)
        .args(["--base", "not-a-valid-sha"])
        .arg(&project)
        .output()
        .expect("run py jig bad base");
    assert_eq!(bad_base.status.code(), Some(2));

    // 2. Missing Python runtime (no .venv and empty PATH without python3/uv) -> exit 2.
    let no_py_proj = tmp.path().join("no-py");
    fs::create_dir_all(&no_py_proj).expect("mkdir no_py_proj");
    let empty_bin = tmp.path().join("empty-bin");
    fs::create_dir_all(&empty_bin).expect("mkdir empty_bin");
    let missing_py = Command::new("/bin/sh")
        .arg(&script)
        .arg(&no_py_proj)
        .env("PATH", &empty_bin)
        .output()
        .expect("run py jig missing runtime");
    assert_eq!(missing_py.status.code(), Some(2));

    // 3. Passing ruff + pytest -> exit 0.
    let pass = Command::new(&script)
        .arg(&project)
        .output()
        .expect("run py jig pass");
    assert_eq!(
        pass.status.code(),
        Some(0),
        "expected exit 0, got stdout={} stderr={}",
        String::from_utf8_lossy(&pass.stdout),
        String::from_utf8_lossy(&pass.stderr)
    );

    // 4. Failing ruff -> exit 1.
    let fail_ruff = Command::new(&script)
        .arg(&project)
        .env("FAKE_RUFF_FAIL", "1")
        .output()
        .expect("run py jig fail ruff");
    assert_eq!(fail_ruff.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&fail_ruff.stdout).contains("E999 synthetic ruff lint error"));

    // 5. Failing pytest -> exit 1.
    let fail_pytest = Command::new(&script)
        .arg(&project)
        .env("FAKE_PYTEST_FAIL", "1")
        .output()
        .expect("run py jig fail pytest");
    assert_eq!(fail_pytest.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&fail_pytest.stdout).contains("FAILED test_math.py::test_add"));
}

// ---------------------------------------------------------------------------
// 4. Visual QA Adapter & CLI Integration Tests (Missing Tool, Invalid URL, Pass/Fail)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn visual_qa_adapter_rejects_invalid_urls_and_handles_missing_tool_cleanly() {
    let tmp = TempDir::new().expect("tempdir");
    let out_dir = tmp.path().join("captures");

    // Invalid URLs fail closed with InvalidUrl error.
    for bad in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "http://:8080",
        "",
    ] {
        let opts = VisualQaOptions::new(bad, out_dir.clone());
        let err = run_visual_qa(opts)
            .await
            .expect_err("invalid URL must be rejected");
        assert!(matches!(err, VisualQaError::InvalidUrl(_)));
    }

    // Parent traversal and absolute paths outside run_dir are rejected; paths inside run_dir work.
    let bad_out = resolve_visual_qa_out_dir(tmp.path(), Some("../escape"));
    assert!(matches!(bad_out, Err(VisualQaError::InvalidOutDir(_))));
    let outside_abs = resolve_visual_qa_out_dir(tmp.path(), Some("/etc/visual-qa-escape"));
    assert!(matches!(outside_abs, Err(VisualQaError::InvalidOutDir(_))));
    let inside_rel =
        resolve_visual_qa_out_dir(tmp.path(), Some("captures/round-1")).expect("relative out_dir");
    assert_eq!(inside_rel, tmp.path().join("captures/round-1"));

    // Missing Node binary -> clean MissingTool report (never hangs or panics).
    let mut missing_opts = VisualQaOptions::new("http://127.0.0.1:4173", out_dir.clone());
    missing_opts.node_bin = Some(tmp.path().join("does-not-exist-node"));
    missing_opts.overall_timeout = Duration::from_secs(5);
    let report = run_visual_qa(missing_opts)
        .await
        .expect("missing node must return MissingTool report");
    assert_eq!(report.status, VisualQaStatus::MissingTool);
    assert!(
        !report.failures.is_empty(),
        "missing tool must populate failures"
    );
    assert!(
        report.failures[0].contains("playwright"),
        "missing tool failure should contain actionable install hint: {:?}",
        report.failures
    );
}

#[cfg(unix)]
#[test]
fn cli_visual_qa_enforces_exit_codes_and_json_stdout_separation() {
    let tmp = TempDir::new().expect("tempdir");
    let out_dir = tmp.path().join("cli-captures");

    // 1. Invalid URL -> exit 2, stderr diagnostic, stdout empty.
    let invalid = Command::new(bin_path())
        .args([
            "visual-qa",
            "--url",
            "javascript:alert(1)",
            "--out",
            out_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run cli visual-qa invalid url");
    assert_eq!(invalid.status.code(), Some(2));
    assert!(
        invalid.stdout.is_empty(),
        "invalid URL must not emit non-JSON output to stdout"
    );
    assert!(
        !invalid.stderr.is_empty(),
        "invalid URL must emit diagnostic on stderr"
    );

    // 2. Missing tool -> exit 2, valid JSON on stdout with status = missing_tool.
    let missing = Command::new(bin_path())
        .args([
            "visual-qa",
            "--url",
            "http://127.0.0.1:4173",
            "--out",
            out_dir.to_str().unwrap(),
            "--json",
        ])
        .env(
            "SWARM_RUNNER_VISUAL_QA_NODE",
            tmp.path().join("nonexistent-node"),
        )
        .output()
        .expect("run cli visual-qa missing tool");
    assert_eq!(missing.status.code(), Some(2));
    let missing_report: VisualQaReport =
        serde_json::from_slice(&missing.stdout).expect("stdout must be valid JSON");
    assert_eq!(missing_report.status, VisualQaStatus::MissingTool);
    assert!(
        !missing_report.failures.is_empty(),
        "missing tool report must explain install hint"
    );

    // 3. Deterministic stub node emitting 4 clean PNG captures -> exit 0 + 4 valid Screenshot flags.
    let stub_node = tmp.path().join("stub-node.sh");
    write_executable_script(
        &stub_node,
        r#"#!/bin/sh
cfg="$2"
out_dir=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["out_dir"])' "$cfg")
res_path=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["result_path"])' "$cfg")
python3 - "$cfg" "$out_dir" "$res_path" <<'PY'
import json, os, sys
cfg = json.load(open(sys.argv[1]))
out_dir = sys.argv[2]
res_path = sys.argv[3]
overflow = int(os.environ.get("STUB_OVERFLOW_PX", "0"))
checks = []
for vp in cfg["viewports"]:
    shot = os.path.join(out_dir, f"{vp['name']}.png")
    with open(shot, "wb") as fh:
        fh.write(b"\x89PNG\r\n\x1a\n")
    checks.append({
        "name": vp["name"],
        "width": vp["width"],
        "height": vp["height"],
        "color_scheme": vp["color_scheme"],
        "screenshot_path": shot,
        "console_errors": [],
        "page_errors": [],
        "broken_images": [],
        "horizontal_overflow_px": overflow if vp["name"] == "mobile-dark" else 0,
        "cls": 0.01,
    })
with open(res_path, "w", encoding="utf-8") as fh:
    json.dump(checks, fh)
PY
exit 0
"#,
    );

    let pass = Command::new(bin_path())
        .args([
            "visual-qa",
            "--url",
            "http://127.0.0.1:4173",
            "--out",
            out_dir.to_str().unwrap(),
            "--json",
        ])
        .env("SWARM_RUNNER_VISUAL_QA_NODE", &stub_node)
        .output()
        .expect("run cli visual-qa pass");
    assert_eq!(
        pass.status.code(),
        Some(0),
        "expected exit 0, stderr={}",
        String::from_utf8_lossy(&pass.stderr)
    );
    let pass_report: VisualQaReport =
        serde_json::from_slice(&pass.stdout).expect("valid pass JSON");
    assert_eq!(pass_report.status, VisualQaStatus::Pass);
    assert_eq!(pass_report.checks.len(), 4);
    assert_eq!(pass_report.screenshot_flags.len(), 4);
    let parsed = parse_post_signals(&pass_report.screenshot_flags.join("\n"));
    assert_eq!(parsed.screenshots.len(), 4);
    assert!(
        parsed
            .screenshots
            .iter()
            .all(ScreenshotFlag::is_servable_image)
    );

    // 4. Failing viewport (overflow = 12px on mobile-dark) -> exit 1 + diagnostic failure.
    let fail = Command::new(bin_path())
        .args([
            "visual-qa",
            "--url",
            "http://127.0.0.1:4173",
            "--out",
            out_dir.to_str().unwrap(),
            "--json",
        ])
        .env("SWARM_RUNNER_VISUAL_QA_NODE", &stub_node)
        .env("STUB_OVERFLOW_PX", "12")
        .output()
        .expect("run cli visual-qa fail");
    assert_eq!(fail.status.code(), Some(1));
    let fail_report: VisualQaReport =
        serde_json::from_slice(&fail.stdout).expect("valid fail JSON");
    assert_eq!(fail_report.status, VisualQaStatus::Fail);
    assert!(
        fail_report
            .failures
            .iter()
            .any(|f| f.contains("mobile-dark"))
    );
}

// ---------------------------------------------------------------------------
// 5. Board MCP `run_visual_qa` Schema & Handler Integration Test
// ---------------------------------------------------------------------------

#[tokio::test]
async fn board_mcp_exposes_and_executes_run_visual_qa_tool() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");

    let (broker, coord_token) =
        SwarmBroker::open_with_models_config(repo_dir, run_dir.clone(), ModelsConfig::default())
            .expect("open broker");
    let critic_token = add_visual_critic(&broker);
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mcp port");
    let mcp_addr = mcp_listener.local_addr().expect("mcp addr");
    let mcp_server = tokio::spawn(async move {
        let _ = axum::serve(mcp_listener, app).await;
    });

    // Local clean HTML fixture so the test never hangs or hits external network.
    let page_app = Router::new().route(
        "/",
        get(|| async {
            Html("<!doctype html><html><body style=\"margin:0\"><h1>Visual QA Fixture</h1></body></html>")
        }),
    );
    let page_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixture page");
    let page_addr = page_listener.local_addr().expect("page addr");
    let page_server = tokio::spawn(async move {
        let _ = axum::serve(page_listener, page_app).await;
    });

    let mcp_url = format!("http://{mcp_addr}/mcp");
    let client = reqwest::Client::new();

    // 1. Verify `tools/list` exposes `run_visual_qa` schema with required `url` and optional `out_dir`.
    let list_resp: Value = client
        .post(&mcp_url)
        .bearer_auth(&coord_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list"
        }))
        .send()
        .await
        .expect("tools/list request")
        .json()
        .await
        .expect("tools/list JSON");
    let tools = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    let vqa_tool = tools
        .iter()
        .find(|t| t["name"] == "run_visual_qa")
        .expect("run_visual_qa tool must be registered");
    assert_eq!(vqa_tool["inputSchema"]["required"], json!(["url"]));
    assert!(vqa_tool["inputSchema"]["properties"].get("url").is_some());
    assert!(
        vqa_tool["inputSchema"]["properties"]
            .get("out_dir")
            .is_some()
    );

    // 2. Invalid URL returns MCP tool error (`isError: true`).
    let bad_resp: Value = client
        .post(&mcp_url)
        .bearer_auth(&critic_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run_visual_qa",
                "arguments": { "url": "javascript:alert(1)" }
            }
        }))
        .send()
        .await
        .expect("invalid url call")
        .json()
        .await
        .expect("invalid url json");
    assert_eq!(bad_resp["result"]["isError"], json!(true));

    // 3. Valid URL with omitted `out_dir` defaults inside `<run_dir>/screenshots/...` and returns
    //    structured JSON (`pass` when Playwright+Chromium is installed, or `missing_tool` otherwise).
    let target_url = format!("http://{page_addr}/");
    let ok_resp: Value = client
        .post(&mcp_url)
        .bearer_auth(&critic_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "run_visual_qa",
                "arguments": { "url": target_url }
            }
        }))
        .send()
        .await
        .expect("valid url call")
        .json()
        .await
        .expect("valid url json");
    assert_eq!(ok_resp["result"]["isError"], json!(false));
    let sc = &ok_resp["result"]["structuredContent"];
    let out_dir_str = sc["out_dir"].as_str().expect("out_dir string");
    let expected_prefix = run_dir.join("screenshots");
    assert!(
        Path::new(out_dir_str).starts_with(&expected_prefix),
        "default out_dir '{out_dir_str}' must live inside '{}'",
        expected_prefix.display()
    );
    let status = sc["status"].as_str().expect("status string");
    assert!(
        status == "pass" || status == "missing_tool",
        "unexpected visual-qa status for clean fixture: {sc}"
    );
    if status == "pass" {
        let flags = sc["screenshot_flags"]
            .as_array()
            .expect("screenshot_flags array");
        assert_eq!(flags.len(), 4);
    } else {
        let failures = sc["failures"].as_array().expect("failures array");
        assert!(
            !failures.is_empty(),
            "missing_tool response must include install hint"
        );
    }

    mcp_server.abort();
    page_server.abort();
}

// ---------------------------------------------------------------------------
// 6. Project-Local Playwright Resolution from a Different Process CWD
// ---------------------------------------------------------------------------

fn write_stub_local_playwright_module(project_dir: &Path) {
    let pw_dir = project_dir.join("node_modules/playwright");
    fs::create_dir_all(&pw_dir).expect("mkdir node_modules/playwright");
    fs::write(
        pw_dir.join("index.js"),
        r"
'use strict';
const fs = require('fs');
module.exports = {
  chromium: {
    async launch() {
      return {
        async newContext() {
          return {
            async addInitScript() {},
            async newPage() {
              return {
                setDefaultTimeout() {},
                setDefaultNavigationTimeout() {},
                on() {},
                async goto() {},
                async evaluate() {
                  return { brokenImages: [], horizontalOverflowPx: 0, cls: 0.01 };
                },
                async screenshot({ path }) {
                  fs.writeFileSync(path, Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]));
                },
              };
            },
            async close() {},
          };
        },
        async close() {},
      };
    },
  },
};
",
    )
    .expect("write stub playwright module");
}

#[tokio::test]
async fn visual_qa_resolves_project_local_playwright_from_different_cwd() {
    let node_available = Command::new("node")
        .arg("--version")
        .status()
        .is_ok_and(|s| s.success());
    assert!(node_available, "node must be available in test environment");

    let tmp = TempDir::new().expect("tempdir");
    let project_dir = tmp.path().join("target-web-project");
    let other_cwd = tmp.path().join("unrelated-cwd");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&project_dir).expect("mkdir project_dir");
    fs::create_dir_all(&other_cwd).expect("mkdir other_cwd");
    write_stub_local_playwright_module(&project_dir);

    // 1. Adapter directly with `cwd = Some(project_dir)` while test process cwd is elsewhere.
    let out_dir = tmp.path().join("adapter-out");
    let mut opts = VisualQaOptions::new("http://127.0.0.1:5173", out_dir.clone());
    opts.cwd = Some(project_dir.clone());
    let report = run_visual_qa(opts)
        .await
        .expect("adapter visual-qa resolves project-local playwright");
    assert_eq!(report.status, VisualQaStatus::Pass);
    assert_eq!(report.checks.len(), 4);
    assert_eq!(report.screenshot_flags.len(), 4);
    for check in &report.checks {
        assert!(
            Path::new(&check.screenshot_path).is_file(),
            "screenshot file should exist: {}",
            check.screenshot_path
        );
    }

    // 2. CLI `--project <project_dir>` invoked from `other_cwd` resolves project-local playwright.
    let cli_out = tmp.path().join("cli-project-out");
    let cli = Command::new(bin_path())
        .current_dir(&other_cwd)
        .args([
            "visual-qa",
            "--url",
            "http://127.0.0.1:5173",
            "--out",
            cli_out.to_str().unwrap(),
            "--project",
            project_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .expect("run cli visual-qa with --project");
    assert_eq!(
        cli.status.code(),
        Some(0),
        "expected exit 0 with --project, stderr={}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_report: VisualQaReport =
        serde_json::from_slice(&cli.stdout).expect("valid cli JSON report");
    assert_eq!(cli_report.status, VisualQaStatus::Pass);
    assert_eq!(cli_report.checks.len(), 4);

    // 3. Board MCP `run_visual_qa` passes `broker.repo_root()` as cwd and resolves local playwright.
    let (broker, _) = SwarmBroker::open_with_models_config(
        project_dir.clone(),
        run_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker");
    let critic_token = add_visual_critic(&broker);
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mcp");
    let addr = listener.local_addr().expect("mcp addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let resp: Value = client
        .post(format!("http://{addr}/mcp"))
        .bearer_auth(&critic_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "run_visual_qa",
                "arguments": { "url": "http://127.0.0.1:5173" }
            }
        }))
        .send()
        .await
        .expect("mcp run_visual_qa")
        .json()
        .await
        .expect("mcp json");
    assert_eq!(resp["result"]["isError"], json!(false));
    let sc = &resp["result"]["structuredContent"];
    assert_eq!(sc["status"], json!("pass"));
    assert_eq!(sc["checks"].as_array().map(Vec::len), Some(4));
    assert_eq!(sc["screenshot_flags"].as_array().map(Vec::len), Some(4));

    // Also verify MCP rejects out_dir outside run_dir.
    let escape_resp: Value = client
        .post(format!("http://{addr}/mcp"))
        .bearer_auth(&critic_token)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "run_visual_qa",
                "arguments": {
                    "url": "http://127.0.0.1:5173",
                    "out_dir": "/tmp/outside-run-dir"
                }
            }
        }))
        .send()
        .await
        .expect("mcp escape call")
        .json()
        .await
        .expect("mcp escape json");
    assert_eq!(escape_resp["result"]["isError"], json!(true));

    server.abort();
}
