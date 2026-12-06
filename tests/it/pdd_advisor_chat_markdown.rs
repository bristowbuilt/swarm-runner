//! PDD Layer 1 executable proof suite for T2 (`campaign-t2-advisor-chat-gfm-markdown-ren`, Stateful):
//! - INV-MD-2: GFM blocks (```` ``` ````/`~~~` fences, unclosed mid-stream fences, `.md-table-wrap` L/C/R, lists/tasks, H1-H4, quote, `<hr>`).
//! - INV-MD-3: Code-span-protected inline parsing, `file:///` pill, safe `http`/`https` links, strict XSS & attribute break-out defense.
//! - INV-MD-4: Editorial `.msg.advisor` layout, `[data-copy-msg]`/`[data-copy-code]` handlers, markdown `run_summary`, DOM-preserving streaming.
//! - INV-MD-5: Human-first Chat Communication Style in `compose_advisor_boot_context`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite diagnostics"
)]

use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::{
    fs,
    sync::{Mutex, OnceLock},
};
use swarm_runner::{
    adapters::hub_web::HUB_HTML,
    core::advisor::{RunDigest, compose_advisor_boot_context},
};
use tempfile::TempDir;

pub(crate) fn extract_tag_blocks<'a>(html: &'a str, tag: &str) -> Vec<&'a str> {
    let (open_pat, close_pat, mut blocks, mut rest) =
        (format!("<{tag}"), format!("</{tag}>"), Vec::new(), html);
    while let Some(i) = rest.find(&open_pat) {
        let Some((head, body)) = rest[i..].split_once('>') else {
            break;
        };
        let Some((inner, tail)) = body.split_once(&close_pat) else {
            break;
        };
        if tag != "script" || !head.to_ascii_lowercase().contains("src=") {
            blocks.push(inner);
        }
        rest = tail;
    }
    blocks
}

fn has_any(s: &str, opts: &str) -> bool {
    opts.split('|').any(|k| s.contains(k))
}

fn assert_contains_all(haystack: &str, needles: &str, ctx: &str) {
    for needle in needles.split('\u{1f}') {
        assert!(
            haystack.contains(needle),
            "{ctx}: missing '{needle}' in:\n{haystack}"
        );
    }
}

