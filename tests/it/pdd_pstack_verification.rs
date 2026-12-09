//! Adversarial Rust & Hub UI integration tests for `PStack` verification layers.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "integration tests assert adversarial failure and pass paths explicitly"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::formal::{FormalCheckOptions, FormalError, run_formal_check};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::completion::{PddVerificationUpdate, is_independent_qa_role};
use swarm_runner::core::formal::FormalCheckRun;
use swarm_runner::core::packs::{PromptInputs, compose_worker_prompt};
use swarm_runner::core::pdd::{LayerStatus, validate_role_separation};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};
use swarm_runner::core::verify_pack::VerificationPackRun;

const BRAIN: &str = "/Users/georgebristowii/.t3/userdata/providers/antigravity/ac0a3dfd6dddb20962cecff6ee5fe65e19d3923be20e52c5ab52ff877f7e4c32/antigravity-acp/brain";

fn git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "user.name=p", "-c", "user.email=p@t.local"])
        .args(args)
        .current_dir(dir);
    let o = cmd.output().unwrap();
    assert!(o.status.success(), "git {args:?}");
    String::from_utf8_lossy(&o.stdout).trim().to_owned()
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
fn open_b(r: &Path, d: &Path) -> SwarmBroker {
    let f = SwarmBroker::open_in_memory_with_models_config;
    f(r.into(), d.into(), ModelsConfig::default()).unwrap().0
}
fn add_res(b: &SwarmBroker, n: &str, role: RoleId, workspace: WorkspaceMode) -> Result<(), String> {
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
    let c = MemberName::coordinator();
    b.add_worker(&c, p).map(|_| ()).map_err(|e| e.to_string())
}
fn tok(b: &SwarmBroker, n: &str) -> String {
    let m = b.list_members_with_tokens().unwrap();
    m.into_iter().find(|(x, _)| x.name.as_str() == n).unwrap().1
}
async fn req_json(app: &Router, req: Request<Body>) -> Value {
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let b = axum::body::to_bytes(resp.into_body(), 4 << 20).await;
    serde_json::from_slice(&b.unwrap()).unwrap()
}
async fn mcp(app: &Router, token: &str, tool: &str, args: Value) -> Value {
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}});
    let req = Request::post("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    req_json(app, req).await
}
async fn mcp_err(app: &Router, token: &str, tool: &str, args: Value) -> bool {
    mcp(app, token, tool, args).await["result"]["isError"] == true
}
fn proof(step: u8, exit: i32) -> Value {
    json!({"surface":"completion-gate","safety_fact":"Unverified [done] fails closed","proof_step":step,"command":"cargo test --test it pdd_pstack_verification","exit_code":exit,"observed":"gate verified exit code"})
}
async fn sign_err(app: &Router, token: &str, summary: &str, proofs: Value) -> bool {
    let a = json!({"action":"record_signoff","whole_run":true,"approved":true,"summary":summary,"safety_proofs":proofs});
    mcp_err(app, token, "pdd", a).await
}
fn has_blocker(b: &SwarmBroker, code: &str) -> bool {
    let g = b.evaluate_completion_gate(None).unwrap();
    !g.passed && g.blockers.iter().any(|x| x.code == code)
}
fn try_done(b: &SwarmBroker) -> Result<bool, String> {
    let r = b.post_message_with_gate(&MemberName::coordinator(), Some("main"), "[done] ok", None);
    r.map(|p| p.signals.is_done()).map_err(|e| e.to_string())
}
fn setup_run(repo: &Path, run: &Path, tier: ProofTier) -> (Arc<SwarmBroker>, Router) {
    let b = open_b(repo, run);
    b.set_workflow_mode(WorkflowMode::Standard).unwrap();
    b.set_proof_tier(tier).unwrap();
    for (n, r, w) in [
        ("spec-auth", RoleId::SpecAuthor, WorkspaceMode::Inherit),
        ("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        ("builder-1", RoleId::Builder, WorkspaceMode::Share),
        ("qa-1", RoleId::Qa, WorkspaceMode::Inherit),
        ("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
    ] {
        add_res(&b, n, r, w).unwrap();
    }
    let nm = |s| MemberName::parse_any(s).unwrap();
    let (sa, rev, bld, qa) = (nm("spec-auth"), nm("rev-1"), nm("builder-1"), nm("qa-1"));
    let (inv, cmd) = (vec!["Law".into()], Some("test -f built.txt".into()));
    assert!(
        b.submit_pdd_spec(&sa, "s1".into(), inv, vec![], Some(tier), cmd, None)
            .is_ok()
    );
    b.approve_invariants_as_member(&rev, "s1").unwrap();
    let coord = MemberName::coordinator();
    b.lock_pdd_spec(&coord, "s1", None).unwrap();
    let wt = b.member_workspace_path(&bld).unwrap();
    fs::write(wt.join("built.txt"), "ok\n").unwrap();
    git(&wt, &["add", "built.txt"]);
    git(&wt, &["commit", "-q", "-m", "impl"]);
    assert!(
        b.record_qa_signoff(&rev, Some(&bld), true, "ok", "", vec![])
            .is_ok()
    );
    assert!(repo.join("built.txt").is_file());
    b.run_checks(&qa, None, true, None).unwrap();
    let mut upd = PddVerificationUpdate::default();
    (upd.l1_invariants, upd.l3_mutation_and_e2e) =
        (Some(LayerStatus::Pass), Some(LayerStatus::Pass));
    b.record_pdd_verification(&qa, "s1", &upd).unwrap();
    let b = Arc::new(b);
    let app = build_mcp_router(Arc::clone(&b));
    (b, app)
}

#[test]
fn craft_playbooks_three_tier_precedence_and_role_filtering() {
    use ProofTier::{Contract, Formal, None as TNone, Stateful};
    use RoleId::{Builder, FormalVerifier, Qa, Scout};
    use WorkflowMode::{QuickFix, Standard};
    assert!(PacksLoader::verify_embedded_packs_available());
    let tmp = TempDir::new().unwrap();
    let (repo, packs) = (tmp.path().join("repo"), tmp.path().join("packs"));
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&packs).unwrap();
    let loader = PacksLoader::new(packs.clone());
    let lp = |n| loader.load_principle(&repo, n);
    assert!(lp("prove-it-works").unwrap().contains("Prove It Works"));
    for bad in ["../prove-it-works", "a/b", "..", "/etc/passwd", ""] {
        assert!(lp(bad).is_none());
    }
    write_f(&packs.join("principles/prove-it-works.md"), "# Tier2\n");
    assert_eq!(lp("prove-it-works").as_deref(), Some("# Tier2\n"));
    let rp = repo.join(".swarm/principles/prove-it-works.md");
    write_f(&rp, "# Tier1\n");
    assert_eq!(lp("prove-it-works").as_deref(), Some("# Tier1\n"));

    let render = |role, mode, tier, over: Option<&[String]>| {
        let p = loader.load_principles_for_role(&repo, role, mode, tier);
        let name = MemberName::parse_any("w-1").unwrap();
        let inp = PromptInputs {
            member_name: &name,
            role,
            proof_tier: tier,
            workflow_mode: mode,
            role_persona: "persona",
            profile_hints: &[],
            principles: over.unwrap_or(&p),
            jig_hints: &[],
            brief: "task",
        };
        compose_worker_prompt(&inp)
    };
    for (r, t, k) in [
        (Builder, Contract, "Build the Lever"),
        (Qa, Stateful, "Verification Lever"),
        (FormalVerifier, Formal, "Blast Radius"),
    ] {
        let out = render(r, Standard, t, None);
        assert!(out.contains("## Craft playbooks") && out.contains("# Tier1") && out.contains(k));
    }
    for (r, m, t) in [
        (Scout, Standard, Formal),
        (Builder, QuickFix, Stateful),
        (Qa, Standard, TNone),
    ] {
        assert_eq!(loader.load_principles_for_role(&repo, r, m, t).len(), 0);
        assert!(!render(r, m, t, None).contains("## Craft playbooks"));
    }
    let forced = ["secret".to_owned()];
    assert!(!render(Scout, Standard, Formal, Some(&forced)).contains("## Craft playbooks"));
}

#[tokio::test]
async fn step4_safety_proof_validation_and_fail_closed_gate() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (b, app) = setup_run(&repo, &tmp.path().join("run"), ProofTier::Contract);
    let qa = tok(&b, "qa-1");
    for bad in [
        proof(0, 0),
        proof(5, 0),
        json!({"surface":" ","safety_fact":"f","proof_step":4,"command":"c","exit_code":0,"observed":"o"}),
        json!({"surface":"s","safety_fact":"","proof_step":4,"command":"c","exit_code":0,"observed":"o"}),
        json!({"surface":"s","safety_fact":"f","proof_step":4,"command":" ","exit_code":0,"observed":"o"}),
        json!({"surface":"s","safety_fact":"f","proof_step":4,"command":"c","exit_code":0,"observed":""}),
    ] {
        assert!(sign_err(&app, &qa, "bad", json!([bad])).await);
    }
    for (lbl, ps) in [
        ("none", json!([])),
        ("e1", json!([proof(4, 1)])),
        ("s3", json!([proof(3, 0)])),
    ] {
        assert!(!sign_err(&app, &qa, lbl, ps).await);
        for tier in [ProofTier::Contract, ProofTier::Stateful] {
            b.set_proof_tier(tier).unwrap();
            assert!(has_blocker(&b, "safety_proof_required"));
            assert!(try_done(&b).unwrap_err().contains("safety_proof_required"));
        }
    }
    b.set_workflow_mode(WorkflowMode::QuickFix).unwrap();
    b.set_proof_tier(ProofTier::Contract).unwrap();
    assert!(b.evaluate_completion_gate(None).unwrap().passed);
    b.set_workflow_mode(WorkflowMode::Standard).unwrap();
    b.set_proof_tier(ProofTier::None).unwrap();
    assert!(b.evaluate_completion_gate(None).unwrap().passed);
    b.set_proof_tier(ProofTier::Stateful).unwrap();
    assert!(!sign_err(&app, &qa, "ok", json!([proof(4, 0)])).await);
    assert_eq!(try_done(&b), Ok(true));
}

