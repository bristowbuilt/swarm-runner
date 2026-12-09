//! PDD Layer 1 proof suite for T3 (#13/#14 review fixes, `Stateful`): Honest "Can't start" Copy,
//! Bounded Preflight Drain, Single-Path Spawn Pause & Clean Resume.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite uses expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::{fs, process::Command, time::Duration};

use proptest::{prelude::*, test_runner::RngSeed};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::watch;

use swarm_runner::adapters::{
    broker::{BrokerEvent, SwarmBroker},
    drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest},
    hub::{AdvisorStore, SwarmHub},
    hub_web::HUB_HTML,
    provider::ProviderError,
    providers::{
        SpawnPreflightOutcome, evaluate_provider_preflight, run_spawn_preflight,
        spawn_preflight_fix_hint,
    },
    supervisor::{AttachedRunOptions, SwarmSupervisor},
};
use swarm_runner::core::{
    board::{
        DEFAULT_SPAWN_FAILURE_PAUSE_THRESHOLD, SpawnFailureAction, SpawnFailureSnapshot,
        SpawnFailureTracker, classify_spawn_failure_threshold,
    },
    escalation::EscalationStatus,
    providers::{ModelsConfig, ProviderId},
    types::{MemberName, ProofTier, Seq},
};

const SEED: RngSeed = RngSeed::Fixed(0x5433_1314_2026_0002);
const FAKE_PATH: &str = "/fake/npm/claude.cmd";
const LONG_PATH: &str = r"C:\Users\developer-workstation\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli\claude.cmd";
const FAKE_ERR: &str = "batch file arguments are invalid";
const NODE_HARNESS: &str = r#"
const fs=require('fs'),vm=require('vm'),src=fs.readFileSync(process.argv[2],'utf8'),detail=process.argv[3],els=new Map();
const mk=id=>({id,innerHTML:'',value:'',disabled:false,style:{},dataset:{},classList:{add(){},remove(){},toggle(){},contains:()=>false},addEventListener(){},setAttribute(){},removeAttribute(){},querySelector:()=>null,querySelectorAll:()=>[],contains:()=>false,focus(){}});
const doc={documentElement:mk('html'),activeElement:null,visibilityState:'visible',getElementById:id=>{if(!els.has(id))els.set(id,mk(id));return els.get(id);},querySelector:()=>null,querySelectorAll:()=>[],addEventListener(){}};
const o={document:doc,localStorage:{getItem:()=>null,setItem(){},removeItem(){}},location:{protocol:'http:',host:'127.0.0.1:0',hash:'',reload(){}},navigator:{clipboard:{writeText:async()=>{}}},WebSocket:class{constructor(){this.readyState=0;}close(){}},fetch:async()=>({ok:false,status:503,text:async()=>'',json:async()=>({})}),setTimeout:()=>0,clearTimeout(){},setInterval:()=>0,clearInterval(){},requestAnimationFrame:f=>f(),console,URL,URLSearchParams,Map,Set,Array,Object,String,Number,Boolean,RegExp,JSON,Math,Date,Promise,Error,encodeURIComponent,decodeURIComponent};
o.window=o;o.window.addEventListener=()=>{};o.globalThis=o;const ctx=vm.createContext(o);
vm.runInContext(src+`;globalThis.__run=d=>{providerCatalog={any_ready:false,providers:[{id:'claude',label:'Claude Code',installed:true,ready:false,detail:d,models:[{id:'opus',label:'Opus',driver:'claude'}]}]};modelsSettings={source:'global'};routingDraft={defaults:{provider:'claude',driver:'claude',model:'opus',command:[],fallbacks:[]},roles:{},tools:{},failover:{chain:[]}};renderToolsTab();renderRolesTab();const dec=h=>String(h||'').replace(/<\\/?div[^>]*>/gi,'\\n').replace(/<[^>]+>/g,'').replace(/&#39;/g,"'").replace(/&quot;/g,'"').replace(/&lt;/g,'<').replace(/&gt;/g,'>').replace(/&amp;/g,'&');return{tools:dec(document.getElementById('spane-tools').innerHTML),roles:dec(document.getElementById('spane-roles').innerHTML),banner:dec(spawnPreflightBannerHtml(providerCatalog.providers))};};`,ctx);
process.stdout.write(JSON.stringify(ctx.__run(detail)));
"#;

