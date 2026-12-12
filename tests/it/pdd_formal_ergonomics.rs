//! Integration tests covering the 4 formal-smoke ergonomics & PDD supersede fixes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration tests assert adversarial failure and pass paths explicitly"
)]

use std::fs;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use axum::Router;
#[cfg(unix)]
use axum::body::Body;
#[cfg(unix)]
use axum::http::{Request, StatusCode, header};
#[cfg(unix)]
use serde_json::{Value, json};
use tempfile::TempDir;
#[cfg(unix)]
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, BrokerError, SwarmBroker};
#[cfg(unix)]
use swarm_runner::adapters::config::default_hub_home;
#[cfg(unix)]
use swarm_runner::adapters::formal::{
    FormalCheckOptions, FormalError, resolve_formal_toolchain, run_formal_check,
};
#[cfg(unix)]
use swarm_runner::adapters::mcp::build_mcp_router;
#[cfg(unix)]
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::completion::{
    BuilderTip, CompletionGateContext, VerificationLedger, evaluate_completion_gate,
};
use swarm_runner::core::error::CoreError;
use swarm_runner::core::formal::{
    TlcParsedStats, bounded_summary_mermaid_statechart, count_mermaid_arrows,
    format_formal_failure, parse_report_distinct_states,
};
use swarm_runner::core::pdd::PddSpec;
#[cfg(unix)]
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t.local"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_f(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

#[cfg(unix)]
fn write_exec(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    write_f(path, body);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn init_repo(dir: &Path) {
    write_f(&dir.join("README.md"), "# demo\n");
    git(dir, &["init", "-q"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

fn add_worker(b: &SwarmBroker, n: &str, role: RoleId, workspace: WorkspaceMode) {
    let p = AddWorkerParams {
        name: n.into(),
        role,
        brief: format!("Role {n}"),
        model: None,
        workspace,
        channels: vec!["main".into()],
        fork: None,
        owned_paths: Vec::new(),
    };
    b.add_worker(&MemberName::coordinator(), p).unwrap();
}

#[cfg(unix)]
fn tok(b: &SwarmBroker, n: &str) -> String {
    b.list_members_with_tokens()
        .unwrap()
        .into_iter()
        .find(|(m, _)| m.name.as_str() == n)
        .unwrap()
        .1
}

#[cfg(unix)]
async fn mcp(app: &Router, token: &str, tool: &str, args: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[cfg(unix)]
async fn mcp_tools_list(app: &Router, token: &str) -> Vec<Value> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} });
    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 4 << 20)
        .await
        .unwrap();
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    val["result"]["tools"].as_array().unwrap().clone()
}

#[test]
fn formal_failure_formatting_and_bounded_summary_edge_cases() {
    let empty = TlcParsedStats::default();
    let view_err = "The view exports default, which the command does not read. Export only state, step, group, colors and title.";
    let msg = format_formal_failure("statechart", Some(2), &empty, view_err, "", None);
    assert!(msg.starts_with("statechart failed (exit 2; tool ran, not missing binary): "));
    assert!(msg.contains(view_err));

    let sany = swarm_runner::core::formal::parse_tlc_output(
        "*** Errors: 1\nParse Error in module Lock\nError: Parsing or semantic analysis failed.",
    );
    assert_eq!(
        format_formal_failure("TLC", Some(12), &sany, "raw", "tlc", None),
        "TLC failed (exit 12; tool ran, not missing binary): *** Errors: 1"
    );
    assert_eq!(
        format_formal_failure("statechart", None, &empty, " \n", "", None),
        "statechart failed (exit signal; tool ran, not missing binary) with no diagnostic output"
    );
    let long_utf8 = "é".repeat(900);
    let bounded = format_formal_failure("statechart", Some(2), &empty, &long_utf8, "", None);
    assert!(bounded.ends_with("...") && bounded.chars().count() < 900);

    assert_eq!(
        parse_report_distinct_states(
            "TLC reached 753 states, more than the chart budget of 500, so the command wrote no chart.mmd."
        ),
        Some(753)
    );
    assert_eq!(
        parse_report_distinct_states("TLC reached 2,048 distinct states."),
        Some(2_048)
    );
    assert_eq!(parse_report_distinct_states("Nothing here."), None);

    let st = TlcParsedStats {
        states_generated: 2_140,
        distinct_states: 753,
        errors: 0,
        completed_no_error: true,
        ..empty
    };
    let risky = "## Rules that hold\nZero errors or violations and no invalid states.\n";
    let safe = bounded_summary_mermaid_statechart("Lock:Spec", &st, Some(risky));
    assert!(safe.starts_with("---\ntitle: Lock -Spec (TLC summary)\n---\nstateDiagram-v2\n"));
    assert!(safe.contains("753 distinct; 2140 generated"));
    assert!(safe.contains("All checked invariants hold"));
    assert!(!safe.to_ascii_lowercase().contains("error"));
    assert!(!safe.to_ascii_lowercase().contains("violat"));
    assert_eq!(count_mermaid_arrows(&safe), 4);
}