#[cfg(unix)]
#[tokio::test]
async fn verification_pack_e2e_unconditional_teardown_and_security() {
    let tmp = TempDir::new().unwrap();
    let tp = |k| tmp.path().join(k);
    let (repo, run_dir, mf, df, cf) = (tp("repo"), tp("run"), tp("m"), tp("d"), tp("c"));
    init_repo(&repo);
    let rc = fs::canonicalize(&repo).unwrap();
    let (rd, md, dd, cd) = (rc.display(), mf.display(), df.display(), cf.display());
    let sh = format!(
        "#!/bin/sh\nset -eu\nc=\"$1\"; shift; s=\"\"; e=\"\"; t=\"\"\n[ \"$c\" = verify ] && {{ t=\"$1\"; shift; }}\nwhile [ $# -gt 0 ]; do case \"$1\" in --state-dir) s=\"$2\"; shift 2;; --evidence-dir) e=\"$2\"; shift 2;; *) shift;; esac; done\nif [ -n \"$s\" ]; then case \"$s\" in \"{rd}\"*) exit 9;; esac; echo \"$c${{t:+ $t}}\" >> \"$s/calls.log\"; fi\nm=\"$(cat \"{md}\" 2>/dev/null || echo ok)\"\ncase \"$c\" in help) echo \"up seed doctor verify down\";; up|seed|doctor) exit 0;;\nverify) [ \"$m\" = fail ] && exit 1; printf '{{\"features\":[{{\"id\":\"auth-flow\",\"passed\":true,\"checks\":3}}]}}\\n' > \"$e/summary.json\";;\ndown) echo down > \"{dd}\"; [ -f \"$s/calls.log\" ] && cp \"$s/calls.log\" \"{cd}\"; [ \"$m\" = leak ] && echo '{{\"lingeringProcesses\":1}}' || echo '{{\"lingeringProcesses\":0}}';;\nesac\n"
    );
    write_exec(&repo.join(".swarm/verify/demo-pack/ctl"), &sh);
    git(&repo, &["add", ".swarm/verify/demo-pack/ctl"]);
    git(&repo, &["commit", "-q", "-m", "pack"]);
    let (broker, app) = setup_run(&repo, &run_dir, ProofTier::Stateful);
    let (qa, bld, sct) = (
        tok(&broker, "qa-1"),
        tok(&broker, "builder-1"),
        tok(&broker, "scout-1"),
    );
    assert!(!sign_err(&app, &qa, "ok", json!([proof(4, 0)])).await);
    let tool = "run_verification_pack";
    for a in [
        json!({"pack": "../evil"}),
        json!({"pack": "a;id"}),
        json!({"pack": "demo-pack", "target": "all;rm -rf /"}),
        json!({"pack": "demo-pack", "target": "../x"}),
    ] {
        assert!(mcp_err(&app, &qa, tool, a).await);
    }
    for tok_bad in [&bld, &sct] {
        assert!(mcp_err(&app, tok_bad, tool, json!({"pack": "demo-pack"})).await);
    }
    let run_p = || async {
        mcp(&app, &qa, tool, json!({"pack": "demo-pack"})).await["result"]["structuredContent"]
            .clone()
    };
    fs::write(&mf, "fail").unwrap();
    assert!(run_p().await["passed"] == false && df.is_file());
    fs::write(&mf, "ok").unwrap();
    fs::write(repo.join("untracked.txt"), "dirty\n").unwrap();
    let dg = run_p().await;
    assert!(dg["git_clean"] == false && dg["passed"] == false);
    assert!(has_blocker(&broker, "verification_pack_required"));
    fs::remove_file(repo.join("untracked.txt")).unwrap();
    fs::write(&mf, "leak").unwrap();
    let lk = run_p().await;
    assert!(lk["leaked_processes"] == 1 && lk["passed"] == false);
    assert!(has_blocker(&broker, "verification_pack_required"));
    fs::write(&mf, "ok").unwrap();
    let sc = run_p().await;
    assert!(sc["passed"] == true && sc["git_clean"] == true && sc["leaked_processes"] == 0);
    assert!(sc["features"][0]["id"] == "auth-flow" && sc["features"][0]["checks"] == 3);
    let log = fs::read_to_string(&cf).unwrap();
    assert_eq!(log, "up\nseed\ndoctor\nverify all\ndown\n");
    let ev = PathBuf::from(sc["evidence_dir"].as_str().unwrap());
    let run_c = fs::canonicalize(&run_dir).unwrap();
    assert!(ev == run_c.join("evidence/demo-pack") && ev.join("summary.json").is_file());
    assert_eq!(try_done(&broker), Ok(true));
}