/// A small DOM and the Hub's scripts in a Node `vm` context; other tests reuse everything before
/// `rl.createInterface(`.
pub(crate) const NODE_HARNESS_JS: &str = r#"
const fs=require('fs'),vm=require('vm'),rl=require('readline'),src=fs.readFileSync(process.argv[2],'utf8'),VOID=new Set(['area','base','br','col','embed','hr','img','input','link','meta','param','source','track','wbr']),kb=s=>String(s).replace(/[A-Z]/g,m=>'-'+m.toLowerCase()),escA=s=>String(s).replace(/&/g,'&amp;').replace(/"/g,'&quot;'),dec=s=>s.replace(/&lt;/g,'<').replace(/&gt;/g,'>').replace(/&quot;/g,'"').replace(/&#39;/g,"'").replace(/&amp;/g,'&');
class Txt{constructor(t){this.nodeType=3;this._t=String(t);this.parentNode=null;}get textContent(){return this._t;}set textContent(v){this._t=String(v??'');}toHtml(){return this._t.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;');}}class El{constructor(tag,id=''){this.nodeType=1;this.tagName=String(tag||'DIV').toUpperCase();this.attrs=new Map();if(id)this.attrs.set('id',id);this.children=[];this.parentNode=null;this.style={};this._l=new Map();this._open=false;this.value='';this.disabled=false;this.scrollTop=0;this.scrollHeight=100;this.clientHeight=100;this.classList={add:(...cs)=>{const s=new Set(this.className.split(/\s+/).filter(Boolean));cs.forEach(c=>s.add(c));this.className=[...s].join(' ');},remove:(...cs)=>{const s=new Set(this.className.split(/\s+/).filter(Boolean));cs.forEach(c=>s.delete(c));this.className=[...s].join(' ');},toggle:(c,f)=>{const on=f===undefined?!this.classList.contains(c):Boolean(f);on?this.classList.add(c):this.classList.remove(c);return on;},contains:c=>this.className.split(/\s+/).filter(Boolean).includes(c)};this.dataset=new Proxy({},{get:(_,k)=>this.attrs.get('data-'+kb(k)),set:(_,k,v)=>{this.attrs.set('data-'+kb(k),String(v));return true;}});}get id(){return this.attrs.get('id')||'';}set id(v){v?this.attrs.set('id',String(v)):this.attrs.delete('id');}get className(){return this.attrs.get('class')||'';}set className(v){this.attrs.set('class',String(v??''));}get open(){return this._open;}set open(v){this._open=Boolean(v);this._open?this.attrs.set('open',''):this.attrs.delete('open');}setAttribute(k,v){const lk=String(k).toLowerCase();this.attrs.set(lk,String(v));if(lk==='open')this._open=true;}getAttribute(k){const v=this.attrs.get(String(k).toLowerCase());return v===undefined?null:v;}hasAttribute(k){return this.attrs.has(String(k).toLowerCase());}removeAttribute(k){const lk=String(k).toLowerCase();this.attrs.delete(lk);if(lk==='open')this._open=false;}addEventListener(t,fn){if(!this._l.has(t))this._l.set(t,[]);this._l.get(t).push(fn);}appendChild(n){if(n.parentNode)n.remove();n.parentNode=this;this.children.push(n);return n;}insertBefore(n,ref){if(!ref)return this.appendChild(n);if(n.parentNode)n.remove();n.parentNode=this;const i=this.children.indexOf(ref);i<0?this.children.push(n):this.children.splice(i,0,n);return n;}removeChild(n){const i=this.children.indexOf(n);if(i>=0){this.children.splice(i,1);n.parentNode=null;}return n;}remove(){if(this.parentNode)this.parentNode.removeChild(this);}replaceChildren(...ns){this.children.forEach(c=>{c.parentNode=null;});this.children=[];ns.forEach(n=>this.appendChild(typeof n==='string'?new Txt(n):n));}contains(n){for(let c=n;c;c=c.parentNode)if(c===this)return true;return false;}focus(){}click(){}get textContent(){return this.children.map(c=>c.textContent).join('');}set textContent(v){const t=new Txt(v??'');t.parentNode=this;this.children=[t];}get innerHTML(){return this.children.map(c=>c.toHtml()).join('');}set innerHTML(h){this.children=[];parseHtml(String(h??''),this);}toHtml(){const t=this.tagName.toLowerCase();let a='';for(const[k,v]of this.attrs.entries())a+=v===''?` ${k}`:` ${k}="${escA(v)}"`;return VOID.has(t)?`<${t}${a}>`:`<${t}${a}>${this.innerHTML}</${t}>`;}matchesSimple(sel){let r=sel.trim(),idM=r.match(/#([A-Za-z0-9_-]+)/);if(idM){if(this.id!==idM[1])return false;r=r.replace(idM[0],'');}const aRe=/\[([A-Za-z0-9_-]+)(?:=(?:"([^"]*)"|'([^']*)'|([^\]]*)))?\]/g;let am;while((am=aRe.exec(r))!==null){const k=am[1].toLowerCase(),val=am[2]??am[3]??am[4];if(!this.attrs.has(k)||(val!==undefined&&this.attrs.get(k)!==val))return false;}r=r.replace(aRe,'');const cs=[];r=r.replace(/\.([A-Za-z0-9_-]+)/g,(_,c)=>{cs.push(c);return'';});for(const c of cs)if(!this.classList.contains(c))return false;const t=r.trim();return!t||t==='*'||this.tagName===t.toUpperCase();}matches(sel){return sel.split(',').some(p=>{const ch=p.trim().split(/\s+/).filter(Boolean);if(!ch.length||!this.matchesSimple(ch[ch.length-1]))return false;let cur=this.parentNode;for(let i=ch.length-2;i>=0;i--){while(cur&&cur.nodeType===1&&!cur.matchesSimple(ch[i]))cur=cur.parentNode;if(!cur||cur.nodeType!==1)return false;cur=cur.parentNode;}return true;});}closest(s){for(let c=this;c&&c.nodeType===1;c=c.parentNode)if(c.matches(s))return c;return null;}querySelectorAll(s){const o=[];const w=n=>{for(const c of n.children)if(c.nodeType===1){if(c.matches(s))o.push(c);w(c);}};w(this);return o;}querySelector(s){return this.querySelectorAll(s)[0]||null;}}
function parseHtml(html,root){const st=[root],re=/<!--[\s\S]*?-->|<\/([A-Za-z][A-Za-z0-9-]*)>|<([A-Za-z][A-Za-z0-9-]*)((?:\s+[^<>]*?)?)(\/?)>/g;let last=0,m;while((m=re.exec(html))!==null){if(m.index>last)st[st.length-1].appendChild(new Txt(dec(html.slice(last,m.index))));last=re.lastIndex;if(m[0].startsWith('<!--'))continue;if(m[1]){const cl=m[1].toUpperCase();for(let i=st.length-1;i>=1;i--)if(st[i].tagName===cl){st.length=i;break;}continue;}const tag=m[2].toLowerCase(),el=new El(tag),aRe=/([A-Za-z_:][A-Za-z0-9_.:-]*)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;let am;while((am=aRe.exec(m[3]||''))!==null)el.setAttribute(am[1],dec(am[2]??am[3]??am[4]??''));st[st.length-1].appendChild(el);if(m[4]!=='/'&&!VOID.has(tag))st.push(el);}if(last<html.length)st[st.length-1].appendChild(new Txt(dec(html.slice(last))));}const els=new Map(),docL=new Map(),copied=[],store=new Map();let booting=true;const findId=(n,id)=>{for(const c of n.children)if(c.nodeType===1){if(c.id===id)return c;const f=findId(c,id);if(f)return f;}return null;};const doc={documentElement:new El('html'),activeElement:null,visibilityState:'visible',createElement:t=>new El(t),createTextNode:t=>new Txt(t),getElementById:id=>{const f=els.get('chat-feed');if(f){const l=findId(f,id);if(l)return l;}if(els.has(id))return els.get(id);if(booting){const e=new El('div',id);els.set(id,e);return e;}return null;},querySelector:s=>els.get('chat-feed')?.querySelector(s)||null,querySelectorAll:s=>els.get('chat-feed')?.querySelectorAll(s)||[],addEventListener:(t,fn)=>{if(!docL.has(t))docL.set(t,[]);docL.get(t).push(fn);}};async function clickEl(t){const ev={target:t,preventDefault(){},stopPropagation(){}};for(let c=t;c&&c.nodeType===1;c=c.parentNode)for(const fn of(c._l.get('click')||[]))await fn(ev);for(const fn of(docL.get('click')||[]))await fn(ev);}
const ctxObj={document:doc,localStorage:{getItem:k=>store.has(k)?store.get(k):null,setItem:(k,v)=>store.set(k,String(v)),removeItem:k=>store.delete(k)},location:{protocol:'http:',host:'127.0.0.1:0',hash:'',reload(){}},navigator:{clipboard:{writeText:async t=>{copied.push(String(t));}}},WebSocket:class{static OPEN=1;static CONNECTING=0;constructor(){this.readyState=0;}close(){}},fetch:async()=>({ok:false,status:503,text:async()=>'',json:async()=>({})}),setTimeout:()=>0,clearTimeout:()=>{},setInterval:()=>0,clearInterval:()=>{},requestAnimationFrame:fn=>fn(),console,URL,URLSearchParams,Map,Set,Array,Object,String,Number,Boolean,RegExp,JSON,Math,Date,Promise,Error,encodeURIComponent,decodeURIComponent};ctxObj.window=ctxObj;ctxObj.window.addEventListener=()=>{};ctxObj.globalThis=ctxObj;const ctx=vm.createContext(ctxObj);vm.runInContext(src+`\n;globalThis.__h={renderMarkdown:typeof renderMarkdown==='function'?renderMarkdown:null,renderAdvisorChat:typeof renderAdvisorChat==='function'?renderAdvisorChat:null,patchLiveStreamBubble:typeof patchLiveStreamBubble==='function'?patchLiveStreamBubble:null,setState:s=>{if('repoSnap'in s)repoSnap=s.repoSnap;if('selectedRepoId'in s)selectedRepoId=s.selectedRepoId;if('liveStream'in s)liveStream=s.liveStream;if('autoScrollAdvisor'in s)autoScrollAdvisor=s.autoScrollAdvisor;if('viewMode'in s)viewMode=s.viewMode;}};`,ctx);booting=false;rl.createInterface({input:process.stdin,crlfDelay:Infinity}).on('line',async line=>{if(!line.trim())return;try{const req=JSON.parse(line),h=ctx.__h;if(req.op==='render'){process.stdout.write(JSON.stringify({ok:true,html:h.renderMarkdown(req.md)})+'\n');}else if(req.op==='chat_copy'){copied.length=0;const feed=doc.getElementById('chat-feed');feed.innerHTML='';h.setState({selectedRepoId:'repo-1',viewMode:'repo',autoScrollAdvisor:true,liveStream:{text:'',steps:[]},repoSnap:{repo:{id:'repo-1',name:'demo'},messages:req.messages,interviews:[],briefs:[],attention:{advisor_busy:false}}});h.renderAdvisorChat();const html=feed.innerHTML,cb=feed.querySelector('[data-copy-code]'),mb=feed.querySelector('[data-copy-msg]');if(cb)await clickEl(cb);const copiedCode=copied.slice();copied.length=0;if(mb)await clickEl(mb);const copiedMsg=copied.slice();process.stdout.write(JSON.stringify({ok:true,html,hasCodeBtn:Boolean(cb),hasMsgBtn:Boolean(mb),copiedCode,copiedMsg})+'\n');}else if(req.op==='stream_preserve'){const feed=doc.getElementById('chat-feed');feed.innerHTML='';const ls={text:'Initial draft.',steps:['read: Cargo.toml']};h.setState({selectedRepoId:'repo-1',viewMode:'repo',autoScrollAdvisor:true,liveStream:ls,repoSnap:{repo:{id:'repo-1',name:'demo'},messages:[],interviews:[],briefs:[],attention:{advisor_busy:true}}});h.patchLiveStreamBubble();const d0=doc.getElementById('live-advisor-msg')?.querySelector('details.tool-fold')||null;if(!d0){process.stdout.write(JSON.stringify({ok:true,foundDetails:false})+'\n');return;}d0.open=true;ls.steps.push('search: renderMarkdown');h.patchLiveStreamBubble();const d1=doc.getElementById('live-advisor-msg').querySelector('details.tool-fold');ls.text+='\n\n## Findings\n\n- Found **legacy** parser';h.patchLiveStreamBubble();const d2=doc.getElementById('live-advisor-msg').querySelector('details.tool-fold');ls.steps.push('read: ui/hub/js/05_advisor_chat.js');ls.text+='\n\n```rust\nfn ok() -> bool { true }\n```';h.patchLiveStreamBubble();const live=doc.getElementById('live-advisor-msg'),d3=live.querySelector('details.tool-fold'),lp=live.querySelector('.live-prose'),tl=live.querySelector('.tool-fold-list');process.stdout.write(JSON.stringify({ok:true,foundDetails:true,sameAfterActivity:d1===d0&&d1.open===true,sameAfterDelta1:d2===d0&&d2.open===true,sameAfterDelta2:d3===d0&&d3.open===true,hasLiveProse:Boolean(lp),liveProseHtml:lp?lp.innerHTML:'',toolListText:tl?tl.textContent:''})+'\n');}else process.stdout.write(JSON.stringify({ok:false,error:'unknown op'})+'\n');}catch(e){process.stdout.write(JSON.stringify({ok:false,error:String(e&&e.stack||e)})+'\n');}});
"#;

