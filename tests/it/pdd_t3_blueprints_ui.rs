//! PDD Layer 1 proof suite for Ticket T3 (`campaign-t3-blueprint-workshop-t3-hub-ui`):
//! - INV-T3-UI-1: Blueprint CSS/JS partials (`<= 500` lines, `node --check`), DOM hooks (`+ New`,
//!   `#new-project-form`, `#blueprint-drawer`), and `INV-A7` across `ui/hub/**` + `GET /`.
//! - INV-T3-UI-2: Chat/Kanban Blueprint cards, starter chip, `stageLabel`, Wave pills, XSS escape.
//! - INV-T3-UI-3: 4-tab `openBlueprintDrawer` (Spec+Edit, Rules `.swarm.toml`, Challenge, Batch).
//! - INV-T3-UI-4: `stageBlueprintWave` DAG + `launch-group`, `#new-project-form`, live WS updates.
//! - INV-T3-UI-5: Verification Pack Feature 07 (`07-blueprint-workshop.md`, README index, `ctl`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite diagnostics"
)]

use crate::pdd_advisor_chat_markdown::{NODE_HARNESS_JS, extract_tag_blocks};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use std::{
    fs,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};
use swarm_runner::adapters::{
    drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest},
    hub::SwarmHub,
    hub_web::{HUB_HTML, PeerIpOverride, build_hub_router},
};
use tempfile::TempDir;
use tower::ServiceExt;

const INV_A7_FORBIDDEN: &[&str] = &["http://", "https://", "@import", "cdn."];
const REQUIRED_PARTIALS: &[&str] = &[
    "ui/hub/css/03e_blueprints.css",
    "ui/hub/js/04d_blueprint_cards.js",
    "ui/hub/js/08b_blueprint_drawer.js",
];

#[derive(Debug, Default)]
struct NoopExecutor;
impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("noop".into()),
                final_text: "ok".into(),
                quota_exhausted: false,
            })
        })
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}
pub(crate) fn low(val: &Value, key: &str) -> String {
    val[key].as_str().unwrap_or("").to_ascii_lowercase()
}
pub(crate) fn assert_all(hay: &str, needles: &str, ctx: &str) {
    for n in needles.split('\u{1f}') {
        assert!(hay.contains(n), "{ctx}: missing '{n}' in:\n{hay}");
    }
}
pub(crate) fn assert_true(out: &Value, keys: &str) {
    for k in keys.split('|') {
        assert_eq!(out[k], json!(true), "expected '{k}'==true, got {}", out[k]);
    }
}
fn collect_all_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        if p.is_dir() {
            collect_all_files(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

async fn fetch_served_hub_html() -> (StatusCode, String, String) {
    let tmp = TempDir::new().unwrap();
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(tmp.path().join("hub")),
            Arc::new(NoopExecutor),
        )
        .unwrap(),
    );
    let mut req = Request::builder()
        .method("GET")
        .uri("/")
        .header(header::HOST, "127.0.0.1:7742")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut()
        .insert(PeerIpOverride(Ipv4Addr::LOCALHOST.into()));
    let resp = build_hub_router(hub).oneshot(req).await.unwrap();
    let status = resp.status();
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let bytes = axum::body::to_bytes(resp.into_body(), 8 << 20)
        .await
        .unwrap();
    (status, ct, String::from_utf8(bytes.to_vec()).unwrap())
}