#[cfg(unix)]
#[test]
fn formal_check_surfaces_bad_view_and_handles_over_500_state_budget() {
    let tmp = TempDir::new().unwrap();
    let (repo, run_dir, hub) = (
        tmp.path().join("repo"),
        tmp.path().join("run"),
        crate::with_saved_models(tmp.path().join("hub")),
    );
    init_repo(&repo);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    write_f(
        &repo.join(".swarm/formal/Gate.tla"),
        "---- MODULE Gate ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nSafety == x < 3\n====\n",
    );
    write_f(
        &repo.join(".swarm/formal/Gate.cfg"),
        "INIT Init\nNEXT Next\nINVARIANT Safety\n",
    );
    write_f(
        &repo.join(".swarm/formal/Gate.view.mjs"),
        "export default {};\n",
    );
    write_f(
        &repo.join(".swarm/formal/GateBroken.tla"),
        "---- MODULE GateBroken ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = x + 1\nSafety == x < 3\n====\n",
    );
    write_f(
        &repo.join(".swarm/formal/SKILL.md"),
        &format!("- Sync commit: `{head}`\n"),
    );
    git(&repo, &["add", ".swarm/formal"]);
    git(&repo, &["commit", "-q", "-m", "formal"]);

    // When env overrides are absent, `hub/tools` is picked ahead of PATH.
    if std::env::var_os("JAVA").is_none()
        && std::env::var_os("TLA2TOOLS").is_none()
        && std::env::var_os("STATECHART_BIN").is_none()
    {
        let mock_java = "#!/bin/sh\nspec=\"\"; for a in \"$@\"; do spec=\"$a\"; done\ngrep -q 'x + 1' \"$spec\" && ! grep -q '% 3' \"$spec\" && { echo 'Error: Invariant Safety is violated.'; echo '6 states generated, 4 distinct states found'; exit 12; }\necho 'Model checking completed. No error has been found.'\necho '12 states generated, 5 distinct states found'\n";
        write_exec(&hub.join("tools/jdk/bin/java"), mock_java);
        write_f(&hub.join("tools/tla2tools.jar"), "jar");

        let bad_sc = "#!/bin/sh\necho 'The view exports default, which the command does not read. Export only state, step, group, colors and title.' >&2\nexit 2\n";
        write_exec(&hub.join("tools/statechart"), bad_sc);
        let opts = FormalCheckOptions {
            repo_root: repo.clone(),
            run_dir: run_dir.clone(),
            hub_home: hub.clone(),
            spec_path: ".swarm/formal/Gate.tla".into(),
            cfg_path: ".swarm/formal/Gate.cfg".into(),
            view_path: Some(".swarm/formal/Gate.view.mjs".into()),
            broken_spec_path: Some(".swarm/formal/GateBroken.tla".into()),
            runner: Some("fv-1".into()),
            ..Default::default()
        };
        let err = run_formal_check(opts.clone()).unwrap_err();
        assert!(
            matches!(
                &err,
                FormalError::VerificationFailed(msg)
                    if msg.contains("statechart failed (exit 2; tool ran, not missing binary):")
                        && msg.contains("The view exports default")
                        && !msg.contains("TLC (Some(2)):")
            ),
            "got {err:?}"
        );

        let report_md = "# LeaseLock\n\nTLC reached 753 states, more than the chart budget of 500, so the command wrote no chart.mmd.\n\n## Rules that hold\nTypeOK, SingleActiveHolder, MonotonicFencingToken\n";
        let budget_sc = format!(
            "#!/bin/sh\nout=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = \"--out\" ] && out=\"$2\" && shift 2 || shift; done\nprintf '%s' '{report_md}' > \"$out/report.md\"\nprintf '29416 states generated, 753 distinct states found, 0 states left on queue.\\nModel checking completed. No error has been found.\\n' > \"$out/tlc.out\"\nexit 0\n"
        );
        write_exec(&hub.join("tools/statechart"), &budget_sc);
        let pass = run_formal_check(opts.clone()).unwrap();
        assert!(pass.is_passing());
        assert_eq!(
            (
                pass.distinct_states,
                pass.states_generated,
                pass.arrow_count
            ),
            (753, 29_416, 4)
        );
        assert_eq!(pass.report_md.as_deref(), Some(report_md));
        let chart = pass.chart_mmd.as_deref().unwrap();
        assert!(chart.contains("TypeOK, SingleActiveHolder, MonotonicFencingToken"));
        assert_eq!(
            fs::read_to_string(pass.chart_mmd_path.as_deref().unwrap()).unwrap(),
            chart
        );

        // Render through the real Hub UI verification panel JS to prove inline SVG + Passed pill.
        let board_json = tmp.path().join("board.json");
        fs::write(
            &board_json,
            serde_json::to_string(&json!({ "formal_checks": [pass] })).unwrap(),
        )
        .unwrap();
        let ui = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/hub/js");
        let js = "const fs=require('fs'),vm=require('vm'),el=()=>({classList:{toggle(){},add(){},remove(){},contains(){return false}},addEventListener(){},setAttribute(){},getAttribute(){return 'dark'},dataset:{}});global.window={};global.localStorage={getItem(){return null},setItem(){}};global.document={documentElement:el(),getElementById:el,querySelector:el,querySelectorAll:()=>[],addEventListener(){}};for(const p of process.argv.slice(1,4))vm.runInThisContext(fs.readFileSync(p,'utf8'),{filename:p});process.stdout.write(renderVerificationSection(JSON.parse(fs.readFileSync(process.argv[4],'utf8'))));";
        let out = Command::new("node")
            .args(["-e", js])
            .arg(ui.join("01_state_utils.js"))
            .arg(ui.join("01c_ux_glossary.js"))
            .arg(ui.join("06c_verification_panel.js"))
            .arg(&board_json)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let html = String::from_utf8(out.stdout).unwrap();
        assert!(
            html.contains("<svg") && html.contains(">Passed<") && html.contains("753 distinct"),
            "{html}"
        );

        // Zero-state exit-0 wrapper without chart.mmd still fails clearly (never os error 2).
        let empty_sc = "#!/bin/sh\nout=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = \"--out\" ] && out=\"$2\" && shift 2 || shift; done\nprintf 'empty run\\n' > \"$out/report.md\"\nexit 0\n";
        write_exec(&hub.join("tools/statechart"), empty_sc);
        let zero_err = run_formal_check(opts).unwrap_err();
        assert!(
            matches!(
                &zero_err,
                FormalError::VerificationFailed(m)
                    if m.contains("statechart exited 0 without producing chart.mmd or TLC state counts")
                        && m.contains("empty run")
                        && !m.contains("No such file or directory")
            ),
            "got {zero_err:?}"
        );
    }

    // Real installed statechart smoke verification when host formal toolchain is present.
    let real_tc = resolve_formal_toolchain(&default_hub_home());
    if real_tc.java.is_some() && real_tc.tla2tools.is_some() && real_tc.statechart.is_some() {
        let err = run_formal_check(FormalCheckOptions {
            repo_root: repo,
            run_dir,
            hub_home: default_hub_home(),
            spec_path: ".swarm/formal/Gate.tla".into(),
            cfg_path: ".swarm/formal/Gate.cfg".into(),
            view_path: Some(".swarm/formal/Gate.view.mjs".into()),
            runner: Some("fv-1".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(
            matches!(&err, FormalError::VerificationFailed(m) if m.contains("exports default")),
            "real statechart should diagnose export default cleanly, got {err:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn verify_pack_parses_steps_array_and_packs_document_contracts() {
    let tmp = TempDir::new().unwrap();
    let (repo, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    init_repo(&repo);
    let ctl = "#!/bin/sh\nc=\"$1\"; shift\ne=\"\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --evidence-dir) e=\"$2\"; shift 2;; *) shift;; esac; done\ncase \"$c\" in\nhelp) echo \"up doctor verify down\";;\nup|doctor) exit 0;;\nverify) printf '{\"pack\":\"lease-lock\",\"passed\":true,\"steps\":[{\"name\":\"01_cold_status\",\"exit_code\":0,\"ok\":true},{\"name\":\"02_acquire_alice\",\"exit_code\":0,\"ok\":true}]}\\n' > \"$e/summary.json\";;\ndown) echo '{\"lingeringProcesses\":0}';;\nesac\n";
    write_exec(&repo.join(".swarm/verify/lease-lock/ctl"), ctl);
    git(&repo, &["add", ".swarm/verify/lease-lock/ctl"]);
    git(&repo, &["commit", "-q", "-m", "pack"]);

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .unwrap();
    broker.set_workflow_mode(WorkflowMode::Standard).unwrap();
    broker.set_proof_tier(ProofTier::Formal).unwrap();
    add_worker(&broker, "qa-1", RoleId::Qa, WorkspaceMode::Inherit);
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));

    let res = mcp(
        &app,
        &tok(&broker, "qa-1"),
        "run_verification_pack",
        json!({"pack": "lease-lock"}),
    )
    .await;
    assert_eq!(res["result"]["isError"], false, "{res}");
    let sc = &res["result"]["structuredContent"];
    assert_eq!(sc["passed"], true);
    assert_eq!(sc["features"].as_array().unwrap().len(), 2);
    assert_eq!(sc["features"][0]["id"], "01_cold_status");
    assert_eq!(sc["features"][0]["passed"], true);
    assert!(
        sc["summary"].as_str().unwrap().contains("features=2/2"),
        "{sc}"
    );

    // Verify embedded role/principle packs and MCP descriptors document the exact contracts.
    let loader = PacksLoader::default_from_env_or_cwd();
    let fv = loader.load_role_persona(&repo, RoleId::FormalVerifier);
    let coord = loader.load_role_persona(&repo, RoleId::Coordinator);
    let spec_auth = loader.load_role_persona(&repo, RoleId::SpecAuthor);
    let prove = loader.load_principle(&repo, "prove-it-works").unwrap();
    let lever = loader.load_principle(&repo, "verification-lever").unwrap();
    assert!(
        fv.contains("export default")
            && fv.contains("workspace: \"inherit\"")
            && fv.contains("500")
    );
    assert!(
        coord.contains("role: \"reviewer\"")
            && coord.contains("formal-verifier")
            && coord.contains("Never assign `.swarm/formal/**` to `@builder`")
    );
    assert!(spec_auth.contains("withdraw_spec") && spec_auth.contains("supersedes"));
    assert!(prove.contains("export default") && lever.contains("\"steps\""));

    let tools = mcp_tools_list(&app, &tok(&broker, "qa-1")).await;
    let find_tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    let formal_desc = serde_json::to_string(find_tool("run_formal_check")).unwrap();
    let pack_desc = serde_json::to_string(find_tool("run_verification_pack")).unwrap();
    let pdd_desc = serde_json::to_string(find_tool("pdd")).unwrap();
    assert!(formal_desc.contains("export default") && formal_desc.contains("500-distinct-state"));
    assert!(pack_desc.contains("steps"));
    assert!(pdd_desc.contains("withdraw_spec") && pdd_desc.contains("supersedes"));
}

#[cfg(unix)]
#[tokio::test]
async fn pdd_unlocked_revision_supersedes_withdraw_and_locked_immutability_across_reopen() {
    let tmp = TempDir::new().unwrap();
    let (repo, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    let hub = crate::with_saved_models(tmp.path().join("hub"));
    init_repo(&repo);
    write_f(&repo.join("built.txt"), "ok\n");
    git(&repo, &["add", "built.txt"]);
    git(&repo, &["commit", "-q", "-m", "built"]);

    let (broker, _) = SwarmBroker::open_for_hub(repo.clone(), run_dir.clone(), &hub).unwrap();
    broker.set_workflow_mode(WorkflowMode::Standard).unwrap();
    broker.set_proof_tier(ProofTier::Standard).unwrap();
    for (name, role, ws) in [
        ("spec-author", RoleId::SpecAuthor, WorkspaceMode::Inherit),
        ("reviewer", RoleId::Reviewer, WorkspaceMode::Inherit),
        ("builder-1", RoleId::Builder, WorkspaceMode::Share),
        ("seam-rev", RoleId::Reviewer, WorkspaceMode::Inherit),
    ] {
        add_worker(&broker, name, role, ws);
    }
    let broker = Arc::new(broker);
    let app = build_mcp_router(Arc::clone(&broker));
    let (sa, rev, bld, seam) = (
        tok(&broker, "spec-author"),
        tok(&broker, "reviewer"),
        tok(&broker, "builder-1"),
        tok(&broker, "seam-rev"),
    );

    // 1. Submit unlocked spec, approve it, then revise in place -> clears stale sign_off.
    let sub1 = mcp(
        &app,
        &sa,
        "pdd",
        json!({
            "action": "submit_spec",
            "spec_id": "lease-lock",
            "invariants": ["R1"],
            "test_command": "false"
        }),
    )
    .await;
    assert_eq!(sub1["result"]["isError"], false, "{sub1}");
    assert_eq!(
        mcp(
            &app,
            &rev,
            "pdd",
            json!({"action": "approve_invariants", "spec_id": "lease-lock"})
        )
        .await["result"]["isError"],
        false
    );

    let rev_in_place = mcp(
        &app,
        &sa,
        "pdd",
        json!({
            "action": "submit_spec",
            "spec_id": "lease-lock",
            "invariants": ["R1", "R2"],
            "test_command": "false"
        }),
    )
    .await;
    assert_eq!(rev_in_place["result"]["isError"], false, "{rev_in_place}");
    assert!(rev_in_place["result"]["structuredContent"]["sign_off"].is_null());
    // Cannot lock without fresh re-approval after revision.
    let coord = tok(&broker, "coordinator");
    assert_eq!(
        mcp(
            &app,
            &coord,
            "pdd",
            json!({"action": "lock_spec", "spec_id": "lease-lock"})
        )
        .await["result"]["isError"],
        true
    );

    // 2. Submit lease-lock-v2 superseding unlocked lease-lock -> atomic replacement.
    let sup = mcp(
        &app,
        &sa,
        "pdd",
        json!({
            "action": "submit_spec",
            "spec_id": "lease-lock-v2",
            "invariants": ["R1", "R2", "R3"],
            "test_command": "test -f impl.txt",
            "supersedes": ["lease-lock"]
        }),
    )
    .await;
    assert_eq!(sup["result"]["isError"], false, "{sup}");
    let ids: Vec<String> = broker
        .list_pdd_specs()
        .unwrap()
        .into_iter()
        .map(|s| s.spec_id)
        .collect();
    assert_eq!(ids, vec!["lease-lock-v2".to_owned()]);

    // 3. Submit extra unlocked draft, verify pdd_spec_unlocked blocks, then withdraw it.
    let extra = mcp(
        &app,
        &sa,
        "pdd",
        json!({
            "action": "submit_spec",
            "spec_id": "draft-extra",
            "invariants": ["R0"],
            "test_command": "false"
        }),
    )
    .await;
    assert_eq!(extra["result"]["isError"], false);
    // Builder cannot revise, supersede, or withdraw unlocked specs.
    assert_eq!(
        mcp(
            &app,
            &bld,
            "pdd",
            json!({"action": "withdraw_spec", "spec_id": "draft-extra"})
        )
        .await["result"]["isError"],
        true
    );
    assert_eq!(mcp(&app, &sa, "pdd", json!({"action": "submit_spec", "spec_id": "bad", "test_command": "false", "supersedes": 123})).await["result"]["isError"], true);

    assert_eq!(
        mcp(
            &app,
            &rev,
            "pdd",
            json!({"action": "approve_invariants", "spec_id": "lease-lock-v2"})
        )
        .await["result"]["isError"],
        false
    );
    assert_eq!(
        mcp(
            &app,
            &coord,
            "pdd",
            json!({"action": "lock_spec", "spec_id": "lease-lock-v2"})
        )
        .await["result"]["isError"],
        false
    );
    // Test command passes after implementation (`true`) via in-place? No, locked cannot be revised!
    // Verify locked immutability against author & coordinator across all 3 operations:
    for actor_tok in [&sa, &coord] {
        assert_eq!(
            mcp(
                &app,
                actor_tok,
                "pdd",
                json!({"action": "submit_spec", "spec_id": "lease-lock-v2", "test_command": "true"})
            )
            .await["result"]["isError"],
            true
        );
        assert_eq!(mcp(&app, actor_tok, "pdd", json!({"action": "submit_spec", "spec_id": "lease-lock-v3", "test_command": "false", "supersedes": ["lease-lock-v2"]})).await["result"]["isError"], true);
        assert_eq!(
            mcp(
                &app,
                actor_tok,
                "pdd",
                json!({"action": "withdraw_spec", "spec_id": "lease-lock-v2"})
            )
            .await["result"]["isError"],
            true
        );
    }
    // Failed supersede of locked spec must NOT save lease-lock-v3!
    assert!(
        !broker
            .list_pdd_specs()
            .unwrap()
            .iter()
            .any(|s| s.spec_id == "lease-lock-v3")
    );

    // Cold reopen preserves exact SQLite state (only lease-lock-v2 locked + draft-extra unlocked).
    drop(app);
    drop(broker);
    let (reopened, _) = SwarmBroker::open_for_hub(repo.clone(), run_dir.clone(), &hub).unwrap();
    let specs_after = reopened.list_pdd_specs().unwrap();
    assert_eq!(specs_after.len(), 2);
    assert!(
        specs_after
            .iter()
            .any(|s| s.spec_id == "lease-lock-v2" && s.is_locked())
    );
    assert!(
        specs_after
            .iter()
            .any(|s| s.spec_id == "draft-extra" && !s.is_locked())
    );

    // Verify unlocked draft blocks [done], then withdraw via MCP and close cleanly.
    let reopened = Arc::new(reopened);
    let app2 = build_mcp_router(Arc::clone(&reopened));
    assert!(
        reopened
            .evaluate_completion_gate(None)
            .unwrap()
            .blockers
            .iter()
            .any(|b| b.code == "pdd_spec_unlocked")
    );
    let wd = mcp(
        &app2,
        &sa,
        "pdd",
        json!({"action": "withdraw_spec", "spec_id": "draft-extra"}),
    )
    .await;
    assert_eq!(wd["result"]["isError"], false, "{wd}");
    assert_eq!(reopened.list_pdd_specs().unwrap().len(), 1);

    // Implement impl.txt in builder-1 worktree, sign off & merge, record L1/L3 + Step-4 signoff, and close [done]!
    let wt = reopened
        .member_workspace_path(&MemberName::parse_any("builder-1").unwrap())
        .unwrap();
    write_f(&wt.join("impl.txt"), "done\n");
    git(&wt, &["add", "impl.txt"]);
    git(&wt, &["commit", "-q", "-m", "impl"]);
    assert!(
        reopened
            .record_qa_signoff(
                &MemberName::parse_any("reviewer").unwrap(),
                Some(&MemberName::parse_any("builder-1").unwrap()),
                true,
                "ok",
                "",
                vec![]
            )
            .is_ok()
    );
    let l1 = mcp(
        &app2,
        &seam,
        "pdd",
        json!({
            "action": "record_verification",
            "spec_id": "lease-lock-v2",
            "l1": "pass",
            "l3": "pass"
        }),
    )
    .await;
    assert_eq!(l1["result"]["isError"], false, "{l1}");
    reopened
        .run_checks(
            &MemberName::parse_any("seam-rev").unwrap(),
            None,
            true,
            None,
        )
        .unwrap();
    let sign = mcp(
        &app2,
        &seam,
        "pdd",
        json!({
            "action": "record_signoff",
            "whole_run": true,
            "approved": true,
            "summary": "seam review passed",
            "safety_proofs": [{
                "surface": "pdd_specs",
                "safety_fact": "withdrawing unlocked draft clears pdd_spec_unlocked",
                "proof_step": 4,
                "command": "cargo test --test it pdd_formal_ergonomics",
                "exit_code": 0,
                "observed": "verified"
            }]
        }),
    )
    .await;
    assert_eq!(sign["result"]["isError"], false, "{sign}");
    let done = reopened.post_message_with_gate(
        &MemberName::coordinator(),
        Some("main"),
        "[done] verified",
        None,
    );
    assert!(
        done.is_ok(),
        "expected [done] to pass after withdrawing unlocked draft: {done:?}"
    );
}

#[test]
fn completion_gate_remediation_hints_name_formal_verifier_seam_reviewer_and_withdraw() {
    let unlocked = PddSpec::new(
        "draft-1".to_owned(),
        ProofTier::Formal,
        MemberName::parse_any("spec-author").unwrap(),
        vec!["law".to_owned()],
        vec![],
    );
    let specs = [unlocked];
    let ledger = VerificationLedger::default();
    let builders: [BuilderTip; 0] = [];
    let gate = evaluate_completion_gate(&CompletionGateContext {
        workflow_mode: WorkflowMode::Standard,
        proof_tier: ProofTier::Formal,
        current_head_sha: Some("h1"),
        changed_files_count: 1,
        has_builders: true,
        builders: &builders,
        tickets: &[],
        specs: &specs,
        ledger: &ledger,
        frontend_ui_active: false,
        ui_files_changed: false,
        visual_waiver: None,
        formal_files_changed: false,
        override_reason: None,
        min_mutation_kill_rate: None,
        unreviewed_commits: &[],
        discovered_verification_packs: &[],
        bench_files_changed: false,
        benchmark_opt_in: false,
        discovered_benchmarks: &[],
        council_gate: None,
    });
    let blocker = |code: &str| {
        gate.blockers
            .iter()
            .find(|b| b.code == code)
            .unwrap()
            .detail
            .as_str()
    };
    assert!(
        blocker("pdd_spec_unlocked").contains("withdraw_spec")
            && blocker("pdd_spec_unlocked").contains("supersedes")
    );
    assert!(
        blocker("formal_verification_required").contains("@formal-verifier")
            && blocker("formal_verification_required").contains("export default")
    );
}

#[test]
fn pdd_trims_and_rejects_blank_spec_id() {
    let tmp = TempDir::new().unwrap();
    let (repo, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    let hub = crate::with_saved_models(tmp.path().join("hub"));
    init_repo(&repo);
    let (broker, _) = SwarmBroker::open_for_hub(repo, run_dir, &hub).unwrap();
    broker.set_workflow_mode(WorkflowMode::Standard).unwrap();
    broker.set_proof_tier(ProofTier::Standard).unwrap();
    add_worker(
        &broker,
        "spec-author",
        RoleId::SpecAuthor,
        WorkspaceMode::Inherit,
    );
    let sa = MemberName::parse_any("spec-author").unwrap();

    for blank in ["", "   "] {
        assert!(matches!(
            broker.submit_pdd_spec_with_supersedes(
                &sa,
                blank.to_owned(),
                vec!["R1".to_owned()],
                vec![],
                None,
                Some("false".to_owned()),
                None,
                &[],
            ),
            Err(BrokerError::Core(CoreError::InvalidConfig(_)))
        ));
        assert!(matches!(
            broker.withdraw_pdd_spec(&sa, blank),
            Err(BrokerError::Core(CoreError::InvalidConfig(_)))
        ));
    }

    let first = broker
        .submit_pdd_spec_with_supersedes(
            &sa,
            " draft-a ".to_owned(),
            vec!["R1".to_owned()],
            vec![],
            None,
            Some("false".to_owned()),
            None,
            &[],
        )
        .unwrap();
    assert_eq!(first.spec_id, "draft-a");

    let second = broker
        .submit_pdd_spec_with_supersedes(
            &sa,
            " draft-b ".to_owned(),
            vec!["R1".to_owned()],
            vec![],
            None,
            Some("false".to_owned()),
            None,
            &[" draft-a ".to_owned()],
        )
        .unwrap();
    assert_eq!(second.spec_id, "draft-b");
    let ids: Vec<String> = broker
        .list_pdd_specs()
        .unwrap()
        .into_iter()
        .map(|s| s.spec_id)
        .collect();
    assert_eq!(ids, vec!["draft-b".to_owned()]);

    let withdrawn = broker.withdraw_pdd_spec(&sa, " draft-b ").unwrap();
    assert_eq!(withdrawn.spec_id, "draft-b");
    assert_eq!(broker.list_pdd_specs().unwrap(), Vec::<PddSpec>::new());
}

#[cfg(unix)]
#[test]
fn lock_pdd_spec_rejects_mid_flight_in_place_revision() {
    let tmp = TempDir::new().unwrap();
    let (repo, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    let hub = crate::with_saved_models(tmp.path().join("hub"));
    init_repo(&repo);
    let (broker, _) = SwarmBroker::open_for_hub(repo, run_dir, &hub).unwrap();
    broker.set_workflow_mode(WorkflowMode::Standard).unwrap();
    broker.set_proof_tier(ProofTier::Standard).unwrap();
    add_worker(
        &broker,
        "spec-author",
        RoleId::SpecAuthor,
        WorkspaceMode::Inherit,
    );
    add_worker(
        &broker,
        "reviewer",
        RoleId::Reviewer,
        WorkspaceMode::Inherit,
    );
    let sa = MemberName::parse_any("spec-author").unwrap();
    let rev = MemberName::parse_any("reviewer").unwrap();

    let started = tmp.path().join("started");
    let go = tmp.path().join("go");
    let test_cmd = format!(
        "touch '{}' && while [ ! -f '{}' ]; do sleep 0.05; done && false",
        started.display(),
        go.display()
    );
    broker
        .submit_pdd_spec(
            &sa,
            "race-spec".to_owned(),
            vec!["R1".to_owned()],
            vec![],
            None,
            Some(test_cmd),
            None,
        )
        .unwrap();
    broker
        .approve_invariants_as_member(&rev, "race-spec")
        .unwrap();

    let broker = Arc::new(broker);
    let broker_clone = Arc::clone(&broker);
    let handle = std::thread::spawn(move || {
        broker_clone.lock_pdd_spec(&MemberName::coordinator(), "race-spec", None)
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !started.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(started.exists(), "lock test_command did not start in time");

    broker
        .submit_pdd_spec(
            &sa,
            "race-spec".to_owned(),
            vec!["R1".to_owned()],
            vec![],
            None,
            Some("true".to_owned()),
            None,
        )
        .unwrap();
    broker
        .approve_invariants_as_member(&rev, "race-spec")
        .unwrap();
    fs::write(&go, "1").unwrap();

    let lock_res = handle.join().unwrap();
    assert!(
        matches!(
            &lock_res,
            Err(BrokerError::Core(CoreError::InvalidConfig(msg)))
                if msg.contains("changed while lock checks ran")
        ),
        "expected mid-flight revision rejection, got {lock_res:?}"
    );
    let stored = broker.list_pdd_specs().unwrap();
    assert_eq!(stored.len(), 1);
    assert!(!stored[0].is_locked());
}