struct NodeSandbox {
    _tmp: TempDir,
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl NodeSandbox {
    fn start() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let scripts = extract_tag_blocks(HUB_HTML, "script");
        assert!(!scripts.is_empty(), "HUB_HTML must contain inline <script>");
        let (bundle, harness) = (tmp.path().join("hub.js"), tmp.path().join("harness.js"));
        fs::write(&bundle, scripts.join("\n")).expect("write hub.js");
        fs::write(&harness, NODE_HARNESS_JS).expect("write harness.js");
        let mut child = Command::new("node")
            .args([&harness, &bundle])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn node sandbox");
        let stdin = child.stdin.take().expect("node stdin");
        let stdout = BufReader::new(child.stdout.take().expect("node stdout"));
        Self {
            _tmp: tmp,
            _child: child,
            stdin,
            stdout,
        }
    }

    fn call(&mut self, req: &Value) -> Value {
        writeln!(self.stdin, "{}", serde_json::to_string(req).unwrap()).expect("write stdin");
        self.stdin.flush().expect("flush stdin");
        let mut line = String::new();
        assert!(
            self.stdout.read_line(&mut line).expect("read stdout") > 0,
            "node exited"
        );
        let val: Value = serde_json::from_str(&line).expect("invalid JSON from node sandbox");
        assert_eq!(val["ok"].as_bool(), Some(true), "node sandbox error: {val}");
        val
    }
}