fn init_git_repo(dir: &Path) {
    let git = |a: &[&str]| {
        let st = Command::new("git").args(a).current_dir(dir).status();
        assert!(st.expect("git").success());
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "pdd-t3@local"]);
    git(&["config", "user.name", "PDD T3"]);
    fs::write(dir.join("README.md"), "# T3\n").expect("readme");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "init"]);
}

struct MockExec(AtomicUsize, AtomicBool, String);

impl MockExec {
    fn failing(path: &str) -> Self {
        Self(AtomicUsize::new(0), AtomicBool::new(true), path.to_owned())
    }
    fn attempts(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl TurnExecutor for MockExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        if req.member.as_str() != "advisor" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        if !self.1.load(Ordering::SeqCst) {
            let ok = TurnOutcome {
                session_id: None,
                final_text: String::new(),
                quota_exhausted: false,
            };
            return Box::pin(async move { Ok(ok) });
        }
        let member = req.member.to_string();
        let reason = format!("failed to spawn claude (resolved: {}): {FAKE_ERR}", self.2);
        Box::pin(async move { Err(ProviderError::SpawnFailed { member, reason }) })
    }
}

fn extract_inline_scripts(html: &str) -> String {
    let (mut out, mut rest) = (String::new(), html);
    while let Some(s) = rest.find("<script") {
        let Some(gt) = rest[s..].find('>') else {
            break;
        };
        let body = &rest[s + gt + 1..];
        let Some(e) = body.find("</script>") else {
            break;
        };
        out.push_str(&body[..e]);
        out.push('\n');
        rest = &body[e + 9..];
    }
    out
}

fn run_claude_pf(path: &Path) -> SpawnPreflightOutcome {
    run_spawn_preflight(ProviderId::Claude, path, &BTreeMap::new())
}

fn eval_claude(pf: &SpawnPreflightOutcome) -> (bool, String) {
    evaluate_provider_preflight(ProviderId::Claude, true, pf, "ok", "auth")
}

fn no_jargon(s: &str) -> bool {
    let lo = s.to_ascii_lowercase();
    !lo.contains("spawn preflight failed") && !lo.contains("pre-launch spawn check failed")
}