const NODE_DOM_BOOT: &str = r"
const origSetAttr=El.prototype.setAttribute;El.prototype.setAttribute=function(k,v){origSetAttr.call(this,k,v);const lk=String(k).toLowerCase();if(lk==='value')this.value=String(v);if(lk==='checked')this.checked=true;if(lk==='disabled')this.disabled=true;};Object.defineProperties(El.prototype,{name:{get(){return this.attrs.get('name')||'';}},type:{get(){return this.attrs.get('type')||'';}},placeholder:{get(){return this.attrs.get('placeholder')||'';}}});El.prototype.removeEventListener=function(t,fn){const l=this._l.get(t)||[],i=l.indexOf(fn);if(i>=0)l.splice(i,1);};El.prototype.focus=function(){doc.activeElement=this;};El.prototype.click=function(){return dispatch(this,'click');};El.prototype.requestSubmit=function(){return dispatch(this,'submit');};
const htmlSrc=fs.readFileSync(process.argv[3],'utf8'),bm=htmlSrc.match(/<body[^>]*>([\s\S]*?)<\/body>/i),rootBody=new El('body');parseHtml((bm?bm[1]:htmlSrc).replace(/<script[\s\S]*?<\/script>/gi,''),rootBody);const els=new Map(),docL=new Map(),copied=[],store=new Map(),fetchLog=[],wsList=[];let booting=true;const findId=(n,id)=>{for(const c of n.children)if(c.nodeType===1){if(c.id===id)return c;const f=findId(c,id);if(f)return f;}return null;};const doc={documentElement:new El('html'),body:rootBody,activeElement:null,visibilityState:'visible',createElement:t=>new El(t),createTextNode:t=>new Txt(t),getElementById:id=>{const r=findId(rootBody,id);if(r)return r;if(els.has(id))return els.get(id);if(booting){const e=new El('div',id);els.set(id,e);return e;}return null;},querySelector:s=>rootBody.querySelector(s),querySelectorAll:s=>rootBody.querySelectorAll(s),addEventListener:(t,fn)=>{if(!docL.has(t))docL.set(t,[]);docL.get(t).push(fn);},removeEventListener:(t,fn)=>{const l=docL.get(t)||[],i=l.indexOf(fn);if(i>=0)l.splice(i,1);}};
async function dispatch(target,type){if(!target)return;if(type==='click'&&target.disabled)return;if(type==='click'&&target.tagName==='INPUT'&&target.type==='checkbox')target.checked=!target.checked;const ev={target,currentTarget:target,stopped:false,defaultPrevented:false,preventDefault(){this.defaultPrevented=true;},stopPropagation(){this.stopped=true;}};for(let c=target;c&&c.nodeType===1&&!ev.stopped;c=c.parentNode){ev.currentTarget=c;if(typeof c['on'+type]==='function')await c['on'+type](ev);for(const fn of(c._l.get(type)||[]).slice()){if(ev.stopped)break;await fn(ev);}}if(!ev.stopped)for(const fn of(docL.get(type)||[]).slice())await fn(ev);if(type==='click'&&!ev.defaultPrevented&&target.tagName==='BUTTON'&&target.type!=='button'){const fm=target.closest('form');if(fm)await dispatch(fm,'submit');}}let fetchHandler=async()=>({ok:true,status:200,json:async()=>({}),text:async()=>'{}'});class MockWS{static OPEN=1;static CONNECTING=0;static CLOSED=3;constructor(u){this.url=u;this.readyState=1;wsList.push(this);}close(){this.readyState=3;}send(){}}
const ctxObj={document:doc,localStorage:{getItem:k=>store.has(k)?store.get(k):null,setItem:(k,v)=>store.set(k,String(v)),removeItem:k=>store.delete(k)},location:{protocol:'http:',host:'127.0.0.1:7742',hash:'',reload(){}},navigator:{clipboard:{writeText:async t=>{copied.push(String(t));}}},WebSocket:MockWS,fetch:async(url,opts)=>{const rec={url:String(url),method:(opts&&opts.method)||'GET',body:opts&&opts.body?String(opts.body):null};fetchLog.push(rec);return fetchHandler(rec);},setTimeout:()=>0,clearTimeout:()=>{},setInterval:()=>0,clearInterval:()=>{},requestAnimationFrame:fn=>fn(),console,URL,URLSearchParams,Map,Set,Array,Object,String,Number,Boolean,RegExp,JSON,Math,Date,Promise,Error,encodeURIComponent,decodeURIComponent};ctxObj.window=ctxObj;ctxObj.window.addEventListener=()=>{};ctxObj.globalThis=ctxObj;const ctx=vm.createContext(ctxObj);vm.runInContext(src,ctx);booting=false;const run=code=>vm.runInContext(code,ctx);
";