#[cfg(unix)]
fn prepare_formal_hub(hub: &Path) -> (PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::symlink;
    let t = |p| hub.join("tools").join(p);
    fs::create_dir_all(t("jdk")).unwrap();
    let jdk = format!("{BRAIN}/9903da42-575f-4dc7-86ff-a53eb289e2cd/scratch/tools/jdk/current");
    let jar = format!("{BRAIN}/9903da42-575f-4dc7-86ff-a53eb289e2cd/scratch/tools/tla2tools.jar");
    let sc = format!(
        "{BRAIN}/9daf70b7-5707-4d70-b6b8-97bf0217a646/scratch/pstack/skills/statechart/scripts/statechart"
    );
    if Path::new(&format!("{jdk}/Contents/Home/bin/java")).is_file() && Path::new(&jar).is_file() {
        symlink(&jdk, t("jdk/current")).unwrap();
        symlink(&jar, t("tla2tools.jar")).unwrap();
        let sd = t("statechart");
        if !Path::new(&sc).is_file() || symlink(&sc, &sd).is_err() {
            write_exec(&sd, "#!/bin/sh\nexit 0\n");
        }
        return (
            t("jdk/current/Contents/Home/bin/java"),
            t("tla2tools.jar"),
            sd,
        );
    }
    let (mj, mjar, msc) = (t("jdk/bin/java"), t("tla2tools.jar"), t("mock-statechart"));
    let sh = "#!/bin/sh\nd=\"\"; s=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = dot ] && { d=\"$2\"; shift 2; } || { s=\"$1\"; shift; }; done\ngrep -q BROKEN_SYNTAX \"$s\" && { echo '*** Errors: 1'; echo 'Parse Error'; exit 12; }\ngrep -q 'x + 1' \"$s\" && ! grep -q '% 3' \"$s\" && { echo 'Error: Invariant Safety is violated.'; echo '6 states generated, 4 distinct states found'; exit 12; }\n[ -n \"$d\" ] && printf 'digraph G {\\n 0 [label=\"init\"];\\n 1 [label=\"done\"];\\n 0 -> 1 [label=\"Next\"];\\n}\\n' > \"$d\"\necho 'Model checking completed. No error has been found.'\necho '4 states generated, 3 distinct states found'\n";
    write_exec(&mj, sh);
    fs::write(&mjar, "jar").unwrap();
    write_exec(&msc, "#!/bin/sh\nexit 0\n");
    (mj, mjar, msc)
}