fn node_call(req: &Value) -> Value {
    static SANDBOX: OnceLock<Mutex<NodeSandbox>> = OnceLock::new();
    SANDBOX
        .get_or_init(|| Mutex::new(NodeSandbox::start()))
        .lock()
        .expect("lock")
        .call(req)
}

fn render_md(md: &str) -> String {
    node_call(&json!({ "op": "render", "md": md }))["html"]
        .as_str()
        .expect("html")
        .to_owned()
}

fn assert_no_xss_leaks(html: &str, ctx: &str) {
    let lower = html.to_ascii_lowercase();
    assert!(!lower.contains("<script"), "XSS <script in {ctx}:\n{html}");
    let mut rest = lower.as_str();
    while let Some(lt) = rest.find('<') {
        let after = &rest[lt..];
        let (tag, next) = after
            .find('>')
            .map_or((after, ""), |gt| (&after[..=gt], &after[gt + 1..]));
        rest = next;
        let inner =
            tag.trim_matches(|c: char| matches!(c, '<' | '>' | '/') || c.is_ascii_whitespace());
        if inner.is_empty() || inner.starts_with(['/', '!']) {
            continue;
        }
        let ne = inner
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(inner.len());
        let (tname, mut attrs) = (&inner[..ne], &inner[ne..]);
        assert!(
            tname != "script" && tname != "iframe",
            "XSS <{tname}> in {ctx}:\n{html}"
        );
        while !attrs.is_empty() {
            attrs = attrs.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
            if attrs.is_empty() {
                break;
            }
            let ke = attrs
                .find(|c: char| matches!(c, '=' | '/') || c.is_ascii_whitespace())
                .unwrap_or(attrs.len());
            let key = &attrs[..ke];
            assert!(
                !key.starts_with("on"),
                "XSS handler '{key}' in '{tag}' ({ctx}):\n{html}"
            );
            attrs = attrs[ke..].trim_start();
            let val = if let Some(v) = attrs.strip_prefix('=').map(str::trim_start) {
                let (val, tail) = match v.chars().next() {
                    Some(q @ ('"' | '\'')) => v[1..].split_once(q).unwrap_or((&v[1..], "")),
                    _ => v.split_once(char::is_whitespace).unwrap_or((v, "")),
                };
                attrs = tail;
                val
            } else {
                ""
            };
            let vt = val.trim();
            assert!(
                tname != "a"
                    || key != "href"
                    || vt.starts_with("http://")
                    || vt.starts_with("https://"),
                "unsafe <a href='{val}'> in {ctx}:\n{html}"
            );
            assert!(
                key != "src" || !has_any(vt, "javascript:|vbscript:"),
                "unsafe src in '{tag}' ({ctx}):\n{html}"
            );
        }
    }
}