pub(crate) const SAMPLE_BP_JSON: &str = r#"{"id":"bp-1","status":"draft","revision":1,"created_at_utc":"2026-12-14T00:00:00Z","updated_at_utc":"2026-12-14T00:01:00Z","applied_files":[],"materialized_links":[],"spec":{"title":"Ledger Engine <script>alert(1)</script>","slug":"ledger-engine","kind":"greenfield","summary":"Deterministic double-entry ledger","problem":"Need auditable double-entry posting with zero race conditions","goals":["Zero-float integer cents","Replayable journal"],"non_goals":["Multi-currency FX trading"],"architecture_overview":"Pure core posting engine isolated behind SQLite storage adapter","contracts":["POST /entries returns balanced receipt"],"invariants":["Sum of debits equals sum of credits"],"verification_plan":"Property tests for balance conservation plus crash-reopen tests","rules":{"posture":"greenfield","proof_tier":"standard","domains":["cli-devtools"],"architecture":"cli-library","jigs":["rust"],"layers":[{"name":"core","paths":["src/core/**"],"pure":true,"responsibility":"Pure ledger rules"},{"name":"adapters","paths":["src/adapters/**"],"pure":false,"responsibility":"SQLite & HTTP"}],"allowed_edges":[["adapters","core"]],"forbidden_edges":[["core","adapters"]],"forbidden_core_imports":["std::fs","tokio"],"max_file_lines":500,"max_files_per_worker":12},"tickets":[{"key":"t1","wave":1,"title":"Core Ledger Model","goal":"Pure posting math","owned_paths":["src/core/**"],"depends_on":[],"locked_decisions":["Integer cents only"],"proof_tier":"standard","workflow_mode":"standard"},{"key":"t2","wave":1,"title":"SQLite Store","goal":"Persist atomically","owned_paths":["src/adapters/store.rs"],"depends_on":["t1"],"locked_decisions":["WAL mode"],"proof_tier":"standard","workflow_mode":"standard"},{"key":"t3","wave":2,"title":"HTTP API","goal":"Posting endpoints","owned_paths":["src/adapters/http.rs"],"depends_on":["t2"],"locked_decisions":[],"proof_tier":"formal","workflow_mode":"standard"}]},"challenges":[{"round":1,"model":"claude-opus-challenger","verdict":"revise","summary":"Missing idempotency key constraint on retry","created_at_utc":"2026-12-14T00:00:30Z","findings":[{"severity":"blocker","category":"concurrency","title":"Duplicate posting on retry","detail":"Retries could post twice","recommendation":"Enforce unique idempotency_key column"},{"severity":"major","category":"persistence","title":"Missing journal checksum","detail":"Corruption undetected","recommendation":"Store SHA-256 chain hash per entry"},{"severity":"minor","category":"ergonomics","title":"Clarify CLI exit codes","detail":"Document exit code 2","recommendation":"Add exit code table to spec"}]}]}"#;

pub(crate) fn run_node_scenario(scenario: &str) -> Value {
    let tmp = TempDir::new().unwrap();
    let scripts = extract_tag_blocks(HUB_HTML, "script");
    assert!(!scripts.is_empty(), "HUB_HTML must contain inline <script>");
    let (js_p, html_p, run_p) = (
        tmp.path().join("h.js"),
        tmp.path().join("h.html"),
        tmp.path().join("r.js"),
    );
    fs::write(&js_p, scripts.join("\n")).unwrap();
    fs::write(&html_p, HUB_HTML).unwrap();
    let dom = NODE_HARNESS_JS.split("const els=new Map()").next().unwrap();
    let full = format!(
        "{dom}\n{NODE_DOM_BOOT}\n(async()=>{{const out={{}};try{{\n{scenario}\n}}catch(e){{out.error=String(e&&e.stack||e);}}process.stdout.write(JSON.stringify(out)+'\\n');process.exit(0);}})();\n"
    );
    fs::write(&run_p, full).unwrap();
    let res = Command::new("node")
        .args([&run_p, &js_p, &html_p])
        .output()
        .unwrap();
    let (so, se) = (
        String::from_utf8_lossy(&res.stdout),
        String::from_utf8_lossy(&res.stderr),
    );
    assert!(
        res.status.success(),
        "node failed {:?}\n{so}\n{se}",
        res.status.code()
    );
    let out: Value =
        serde_json::from_str(so.trim()).unwrap_or_else(|e| panic!("JSON: {e}\n{so}\n{se}"));
    assert!(out.get("error").is_none(), "JS error: {}", out["error"]);
    out
}