#[cfg(unix)]
#[tokio::test]
async fn formal_verifier_role_doctor_and_tlc_falsification_gate() {
    use RoleId::FormalVerifier as Fv;
    assert!(WorkflowMode::Standard.allowed_roles().contains(&Fv));
    assert!(!WorkflowMode::QuickFix.allowed_roles().contains(&Fv));
    assert!(!WorkflowMode::DesignIteration.allowed_roles().contains(&Fv));
    assert!(is_independent_qa_role(Fv));
    let m = MemberName::parse_any("fv-1").unwrap();
    assert!(validate_role_separation(&m, &[RoleId::Builder], Fv).is_err());
    assert!(validate_role_separation(&m, &[Fv], RoleId::Builder).is_err());

    let tmp = TempDir::new().unwrap();
    let (repo, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    let hub = crate::with_saved_models(tmp.path().join("hub"));
    let (jb, tj, sb) = prepare_formal_hub(&hub);
    init_repo(&repo);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_swarm-runner"));
    cmd.args(["doctor", "--json", "--target"]).arg(&repo);
    cmd.env("SWARM_HUB_HOME", &hub)
        .env("JAVA", &jb)
        .env("TLA2TOOLS", &tj)
        .env("STATECHART_BIN", &sb);
    let doc = cmd.output().unwrap();
    assert!(doc.status.success());
    let dj: Value = serde_json::from_slice(&doc.stdout).unwrap();
    let ts = dj["tools"].as_array().unwrap();
    let ok = |k| ts.iter().any(|t| t["tool"] == k && t["available"] == true);
    assert!(ok("java") && ok("tla2tools") && ok("statechart"));

    let head = git(&repo, &["rev-parse", "HEAD"]);
    let fd = repo.join(".swarm/formal");
    let w = |f, s: &str| write_f(&fd.join(f), s);
    let g_tla = "---- MODULE Gate ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = (x + 1) % 3\nSafety == x < 3\n====\n";
    let b_tla = "---- MODULE GateBroken ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0\nNext == x' = x + 1\nSafety == x < 3\n====\n";
    let s_tla = "---- MODULE GateSyntax ----\nEXTENDS Naturals\nVARIABLE x\nInit == x = 0 === BROKEN_SYNTAX\n====\n";
    let vmjs =
        "export const state = ({ x }) => (x === 0 ? \"init\" : x === 1 ? \"ready\" : \"done\");\n";
    w("Gate.tla", g_tla);
    w("Gate.cfg", "INIT Init\nNEXT Next\nINVARIANT Safety\n");
    w("Gate.view.mjs", vmjs);
    w("GateBroken.tla", b_tla);
    w("GateSyntax.tla", s_tla);
    w("SKILL.md", &format!("# Gate\n- Sync commit: `{head}`\n"));
    git(&repo, &["add", ".swarm/formal"]);
    git(&repo, &["commit", "-q", "-m", "formal"]);

    let (b, app) = setup_run(&repo, &run_dir, ProofTier::Formal);
    add_res(&b, "fv-1", Fv, WorkspaceMode::Inherit).unwrap();
    for mode in [WorkflowMode::QuickFix, WorkflowMode::DesignIteration] {
        let b2 = open_b(&repo, &tmp.path().join(mode.as_str()));
        b2.set_workflow_mode(mode).unwrap();
        assert!(add_res(&b2, "fv", Fv, WorkspaceMode::Inherit).is_err());
    }
    for who in ["builder-1", "scout-1"] {
        assert!(mcp_err(&app, &tok(&b, who), "run_formal_check", json!({})).await);
    }

    let run_f = |spec: &str, broken: Option<&str>| {
        run_formal_check(FormalCheckOptions {
            repo_root: repo.clone(),
            run_dir: run_dir.clone(),
            hub_home: hub.clone(),
            spec_path: spec.into(),
            cfg_path: ".swarm/formal/Gate.cfg".into(),
            view_path: Some(".swarm/formal/Gate.view.mjs".into()),
            broken_spec_path: broken.map(Into::into),
            runner: Some("fv-1".into()),
            ..Default::default()
        })
    };
    let gate = ".swarm/formal/Gate.tla";
    let e1 = run_f("../escape.tla", None);
    assert!(matches!(e1, Err(FormalError::InvalidInput(_))));
    let e2 = run_f(gate, Some(".swarm/formal/GateSyntax.tla"));
    assert!(matches!(e2, Err(FormalError::FalsificationFailed(_))));
    let run = run_f(gate, Some(".swarm/formal/GateBroken.tla")).unwrap();
    assert!(run.errors == 0 && run.distinct_states > 0 && run.falsified);
    assert!(run.falsification_detail.is_some() && run.sync_commit_sha.as_deref() == Some(&head));
    let inline = run_formal_check(FormalCheckOptions {
        repo_root: repo.clone(),
        run_dir: run_dir.clone(),
        hub_home: hub.clone(),
        spec_path: gate.into(),
        cfg_path: ".swarm/formal/Gate.cfg".into(),
        broken_spec_content: Some(b_tla.replace("MODULE GateBroken", "MODULE Gate")),
        runner: Some("fv-1".into()),
        ..Default::default()
    })
    .unwrap();
    assert!(inline.errors == 0 && inline.falsified);
    let froot = fs::canonicalize(&run_dir).unwrap().join("formal");
    for path_opt in [&run.chart_mmd_path, &run.report_path] {
        let art = PathBuf::from(path_opt.as_deref().unwrap());
        assert!(art.is_file() && art.starts_with(&froot));
    }
    assert!(!sign_err(&app, &tok(&b, "qa-1"), "ok", json!([proof(4, 0)])).await);
    assert!(has_blocker(&b, "formal_verification_required"));
    b.record_formal_check_run(run).unwrap();
    assert_eq!(try_done(&b), Ok(true));
}

#[tokio::test]
async fn board_snapshot_and_hub_ui_verification_panel_rendering() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (b, app) = setup_run(&repo, &tmp.path().join("run"), ProofTier::Formal);
    assert!(!sign_err(&app, &tok(&b, "qa-1"), "ok", json!([proof(4, 0)])).await);
    b.record_verification_pack_run(serde_json::from_str::<VerificationPackRun>(r#"{"pack_name":"demo-pack","target":"all","head_sha":"abc12345","passed":true,"doctor_passed":true,"teardown_clean":true,"git_clean":true,"leaked_processes":0,"evidence_dir":"/tmp/ev","summary":"ok","recorded_at_utc":"2026-12-09T00:00:00Z","features":[{"id":"auth-flow","passed":true,"checks":4,"detail":"green"}]}"#).unwrap()).unwrap();
    b.record_formal_check_run(serde_json::from_str::<FormalCheckRun>(r#"{"spec_path":".swarm/formal/Gate.tla","cfg_path":".swarm/formal/Gate.cfg","sync_commit_sha":"deadbeef","head_sha":"deadbeef","distinct_states":3,"states_generated":4,"arrow_count":3,"errors":0,"falsified":true,"falsification_detail":"Error: Invariant Safety is violated.","chart_mmd_path":"/tmp/c.mmd","report_path":"/tmp/r.md","chart_mmd":"stateDiagram-v2\n    state \"ReadyState\" as s0\n    state \"DoneState\" as s1\n    s0 --> s1 : Advance\n","recorded_at_utc":"2026-12-09T00:00:00Z"}"#).unwrap()).unwrap();

    let board = req_json(&app, Request::get("/board").body(Body::empty()).unwrap()).await;
    let fc = &board["formal_checks"][0];
    let pf = &board["verification_packs"][0]["features"][0]["id"];
    let fd = &fc["falsification_detail"];
    assert_eq!(board["safety_proofs"][0]["surface"], "completion-gate");
    assert_eq!(pf, "auth-flow");
    assert!(fc["falsified"] == true && fc["chart_mmd"].as_str().unwrap().contains("ReadyState"));
    assert_eq!(fd, "Error: Invariant Safety is violated.");

    let bf = tmp.path().join("board.json");
    fs::write(&bf, serde_json::to_string(&board).unwrap()).unwrap();
    let ui = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("ui/hub/js");
    let js = "const fs=require('fs'),vm=require('vm'),el=()=>({classList:{toggle(){},add(){},remove(){},contains(){return false}},addEventListener(){},setAttribute(){},getAttribute(){return 'dark'},dataset:{}});global.window={};global.localStorage={getItem(){return null},setItem(){}};global.document={documentElement:el(),getElementById:el,querySelector:el,querySelectorAll:()=>[],addEventListener(){}};for(const p of process.argv.slice(1,4))vm.runInThisContext(fs.readFileSync(p,'utf8'),{filename:p});process.stdout.write(renderVerificationSection(JSON.parse(fs.readFileSync(process.argv[4],'utf8'))));";
    let mut cmd = Command::new("node");
    cmd.args(["-e", js]);
    for f in "01_state_utils.js|01c_ux_glossary.js|06c_verification_panel.js".split('|') {
        cmd.arg(ui.join(f));
    }
    let out = cmd.arg(&bf).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let html = String::from_utf8(out.stdout).unwrap();
    let needles = "<svg|ReadyState|DoneState|Falsified|Error: Invariant Safety is violated.|completion-gate|exit 0|cargo test --test it pdd_pstack_verification|auth-flow|4 checks";
    assert!(needles.split('|').all(|s| html.contains(s)), "{html}");
    let low = html.to_ascii_lowercase();
    assert!("http://|https://|cdn.".split('|').all(|s| !low.contains(s)));
}