#[test]
fn inv_md_2_gfm_blocks_tables_lists_checkboxes_and_unclosed_fences() {
    let md = concat!(
        "# H1 Title\n## H2 Section\n### H3 Sub\n#### H4 Detail\n\n> Wise quote\n\n---\n\n***\n\n___\n\n",
        "```rust\nfn add(a: i32, b: i32) -> i32 { a + b }\nlet v: Vec<String> = vec![];\n```\n\n",
        "~~~python\ndef greet(name):\n    return f'hi <{name}>'\n~~~\n\n",
        "| Metric | CenterCol | RightCol |\n| :--- | :---: | ---: |\n| alpha | beta | 42 |\n\n",
        "1. First ordered\n2. Second ordered\n\n- Unordered A\n  - Nested bullet\n    1. Deep ordered\n* Unordered B\n+ Unordered C\n\n",
        "- [ ] Pending item\n- [x] Completed item\n"
    );
    let html = render_md(md);
    assert_no_xss_leaks(&html, "inv_md_2");
    assert_contains_all(
        &html,
        "<h1>H1 Title</h1>\x1f<h2>H2 Section</h2>\x1f<h3>H3 Sub</h3>\x1f<h4>H4 Detail</h4>\x1f<blockquote>\x1fWise quote\x1f</blockquote>\x1f<hr\x1fmd-code\x1fdata-copy-code\x1frust\x1fpython\x1fVec&lt;String&gt;\x1f&lt;{name}&gt;\x1fmd-table-wrap\x1f<table\x1f<thead\x1f<tbody\x1f<th\x1f<td\x1falpha\x1fbeta\x1f42\x1f<ol\x1f<ul\x1f<li\x1fFirst ordered\x1fNested bullet\x1fDeep ordered\x1fUnordered B\x1fUnordered C\x1fPending item\x1fCompleted item",
        "INV-MD-2",
    );
    assert!(html.matches("<hr").count() >= 3, "expected 3 <hr>:\n{html}");
    let lower = html.to_ascii_lowercase();
    assert_contains_all(
        &lower,
        "left\x1fcenter\x1fright\x1ftype=\"checkbox\"\x1fdisabled\x1fchecked",
        "INV-MD-2 attrs",
    );
    for unclosed in [
        "Intro\n\n```ts\nconst danger = \"<script>alert(1)</script>\";\nlet y = 1 < 2;",
        "Intro\n\n~~~bash\necho \"<img src=x onerror=alert(1)>\"",
    ] {
        let out = render_md(unclosed);
        assert!(
            out.contains("md-code") && out.contains("<code"),
            "unclosed fence:\n{out}"
        );
        assert_no_xss_leaks(&out, "unclosed fence");
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, rng_seed: RngSeed::Fixed(0x4D44_3032_4746_4D32), failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn inv_md_2_seeded_proptest_blocks_and_unclosed_fences(
        level in 1usize..=4, heading_tok in "[A-Za-z][A-Za-z0-9]{2,10}", code_tok in "[A-Za-z][A-Za-z0-9]{2,10}",
        cell_l in "[A-Za-z][A-Za-z0-9]{2,8}", cell_c in "[A-Za-z][A-Za-z0-9]{2,8}", cell_r in "[A-Za-z][A-Za-z0-9]{2,8}",
        use_tilde in any::<bool>(), closed in any::<bool>(),
    ) {
        let fence = if use_tilde { "~~~" } else { "```" };
        let close = if closed { format!("\n{fence}") } else { String::new() };
        let md = format!("{} {heading_tok}\n\n| L | C | R |\n| :--- | :---: | ---: |\n| {cell_l} | {cell_c} | {cell_r} |\n\n- [ ] todo {cell_l}\n- [x] done {cell_r}\n\n{fence}rust\nlet {code_tok}: Vec<u8> = vec![]; // <script>x</script>{close}", "#".repeat(level));
        let html = render_md(&md);
        assert_no_xss_leaks(&html, "proptest blocks");
        let (exp_h, exp_code) = (format!("<h{level}>{heading_tok}</h{level}>"), format!("{code_tok}: Vec&lt;u8&gt;"));
        prop_assert!(html.contains(&exp_h) && html.contains("md-table-wrap") && html.contains("<thead") && html.contains("<tbody"));
        prop_assert!(html.contains(&cell_l) && html.contains(&cell_c) && html.contains(&cell_r));
        prop_assert!(html.contains("md-code") && html.contains("data-copy-code") && html.contains(&exp_code));
        prop_assert!(html.to_ascii_lowercase().contains("type=\"checkbox\""));
    }
}

#[test]
fn inv_md_3_inline_markdown_code_span_protection_and_xss_blocking() {
    let inline = concat!(
        "Code: `**not bold**` and `*not italic*` and `~~not strike~~` and `[not](https://x.test)`.\n\n",
        "Real: **bold1** __bold2__ *ital1* _ital2_ ~~gone~~ [advisor.rs](file:///repo/src/core/advisor.rs) ",
        "[Docs](https://example.test/docs) [Plain](http://example.test/p)\n\n",
        "Evil: <script>alert(1)</script> <img src=x onerror=alert(2)> <svg onload=alert(3)> ",
        "[jslink](javascript:alert(4)) [datalink](data:text/html,<script>x</script>) [vblink](vbscript:msgbox(5)) ",
        "[mixed](JaVaScRiPt:alert(6)) [entlink](&#106;avascript:alert(7)) [tablink](java\tscript:alert(8)) ",
        "[qblink](https://a.test/\" onmouseover=\"alert(9)) [<img src=x onerror=alert(10)>](https://example.test/safe)\n\n",
        "```\"><img src=x onerror=alert(11)>\nlet safe = 1;\n```"
    );
    let html = render_md(inline);
    assert_no_xss_leaks(&html, "inv_md_3");
    assert_contains_all(
        &html,
        "<code>**not bold**</code>\x1f<code>*not italic*</code>\x1f<code>~~not strike~~</code>\x1f<code>[not](https://x.test)</code>\x1f<strong>bold1</strong>\x1f<strong>bold2</strong>\x1f<em>ital1</em>\x1f<em>ital2</em>\x1f<del>gone</del>\x1f<code>advisor.rs</code>\x1fhref=\"https://example.test/docs\"\x1fhref=\"http://example.test/p\"\x1ftarget=\"_blank\"\x1fnoopener\x1fnoreferrer\x1fjslink\x1fdatalink\x1fvblink\x1fmixed\x1fentlink\x1ftablink",
        "INV-MD-3",
    );
    assert!(
        !html.contains("href=\"file://"),
        "file:/// must render as <code> pill:\n{html}"
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, rng_seed: RngSeed::Fixed(0x5853_5350_4444_4D44), failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn inv_md_3_seeded_proptest_code_protection_and_adversarial_xss(
        tok in "[A-Za-z][A-Za-z0-9]{3,10}", label in "[A-Za-z][A-Za-z0-9]{3,10}",
        scheme in prop_oneof![Just("javascript:"), Just("JaVaScRiPt:"), Just("  javascript:"), Just("&#106;avascript:"), Just("java\tscript:"), Just("data:text/html,"), Just("DATA:text/html,"), Just("vbscript:")],
        payload in prop_oneof![
            Just("<script>alert(1)</script>"), Just("<img src=x onerror=alert(1)>"), Just("<svg/onload=alert(1)>"),
            Just("[qb](https://a.test/\" onmouseover=\"alert(1))"), Just("[<img src=x onerror=alert(1)>](https://a.test/ok)"),
            Just("\n```\"><img src=x onerror=alert(1)>\nok\n```"),
        ],
    ) {
        let md = format!("`**{tok}**` `*{tok}*` `~~{tok}~~` **{tok}** ~~{label}~~ [{label}]({scheme}alert(1)) {payload}");
        let html = render_md(&md);
        assert_no_xss_leaks(&html, "proptest xss");
        let (cb, ci, cs) = (format!("<code>**{tok}**</code>"), format!("<code>*{tok}*</code>"), format!("<code>~~{tok}~~</code>"));
        let (b, d) = (format!("<strong>{tok}</strong>"), format!("<del>{label}</del>"));
        prop_assert!(html.contains(&cb) && html.contains(&ci) && html.contains(&cs));
        prop_assert!(html.contains(&b) && html.contains(&d) && html.contains(&label));
    }
}

#[test]
fn inv_md_4_editorial_css_markdown_summaries_copy_and_flicker_free_streaming() {
    let chat = node_call(&json!({
        "op": "chat_copy",
        "messages": [
            { "role": "user", "content": "Review **raw** <script>x</script>", "created_at_utc": "2026-12-02T10:00:00Z" },
            { "role": "advisor", "content": "## Summary\n\n```rust\nlet answer = 42;\n```", "created_at_utc": "2026-12-02T10:00:05Z" },
            { "role": "system", "card_type": "run_summary", "card_id": "run-777", "content": "## Swarm Done\n\n- **Merged** 2 PRs", "created_at_utc": "2026-12-02T10:01:00Z" }
        ]
    }));
    let chat_html = chat["html"].as_str().expect("chat html");
    assert_no_xss_leaks(chat_html, "renderAdvisorChat");
    assert!(
        chat["hasMsgBtn"].as_bool() == Some(true) && chat["hasCodeBtn"].as_bool() == Some(true),
        "missing copy buttons: {chat}"
    );
    let code_ok = chat["copiedCode"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v.as_str().is_some_and(|s| s.contains("let answer = 42;")));
    let msg_ok = chat["copiedMsg"].as_array().unwrap().iter().any(|v| {
        v.as_str()
            .is_some_and(|s| s.contains("Summary") && s.contains("let answer = 42;"))
    });
    assert!(code_ok && msg_ok, "copy handlers failed: {chat}");
    assert_contains_all(
        chat_html,
        "<h2>Swarm Done</h2>\x1f<strong>Merged</strong>\x1fInspect Run Overview\x1fdata-open-run=\"run-777\"",
        "INV-MD-4 summary",
    );
    let sys_idx = chat_html.find("msg system").expect("system msg");
    assert!(
        !chat_html[sys_idx..].contains("white-space:pre-wrap"),
        "system must not use pre-wrap:\n{chat_html}"
    );

    let s = node_call(&json!({ "op": "stream_preserve" }));
    let ok = [
        "foundDetails",
        "sameAfterActivity",
        "sameAfterDelta1",
        "sameAfterDelta2",
        "hasLiveProse",
    ]
    .iter()
    .all(|k| s[*k].as_bool() == Some(true));
    assert!(ok, "streaming DOM preservation failed: {s}");
    assert_contains_all(
        s["liveProseHtml"].as_str().unwrap_or(""),
        "<h2>Findings</h2>\x1f<strong>legacy</strong>\x1fmd-code",
        "live prose",
    );
    assert_contains_all(
        s["toolListText"].as_str().unwrap_or(""),
        "read: Cargo.toml\x1fsearch: renderMarkdown\x1fread: ui/hub/js/05_advisor_chat.js",
        "tool list",
    );
}

fn assert_human_first_advisor_guidance(prompt: &str) {
    let lower = prompt.to_ascii_lowercase();
    let start = ["communication style", "chat communication", "chat style"]
        .iter()
        .filter_map(|k| lower.find(k))
        .min()
        .expect("INV-MD-5: Chat Communication Style section missing");
    let tail = &lower[start..];
    let sec = tail.find("\n## ").map_or(tail, |end| &tail[..end]);
    let has_sha = sec
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|w| w == "sha" || w == "shas")
        || sec.contains("commit hash");
    let plain = has_any(sec, "plain-english|plain english")
        && has_any(sec, "concise|takeaway")
        && has_any(sec, "human|decision-maker|decision maker");
    let avoid_raw = has_any(sec, "file path|raw path")
        && sec.contains("line number")
        && has_sha
        && has_any(sec, "unless asked|unless the user asks|avoid|don't|do not");
    let brief = sec.contains("propose_swarm_brief")
        && has_any(sec, "reserve|keep full|implementation spec|technical");
    assert!(
        plain && avoid_raw && brief,
        "INV-MD-5 style section incomplete (plain={plain}, avoid_raw={avoid_raw}, brief={brief}):\n{sec}"
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, rng_seed: RngSeed::Fixed(0x4144_5643_4841_5435), failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn inv_md_5_seeded_proptest_advisor_boot_context_human_first_style(repo_name in "[a-z][a-z0-9_-]{2,12}", has_active in any::<bool>(), run_count in 0usize..=3) {
        let runs: Vec<RunDigest> = (0..run_count).map(|i| RunDigest { run_id: format!("run-{i}"), title: format!("Task {i}"), status: "completed".to_owned(), summary: "Green".to_owned() }).collect();
        let prompt = compose_advisor_boot_context(&repo_name, &format!("/tmp/{repo_name}"), "## Global\n- Concise", "## Arch\n- Layered", &runs, has_active.then_some("Active run"));
        assert_human_first_advisor_guidance(&prompt);
    }
}