fn node_check(path: &Path) {
    let chk = Command::new("node")
        .args(["--check", path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        chk.status.success(),
        "`{}`: {}",
        path.display(),
        String::from_utf8_lossy(&chk.stderr)
    );
}
fn assert_inv_a7(text: &str, ctx: &str) {
    let lower = text.to_ascii_lowercase();
    for f in INV_A7_FORBIDDEN {
        assert!(!lower.contains(f), "INV-A7 violated in {ctx}: '{f}'");
    }
}

#[tokio::test]
async fn inv_t3_ui_1_partials_dom_hooks_syntax_and_inv_a7_clean() {
    let root = repo_root();
    let (status, ct, served_html) = fetch_served_hub_html().await;
    assert_eq!(status, StatusCode::OK);
    assert!(ct.to_ascii_lowercase().starts_with("text/html"));
    let served_norm = served_html.replace("\r\n", "\n");
    for rel in REQUIRED_PARTIALS {
        let full = root.join(rel);
        assert!(full.is_file(), "INV-T3-UI-1: missing '{rel}'");
        let text = fs::read_to_string(&full).expect("read partial");
        assert!(text.lines().count() <= 500, "'{rel}' exceeds 500 lines");
        assert!(
            served_norm.contains(text.replace("\r\n", "\n").trim()),
            "'{rel}' not in GET /"
        );
        if full
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("js"))
        {
            node_check(&full);
        }
    }
    assert_all(
        &served_html,
        "+ New\x1fid=\"new-project-form\"\x1fid=\"blueprint-drawer\"",
        "DOM",
    );
    let mut ui_files = Vec::new();
    collect_all_files(&root.join("ui/hub"), &mut ui_files);
    for p in ui_files {
        assert_inv_a7(&fs::read_to_string(&p).unwrap(), &p.display().to_string());
    }
    assert_inv_a7(&served_html, "HUB_HTML");
}

#[test]
fn inv_t3_ui_2_blueprint_cards_starter_chip_stage_label_and_xss() {
    let scenario = format!(
        r"
const bp = {SAMPLE_BP_JSON};
out.hasChatFn = typeof ctx.renderBlueprintChatCard === 'function';
out.hasKanbanFn = typeof ctx.renderKanbanBlueprintCard === 'function';
if (out.hasChatFn && out.hasKanbanFn) {{
  ctx.__bp = bp; run(`selectedRepoId='repo-1';viewMode='repo';`);
  out.chatCardHtml = ctx.renderBlueprintChatCard(bp);
  run(`repoSnap={{repo:{{id:'repo-1',name:'demo',path:'/tmp/demo'}},messages:[],interviews:[],briefs:[],blueprints:[],attention:{{advisor_busy:false}}}};renderAdvisorChat();`);
  out.emptyHtml = doc.getElementById('chat-feed').innerHTML;
  run(`repoSnap={{repo:{{id:'repo-1',name:'demo',path:'/tmp/demo'}},messages:[{{id:1,role:'advisor',content:'Drafted',card_type:'blueprint',card_id:'bp-1',created_at_utc:'2026-12-14T00:01:00Z'}}],interviews:[],briefs:[],blueprints:[__bp],attention:{{advisor_busy:false,pending_blueprints:1}}}};renderAdvisorChat();`);
  out.feedHtml = doc.getElementById('chat-feed').innerHTML;
  out.stageText = ctx.stageLabel({{ stage:'blueprint_draft', pending_blueprints:1 }});
  const bpCard = {{ id:'bp-1', column:'plan', kind:'blueprint', repo_id:'repo-1', repo_name:'demo', title:bp.spec.title, subtitle:bp.spec.summary, badge:'Needs revision', target_tab:'advisor', blueprint:bp, blueprint_link:null, timestamp_utc:bp.updated_at_utc }};
  const linked = {{ id:'brief-a', column:'plan', kind:'brief', repo_id:'repo-1', repo_name:'demo', title:'Core Ledger Model', subtitle:'Pure math', badge:'Brief ready', target_tab:'advisor', brief:{{ id:'brief-a', title:'Core Ledger Model', goal:'g', locked_decisions:[], proof_tier:'standard', workflow_mode:'standard', status:'pending', created_at_utc:'2026-12-14T00:02:00Z' }}, blueprint_link:{{ blueprint_id:'bp-1', brief_id:'brief-a', ticket_key:'t1', wave:1, depends_on_brief_ids:[] }}, timestamp_utc:'2026-12-14T00:02:00Z' }};
  out.kanbanCardHtml = ctx.renderKanbanBlueprintCard(bpCard);
  ctx.__cards = [bpCard, linked];
  run(`boardCards=__cards;repos=[{{id:'repo-1',name:'demo',attention:{{stage:'blueprint_draft',pending_blueprints:1}}}}];renderKanbanBoard();`);
  out.boardHtml = doc.getElementById('kanban-grid').innerHTML;
}}"
    );
    let out = run_node_scenario(&scenario);
    assert_true(&out, "hasChatFn|hasKanbanFn");
    let chat = low(&out, "chatCardHtml");
    assert!(
        !chat.contains("<script>alert(1)"),
        "XSS leak in renderBlueprintChatCard"
    );
    assert_all(
        &chat,
        "ledger engine\x1fgreenfield\x1fdraft\x1frevise\x1finspect\x1fchallenge\x1faddress\x1flock",
        "chatCard",
    );
    let empty = low(&out, "emptyHtml");
    assert!(empty.contains("data-starter-prompt") && empty.contains("blueprint"));
    assert!(out["feedHtml"].as_str().unwrap().contains("Ledger Engine"));
    let stage = low(&out, "stageText");
    assert!(
        stage != "idle" && stage.contains("blueprint"),
        "stageLabel: '{stage}'"
    );
    let kb_card = out["kanbanCardHtml"].as_str().unwrap();
    assert!(
        !kb_card.to_ascii_lowercase().contains("<script>alert(1)")
            && kb_card.contains("data-bcard-kind=\"blueprint\"")
    );
    let board = low(&out, "boardHtml");
    assert_all(
        &board,
        "data-bcard-kind=\"blueprint\"\x1fledger engine\x1fwave 1",
        "board",
    );
}