proptest! {
    #![proptest_config(ProptestConfig { rng_seed: SEED, cases: 96, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn inv_c1_classify_threshold_monotonic_and_zero_retryable(a in 0u32..64, b in 0u32..64, th in 0u32..16) {
        prop_assert_eq!(DEFAULT_SPAWN_FAILURE_PAUSE_THRESHOLD, 3);
        prop_assert_eq!(classify_spawn_failure_threshold(0, th), SpawnFailureAction::Retryable);
        let (eff, lo, hi) = (th.max(1), a.min(b), a.max(b));
        let lo_act = classify_spawn_failure_threshold(lo, th);
        let want = if lo < eff { SpawnFailureAction::Retryable } else { SpawnFailureAction::PauseAndEscalate };
        prop_assert_eq!(lo_act, want);
        if lo_act == SpawnFailureAction::PauseAndEscalate {
            prop_assert_eq!(classify_spawn_failure_threshold(hi, th), SpawnFailureAction::PauseAndEscalate);
        }
    }

    #[test]
    fn inv_c1_tracker_resets_on_success_and_claims_once(events in proptest::collection::vec((any::<bool>(), 0usize..3), 1..40)) {
        let members = [MemberName::coordinator(), MemberName::parse_any("builder-1").expect("b1"), MemberName::parse_any("reviewer-1").expect("r1")];
        let mut t = SpawnFailureTracker::with_default_threshold();
        let (mut g, mut per_map) = (0u32, BTreeMap::<MemberName, u32>::new());
        for (is_fail, idx) in events {
            let m = members[idx].clone();
            if is_fail {
                g = g.saturating_add(1);
                let per = per_map.entry(m.clone()).or_insert(0);
                *per = per.saturating_add(1);
                let eff = (*per).max(g);
                let want = if eff < 3 { SpawnFailureAction::Retryable } else { SpawnFailureAction::PauseAndEscalate };
                prop_assert_eq!(t.record_spawn_failure(m.clone(), FAKE_PATH, FAKE_ERR), want);
                prop_assert_eq!(t.consecutive_spawn_failures, g);
                prop_assert_eq!(t.per_member_failures.get(&m).copied().unwrap_or(0), *per);
                if want == SpawnFailureAction::PauseAndEscalate {
                    prop_assert!(t.is_blocked());
                    let first = t.claim_escalation_once();
                    prop_assert!(t.claim_escalation_once().is_none());
                    if let Some(s) = first { prop_assert_eq!(s.failures, eff); }
                }
            } else {
                g = 0;
                per_map.remove(&m);
                t.record_success(&m);
                prop_assert_eq!((t.consecutive_spawn_failures, t.per_member_failures.get(&m).copied().unwrap_or(0)), (0, 0));
            }
        }
    }

    #[test]
    fn inv_c2_evaluate_provider_preflight_uses_exact_cant_start_doctor_format(
        pidx in 0usize..6, auth in any::<bool>(), ok in any::<bool>(),
        leaf in "[a-z0-9_-]{3,16}", err in "[a-zA-Z0-9][a-zA-Z0-9 :_-]{4,30}[a-zA-Z0-9]",
    ) {
        let (p, path, hint) = (ProviderId::ALL[pidx], PathBuf::from(format!("/opt/tools/{leaf}")), "Reinstall CLI or update PATH in Settings.");
        let pf = if ok { SpawnPreflightOutcome::Ready { resolved_path: path.clone() } } else {
            SpawnPreflightOutcome::Failed { resolved_path: path.clone(), error: err.clone(), fix_hint: hint.to_owned() }
        };
        let (ready, detail) = evaluate_provider_preflight(p, auth, &pf, "ready", "sign in");
        prop_assert_eq!(ready, auth && ok);
        if !ok {
            let want = format!("can't start {} ({}): {} — Fix: {hint}", p.as_str(), path.display(), err.trim());
            prop_assert_eq!(&detail, &want);
            prop_assert!(no_jargon(&detail));
        }
    }
}

#[test]
fn inv_c1_c2_mixed_worker_pause_and_missing_binary_preflight() {
    let (coord, b) = (
        MemberName::coordinator(),
        MemberName::parse_any("builder-1").expect("b1"),
    );
    let mut t = SpawnFailureTracker::with_default_threshold();
    for _ in 0..2 {
        let act = t.record_spawn_failure(b.clone(), r"C:\npm\claude.cmd", "os error 206");
        assert_eq!(act, SpawnFailureAction::Retryable);
    }
    t.record_success(&coord);
    assert_eq!(t.per_member_failures.get(&b).copied().unwrap_or(0), 2);
    let act3 = t.record_spawn_failure(b.clone(), r"C:\npm\claude.cmd", "os error 206");
    assert_eq!(act3, SpawnFailureAction::PauseAndEscalate);
    let claimed = t.claim_escalation_once().expect("claim");
    assert_eq!((claimed.member, claimed.failures), (b, 3));
    assert!(t.claim_escalation_once().is_none());

    let p = Path::new(r"C:\Users\me\AppData\Roaming\npm\claude.cmd");
    for e in [
        FAKE_ERR,
        "os error 206",
        "os error 193",
        "os error 2",
        "os error 13",
    ] {
        let h = spawn_preflight_fix_hint(ProviderId::Claude, p, e);
        assert_ne!(h.trim(), "");
    }
    let tmp = TempDir::new().expect("tempdir");
    let out = run_claude_pf(&tmp.path().join("definitely-missing-claude-binary"));
    let SpawnPreflightOutcome::Failed {
        resolved_path,
        error,
        fix_hint,
    } = &out
    else {
        panic!("missing binary must fail preflight");
    };
    let rp = resolved_path.to_string_lossy();
    assert!(rp.contains("definitely-missing-claude-binary") && !error.trim().is_empty());
    assert_ne!(fix_hint.trim(), "");
    let (ready, d) = eval_claude(&out);
    let ok = !ready && d.starts_with("can't start claude (") && d.contains(" — Fix: ");
    assert!(ok && no_jargon(&d), "{d}");
}