#[test]
fn inv_t3_ui_3_four_tab_blueprint_drawer_contract() {
    let scenario = format!(
        r#"
const bp = {SAMPLE_BP_JSON};
out.hasOpenFn = typeof ctx.openBlueprintDrawer === 'function';
if (out.hasOpenFn) {{
  ctx.__bp = bp;
  fetchHandler = async rec => rec.url.includes('/blueprints/bp-1') ? {{ ok:true, status:200, json:async()=>ctx.__bp, text:async()=>JSON.stringify(ctx.__bp) }} : {{ ok:true, status:200, json:async()=>({{}}), text:async()=>'{{}}' }};
  run(`selectedRepoId='repo-1';repos=[{{id:'repo-1',name:'demo',attention:{{}}}}];repoSnap={{repo:{{id:'repo-1',name:'demo'}},blueprints:[__bp],blueprint_links:[],briefs:[],interviews:[],messages:[],attention:{{}}}};`);
  await ctx.openBlueprintDrawer('repo-1', 'bp-1');
  const drawer = doc.getElementById('blueprint-drawer'); out.isOpen = drawer.classList.contains('open'); out.specHtml = drawer.innerHTML;
  const findTab = re => {{ const skip = /^(run |edit |save |copy|close|dismiss|lock |materialize |stage |address )/i; const btns = drawer.querySelectorAll('button'); return btns.find(b => (b.hasAttribute('data-bp-tab')||b.hasAttribute('data-tab')||b.getAttribute('role')==='tab'||b.classList.contains('tab-btn'))&&re.test(b.textContent)) || btns.find(b => !skip.test(b.textContent.trim()) && re.test(b.textContent)); }};
  const editBtn = drawer.querySelectorAll('button').find(b => /edit/i.test(b.textContent)); out.hasEditBtn = Boolean(editBtn);
  if (editBtn) {{ await dispatch(editBtn, 'click'); out.editInputCount = drawer.querySelectorAll('input, textarea').length; }}
  for (const [k, re] of [['Rules',/rules|\.swarm\.toml/i],['Chal',/challenge/i],['Batch',/batch|plan/i]]) {{ const t = findTab(re); out['has'+k+'Tab'] = Boolean(t); if (t) {{ await dispatch(t, 'click'); out[k.toLowerCase()+'Html'] = drawer.innerHTML; if (k==='Batch') out.hasForceCheckbox = drawer.querySelectorAll('input[type="checkbox"]').length > 0; }} }}
  ctx.__bp = {{ ...bp, status:'challenging' }}; run(`repoSnap.blueprints=[__bp];`); await ctx.openBlueprintDrawer('repo-1', 'bp-1', 'challenge');
  const c2 = findTab(/challenge/i); if (c2) await dispatch(c2, 'click'); out.challengingHtml = drawer.innerHTML;
  ctx.__bp = {{ ...bp, status:'locked' }}; run(`repoSnap.blueprints=[__bp];`); await ctx.openBlueprintDrawer('repo-1', 'bp-1', 'batch');
  const b2 = findTab(/batch|plan/i); if (b2) await dispatch(b2, 'click'); out.batchLockedHtml = drawer.innerHTML;
  ctx.__bp = {{ ...bp, status:'materialized', materialized_links:[{{blueprint_id:'bp-1',brief_id:'brief-a',ticket_key:'t1',wave:1,depends_on_brief_ids:[]}}] }}; run(`repoSnap.blueprints=[__bp];`); await ctx.openBlueprintDrawer('repo-1', 'bp-1', 'batch');
  const b3 = findTab(/batch|plan/i); if (b3) await dispatch(b3, 'click'); out.batchMatHtml = drawer.innerHTML;
}}"#
    );
    let out = run_node_scenario(&scenario);
    assert_true(
        &out,
        "hasOpenFn|isOpen|hasEditBtn|hasRulesTab|hasChalTab|hasBatchTab|hasForceCheckbox",
    );
    assert!(out["editInputCount"].as_u64().unwrap_or(0) >= 2);
    assert_all(
        out["specHtml"].as_str().unwrap(),
        "auditable double-entry posting\x1fZero-float integer cents\x1fMulti-currency FX trading\x1fPure core posting engine\x1fPOST /entries returns balanced receipt\x1fSum of debits equals sum of credits\x1fProperty tests for balance conservation",
        "Spec tab",
    );
    assert_all(
        &low(&out, "rulesHtml"),
        "greenfield\x1fcore\x1fadapters\x1fstd::fs\x1frust\x1fcopy",
        "Rules tab",
    );
    assert_all(
        &low(&out, "chalHtml"),
        "claude-opus-challenger\x1frevise\x1fblocker\x1fduplicate posting on retry\x1funique idempotency_key column\x1fmajor\x1fminor\x1fchallenge\x1faddress",
        "Challenge tab",
    );
    assert!(low(&out, "challengingHtml").contains("challenging"));
    assert_all(
        &low(&out, "batchHtml"),
        "wave 1\x1fwave 2\x1fsrc/core/**\x1fstandard\x1flock",
        "Batch tab",
    );
    let locked = low(&out, "batchLockedHtml");
    let pr_note = locked.contains("pr_per_swarm")
        || locked.contains("pr-per-swarm")
        || locked.contains("pull request");
    assert!(
        locked.contains("materialize")
            && (locked.contains("apply") || locked.contains("disk"))
            && pr_note
    );
    assert!(low(&out, "batchMatHtml").contains("stage wave"));
}