#[test]
fn inv_c2_hub_ui_renders_exact_cant_start_copy_without_preflight_jargon() {
    let hint = spawn_preflight_fix_hint(ProviderId::Claude, Path::new(FAKE_PATH), FAKE_ERR);
    let pf = SpawnPreflightOutcome::Failed {
        resolved_path: PathBuf::from(FAKE_PATH),
        error: FAKE_ERR.to_owned(),
        fix_hint: hint.clone(),
    };
    let (ready, detail) = eval_claude(&pf);
    assert!(!ready);

    let tmp = TempDir::new().expect("tempdir");
    let (js, runner) = (tmp.path().join("hub.js"), tmp.path().join("render.js"));
    fs::write(&js, extract_inline_scripts(HUB_HTML)).expect("hub.js");
    fs::write(&runner, NODE_HARNESS).expect("render.js");
    let args = [runner.as_os_str(), js.as_os_str(), detail.as_ref()];
    let out = Command::new("node").args(args).output().expect("node");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let v: Value = serde_json::from_slice(&out.stdout).expect("json");
    let tools = v["tools"].as_str().expect("tools");
    let roles = v["roles"].as_str().expect("roles");
    let banner = v["banner"].as_str().expect("banner");

    let box_head = format!("Can't start this tool · {FAKE_PATH}");
    let fix_line = format!("Suggested fix: {hint}");
    let want_banner = "Some tools can't start. Runs that use them will pause until they can:";
    let tools_ok = tools.contains("Can't start this tool") && tools.contains(&box_head);
    assert!(
        tools_ok && tools.contains(FAKE_ERR) && tools.contains(&fix_line),
        "{tools}"
    );
    assert!(banner.contains(want_banner), "{banner}");
    assert!(roles.contains("(can't start)"), "{roles}");
    for (k, txt) in [("tools", tools), ("roles", roles), ("banner", banner)] {
        assert!(no_jargon(txt), "{k} has preflight jargon:\n{txt}");
    }
}

#[cfg(unix)]
#[test]
fn inv_c2_c3_unix_preflight_exec_check_and_bounded_stderr_drain() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().expect("tempdir");
    let chmod = |p: &Path, m: u32| {
        fs::set_permissions(p, fs::Permissions::from_mode(m)).expect("chmod");
    };
    let (non_exec, runnable) = (tmp.path().join("non-exec"), tmp.path().join("runnable"));
    fs::write(&non_exec, "#!/bin/sh\necho ok\n").expect("w");
    chmod(&non_exec, 0o644);
    assert!(!run_claude_pf(&non_exec).is_ready());
    fs::write(&runnable, "#!/bin/sh\necho \"claude 1.0.0\"\nexit 0\n").expect("w");
    chmod(&runnable, 0o755);
    assert!(run_claude_pf(&runnable).is_ready());

    let (pidfile, leaky) = (tmp.path().join("sleeper.pid"), tmp.path().join("leaky"));
    let pid_p = pidfile.display();
    let sh = format!(
        "#!/bin/sh\necho boom >&2\nsleep 10 </dev/null >/dev/null &\necho $! > \"{pid_p}\"\nexit 1\n"
    );
    fs::write(&leaky, sh).expect("w");
    chmod(&leaky, 0o755);
    let t0 = std::time::Instant::now();
    let out = run_claude_pf(&leaky);
    let elapsed = t0.elapsed();
    if let Ok(raw) = fs::read_to_string(&pidfile)
        && let Ok(pid) = raw.trim().parse::<u32>()
    {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
    assert!(
        !out.is_ready() && elapsed < Duration::from_secs(5),
        "hung ({elapsed:?})"
    );
}