fn dep_has(m: &Value, k: &str, t: &str) -> bool {
    match m.get(k) {
        Some(Value::String(s)) => s == t,
        Some(Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(t)),
        _ => false,
    }
}

#[test]
fn inv_t3_ui_4_wave_staging_new_project_form_and_live_ws_events() {
    let scenario = format!(
        r"
const bp = {SAMPLE_BP_JSON};
out.hasStageFn = typeof ctx.stageBlueprintWave === 'function';
if (out.hasStageFn) {{
  const mkB = (id, key, wave, deps, bpId='bp-1') => ({{ id, column:'plan', kind:'brief', repo_id:'repo-1', repo_name:'demo', title:'Ticket '+key, subtitle:'sub', badge:'Brief ready', target_tab:'advisor', brief:{{ id, title:'Ticket '+key, goal:'g', locked_decisions:[], proof_tier:'standard', workflow_mode:'standard', status:'pending', created_at_utc:'2026-12-14T00:00:00Z' }}, blueprint_link: bpId ? {{ blueprint_id:bpId, brief_id:id, ticket_key:key, wave, depends_on_brief_ids:deps }} : null, timestamp_utc:'2026-12-14T00:00:00Z' }});
  ctx.__cards = [mkB('brief-a','t1',1,[]), mkB('brief-b','t2',1,['brief-a']), mkB('brief-c','t3',1,['brief-a','brief-b']), mkB('brief-g','t6',1,[]), mkB('brief-f','t7',1,['brief-a','brief-g']), mkB('brief-d','t4',2,['brief-c']), mkB('brief-e','t5',2,['brief-d']), mkB('brief-other','x1',1,[],null)];
  run(`repos=[{{id:'repo-1',name:'demo',attention:{{}}}}];boardCards=__cards;`);
  ctx.stageBlueprintWave('repo-1', 'demo', 'bp-1', 1);
  out.w1Staging = run(`batchStagingMode`); out.w1Repo = run(`selectedCampaignRepoId`);
  out.w1Ids = run(`Array.from(selectedCampaignBriefIds).sort()`); out.w1After = run(`Object.fromEntries(batchStartsAfter.entries())`);
  let launchPayload = null;
  fetchHandler = async rec => {{
    if (rec.url.includes('/briefs/launch-group')) {{ launchPayload = JSON.parse(rec.body || '{{}}'); return {{ ok:true, status:200, json:async()=>({{run_id:'run-w1',title:'Wave 1'}}), text:async()=>'' }}; }}
    if (rec.url === '/api/repos/create') return {{ ok:true, status:201, json:async()=>({{id:'repo-new',name:'alpha-app',path:'/tmp/projects/alpha-app',added_at_utc:'2026-12-14T00:05:00Z'}}), text:async()=>'' }};
    if (rec.url === '/api/repos') return {{ ok:true, status:200, json:async()=>({{repos:[{{id:'repo-1',name:'demo',attention:{{}}}},{{id:'repo-new',name:'alpha-app',attention:{{}}}}]}}), text:async()=>'' }};
    if (rec.url === '/api/board') return {{ ok:true, status:200, json:async()=>({{cards:ctx.__cards}}), text:async()=>'' }};
    if (rec.url.includes('/state')) {{ const rid = rec.url.includes('repo-new') ? 'repo-new' : 'repo-1'; return {{ ok:true, status:200, json:async()=>({{repo:{{id:rid,name:rid==='repo-new'?'alpha-app':'demo',path:'/tmp/'+rid}},attention:{{}},messages:[],interviews:[],briefs:[],blueprints:[ctx.__bp||bp],blueprint_links:[],runs:[],repo_memory:'',user_memory:''}}), text:async()=>'' }}; }}
    return {{ ok:true, status:200, json:async()=>({{}}), text:async()=>'{{}}' }};
  }};
  await ctx.launchSelectedCampaign(); out.launchPayload = launchPayload;
  ctx.stageBlueprintWave('repo-1', 'demo', 'bp-1', 2);
  out.w2Ids = run(`Array.from(selectedCampaignBriefIds).sort()`); out.w2After = run(`Object.fromEntries(batchStartsAfter.entries())`);
  const form = doc.getElementById('new-project-form'); out.hasNewForm = Boolean(form);
  if (form) {{
    const ins = form.querySelectorAll('input');
    const nameIn = ins.find(i => /name/i.test(i.id+' '+i.name+' '+i.placeholder)) || ins[0];
    const pathIn = ins.find(i => i !== nameIn && /path|dir|folder/i.test(i.id+' '+i.name+' '+i.placeholder)) || ins[1] || ins[0];
    if (nameIn) nameIn.value = 'alpha-app'; if (pathIn) pathIn.value = '/tmp/projects';
    fetchLog.length = 0; await dispatch(form, 'submit');
    out.createReq = fetchLog.find(r => r.url === '/api/repos/create' && r.method === 'POST') || null;
    out.afterCreateRepo = run(`selectedRepoId`); out.afterCreateView = run(`viewMode`); out.afterCreateTab = run(`activeTab`);
  }}
  ctx.__bp = bp; run(`selectedRepoId='repo-1';viewMode='repo';repoSnap={{repo:{{id:'repo-1',name:'demo'}},attention:{{}},messages:[],interviews:[],briefs:[],blueprints:[],blueprint_links:[],runs:[]}};`);
  ctx.connectWs(); const ws = wsList[wsList.length - 1]; fetchLog.length = 0;
  await ws.onmessage({{ data: JSON.stringify({{ type:'blueprint_created', repo_id:'repo-1', blueprint:bp }}) }});
  out.createdHandled = run(`(repoSnap.blueprints||[]).some(b=>b.id==='bp-1')`) || fetchLog.some(r => r.url.includes('/board') || r.url.includes('/state'));
  await ctx.openBlueprintDrawer('repo-1', 'bp-1');
  const bpV2 = {{ ...bp, revision:2, spec:{{ ...bp.spec, summary:'Updated live summary v2' }} }}; ctx.__bp = bpV2;
  await ws.onmessage({{ data: JSON.stringify({{ type:'blueprint_updated', repo_id:'repo-1', blueprint:bpV2 }}) }});
  out.drawerAfterUpdate = doc.getElementById('blueprint-drawer').innerHTML;
  await ws.onmessage({{ data: JSON.stringify({{ type:'blueprint_challenge_state', repo_id:'repo-1', blueprint_id:'bp-1', busy:true }}) }});
  out.drawerChallenging = doc.getElementById('blueprint-drawer').innerHTML;
  await ws.onmessage({{ data: JSON.stringify({{ type:'blueprint_challenge_state', repo_id:'repo-1', blueprint_id:'bp-1', busy:false }}) }});
  const drawer = doc.getElementById('blueprint-drawer');
  const editBtn = drawer.querySelectorAll('button').find(b => /edit/i.test(b.textContent));
  if (editBtn) await dispatch(editBtn, 'click');
  let activeIn = drawer.querySelector('textarea') || drawer.querySelector('input');
  if (!activeIn) {{ activeIn = doc.createElement('textarea'); drawer.appendChild(activeIn); }}
  activeIn.value = 'unsaved-user-draft'; activeIn.focus();
  const bpV3 = {{ ...bpV2, revision:3, spec:{{ ...bpV2.spec, summary:'Remote rev 3' }} }}; ctx.__bp = bpV3;
  await ws.onmessage({{ data: JSON.stringify({{ type:'blueprint_updated', repo_id:'repo-1', blueprint:bpV3 }}) }});
  out.preservedValue = activeIn.value; out.preservedAttached = drawer.contains(activeIn); out.preservedFocus = doc.activeElement === activeIn;
}}"
    );
    let out = run_node_scenario(&scenario);
    assert_true(
        &out,
        "hasStageFn|w1Staging|hasNewForm|createdHandled|preservedAttached|preservedFocus",
    );
    assert_eq!(out["w1Repo"], json!("repo-1"));
    assert_eq!(
        out["w1Ids"],
        json!(["brief-a", "brief-b", "brief-c", "brief-f", "brief-g"])
    );
    assert!(out["w1After"].get("brief-a").is_none() && out["w1After"].get("brief-g").is_none());
    let lp_deps = &out["launchPayload"]["depends_on"];
    let w1_ok = dep_has(&out["w1After"], "brief-b", "brief-a")
        && dep_has(&out["w1After"], "brief-c", "brief-b");
    let lp_ok = dep_has(lp_deps, "brief-b", "brief-a")
        && dep_has(lp_deps, "brief-c", "brief-b")
        && dep_has(lp_deps, "brief-f", "brief-a")
        && dep_has(lp_deps, "brief-f", "brief-g");
    assert!(
        w1_ok && lp_ok,
        "Wave 1 chain + diamond multi-deps failed: w1={} lp={lp_deps}",
        out["w1After"]
    );
    assert_eq!(out["w2Ids"], json!(["brief-d", "brief-e"]));
    assert!(
        !dep_has(&out["w2After"], "brief-d", "brief-c")
            && dep_has(&out["w2After"], "brief-e", "brief-d")
    );
    let body: Value =
        serde_json::from_str(out["createReq"]["body"].as_str().unwrap_or("{}")).unwrap();
    let p = body["path"].as_str().unwrap_or("");
    assert!(
        p.contains("/tmp/projects")
            && (body["name"].as_str() == Some("alpha-app") || p.contains("alpha-app"))
    );
    assert_eq!(out["afterCreateRepo"], json!("repo-new"));
    assert_eq!(out["afterCreateView"], json!("repo"));
    assert_eq!(out["afterCreateTab"], json!("advisor"));
    assert!(
        out["drawerAfterUpdate"]
            .as_str()
            .unwrap()
            .contains("Updated live summary v2")
    );
    assert!(low(&out, "drawerChallenging").contains("challenging"));
    assert_eq!(out["preservedValue"], json!("unsaved-user-draft"));
}

#[test]
fn inv_t3_ui_5_verification_pack_feature_07_contract() {
    let pack = repo_root().join(".swarm/verify/swarm-runner-verification");
    let feat = pack.join("features/07-blueprint-workshop.md");
    assert!(
        feat.is_file(),
        "INV-T3-UI-5: missing 07-blueprint-workshop.md"
    );
    let doc = fs::read_to_string(&feat).unwrap();
    assert!(doc.lines().next().is_some_and(|l| l.starts_with("# ")));
    let h2s: Vec<&str> = doc.lines().filter(|l| l.starts_with("## ")).collect();
    let expected = [
        "## Sub-features",
        "## How to get to it (user POV)",
        "## Driving it with ctl",
        "## Gotchas",
    ];
    assert_eq!(h2s, expected);
    assert_all(
        &doc,
        "Preconditions:\x1fswarm-runner init\x1f/api/repos/create\x1fhub_blueprints\x1fINV-A7",
        "Feature 07",
    );
    assert!(
        fs::read_to_string(pack.join("features/README.md"))
            .unwrap()
            .contains("07-blueprint-workshop.md")
    );
    let ctl = pack.join("ctl");
    node_check(&ctl);
    let help = Command::new(&ctl).arg("help").output().unwrap();
    assert!(
        help.status.success()
            && String::from_utf8_lossy(&help.stdout).contains("07-blueprint-workshop")
    );
}