#[cfg(windows)]
#[test]
fn inv_c2_windows_preflight_reports_failed_shim_and_missing_exe() {
    let tmp = TempDir::new().expect("tempdir");
    let miss = run_claude_pf(&tmp.path().join("missing-claude.exe"));
    let (r1, d1) = eval_claude(&miss);
    let ok1 = !miss.is_ready() && !r1 && d1.starts_with("can't start claude (");
    assert!(ok1 && d1.contains("missing-claude.exe"), "{d1}");
    let shim = tmp.path().join("broken-claude.cmd");
    let body = "@ECHO off\r\n\"%dp0%\\node_modules\\missing\\claude.exe\" %*\r\n";
    fs::write(&shim, body).expect("shim");
    let out = run_claude_pf(&shim);
    let SpawnPreflightOutcome::Failed {
        resolved_path,
        error,
        fix_hint,
    } = &out
    else {
        panic!("must fail");
    };
    let nonempty = !resolved_path.as_os_str().is_empty() && !error.trim().is_empty();
    assert!(nonempty && !fix_hint.trim().is_empty());
    let (r2, d2) = eval_claude(&out);
    let has_name = d2.contains("broken-claude.cmd") || d2.contains("claude.exe");
    assert!(
        !r2 && d2.starts_with("can't start claude (") && has_name,
        "{d2}"
    );
}

#[tokio::test]
async fn inv_c4_supervisor_posts_plain_spawn_blocked_note_without_broker_escalation() {
    let tmp = TempDir::new().expect("tempdir");
    let (repo_dir, run_dir) = (tmp.path().join("repo"), tmp.path().join("run"));
    fs::create_dir_all(&repo_dir).expect("mkdir");
    init_git_repo(&repo_dir);
    let cfg = ModelsConfig::default();
    let (broker, tok) = SwarmBroker::open_with_models_config(repo_dir, run_dir, cfg).expect("b");
    let broker = Arc::new(broker);
    let mut rx_ev = broker.subscribe_events();
    let exec = Arc::new(MockExec::failing(FAKE_PATH));
    let (_tx, rx) = watch::channel(false);
    let opts = AttachedRunOptions {
        goal: "Test 3-strike spawn guard".to_owned(),
        mcp_url: "http://127.0.0.1:0/mcp".to_owned(),
        board_url: "http://127.0.0.1:0/board".to_owned(),
        coord_token: tok,
        driver_override: Some("claude".to_owned()),
        model_override: Some("opus".to_owned()),
        watchdog_interval: Duration::from_secs(60),
        resume: false,
    };
    let sup = SwarmSupervisor::new(Arc::clone(&exec));
    let fut = sup.run_attached(Arc::clone(&broker), opts, rx);
    let summary = tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .expect("pause");
    let paused = summary.spawn_paused.expect("spawn_paused");
    assert!(!summary.completed && exec.attempts() == 3 && paused.failures == 3);
    assert!(paused.program_path.contains(FAKE_PATH) && paused.error.contains(FAKE_ERR));

    let mut escs = Vec::new();
    while let Ok(ev) = rx_ev.try_recv() {
        if let BrokerEvent::EscalationRequested(req) = ev {
            escs.push(req);
        }
    }
    assert!(escs.is_empty(), "no broker.request_escalation: {escs:?}");

    let coord = MemberName::coordinator();
    let posts = broker.read_board(&coord, Seq::ZERO, Some("*"), 200);
    let posts = posts.expect("board");
    let plain = posts.iter().any(|p| {
        p.text.contains("[spawn-blocked]")
            && p.text.contains(FAKE_PATH)
            && p.text.contains(FAKE_ERR)
            && !p.text.contains("[escalation:")
    });
    assert!(plain, "need plain [spawn-blocked] note: {posts:?}");
}

#[tokio::test]
async fn inv_c4_hub_pause_hint_subtitle_and_resume_clears_escalation() {
    let tmp = TempDir::new().expect("tempdir");
    let (hub_home, repo_dir) = (tmp.path().join("hub-home"), tmp.path().join("repo"));
    fs::create_dir_all(&repo_dir).expect("mkdir");
    fs::create_dir_all(&hub_home).expect("mkdir");
    let toml = "[defaults]\ndriver = \"claude\"\nprovider = \"claude\"\nmodel = \"opus\"\n";
    fs::write(hub_home.join("models.toml"), toml).expect("toml");
    init_git_repo(&repo_dir);

    let exec = Arc::new(MockExec::failing(LONG_PATH));
    let hub = Arc::new(SwarmHub::open(hub_home, Arc::clone(&exec)).expect("hub"));
    let reg = hub.register_repo(&repo_dir).expect("reg");
    let tier = ProofTier::Stateful;
    let brief = hub
        .create_brief_proposal(&reg.id, "Guard", "Verify", &[], tier)
        .expect("brief");
    let rec = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch");

    let store = AdvisorStore::open(&repo_dir).expect("store");
    let run_escs_of = || -> Vec<_> {
        let all = store.list_escalations().expect("escs");
        all.into_iter().filter(|e| e.run_id == rec.run_id).collect()
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (mut status, mut escs) = (String::new(), Vec::new());
    while tokio::time::Instant::now() < deadline {
        if let Ok(rs) = store.list_run_records()
            && let Some(r) = rs.into_iter().find(|r| r.run_id == rec.run_id)
        {
            status = r.status;
        }
        escs = run_escs_of();
        let awaiting = escs
            .iter()
            .any(|e| e.status == EscalationStatus::AwaitingUser);
        if status == "paused" && awaiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert_eq!(
        (status.as_str(), exec.attempts(), escs.len()),
        ("paused", 3, 1)
    );
    let body = escs[0].user_summary.as_deref().unwrap_or("");
    let ok_hint = body.contains(LONG_PATH) && body.contains(FAKE_ERR);
    assert!(
        ok_hint && body.contains("multi-line arguments"),
        "missing fix hint:\n{body}"
    );

    let cards = hub.list_board_cards().expect("cards");
    let rid = Some(rec.run_id.as_str());
    let card = cards
        .iter()
        .find(|c| c.run_id.as_deref() == rid && c.badge == "Paused");
    let sub = &card.expect("paused card").subtitle;
    let clean =
        !sub.trim().is_empty() && !sub.contains("[spawn-blocked]") && sub.contains(LONG_PATH);
    assert!(
        clean && !sub.ends_with('…') && !sub.ends_with("..."),
        "subtitle must include full resolved path without truncation: {sub:?}"
    );

    // The owner reads the run's chat summary: plain pause wording, not the board machine text.
    let summary_msg = store
        .list_messages(200)
        .expect("messages")
        .into_iter()
        .find(|m| m.card_type.as_deref() == Some("run_summary") && m.card_id.as_deref() == rid)
        .expect("paused run posts a run_summary chat message");
    assert!(
        summary_msg.content.starts_with("Paused — can't start ")
            && !summary_msg.content.contains("[spawn-blocked]"),
        "paused chat summary must be plain: {:?}",
        summary_msg.content
    );

    let snap = SpawnFailureSnapshot {
        member: MemberName::coordinator(),
        program_path: LONG_PATH.to_owned(),
        error: FAKE_ERR.to_owned(),
        failures: 3,
    };
    let dedup = hub.ensure_spawn_blocked_escalation(&reg.id, &rec.run_id, &snap);
    let dedup = dedup.expect("dedup");
    assert_eq!(
        (dedup.id, dedup.status),
        (escs[0].id.clone(), EscalationStatus::AwaitingUser)
    );

    exec.1.store(false, Ordering::SeqCst);
    hub.resume_run(&reg.id, &rec.run_id).expect("resume");
    let is_open = |st: EscalationStatus| {
        st == EscalationStatus::AwaitingUser || st == EscalationStatus::PendingAdvisor
    };
    let open: Vec<_> = run_escs_of()
        .into_iter()
        .filter(|e| is_open(e.status))
        .collect();
    let _ = hub.stop_active_swarm(&reg.id);
    assert!(
        open.is_empty(),
        "resume_run must close open escalations: {open:?}"
    );
}
