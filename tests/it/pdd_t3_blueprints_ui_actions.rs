//! PDD Layer 1 executable proof suite (actions & error surfacing) for Ticket T3
//! (`campaign-t3-blueprint-workshop-t3-hub-ui`):
//! - INV-T3-UI-6: Interactive Blueprint Drawer buttons emit real HTTP mutations verified via
//!   `fetchLog`: Lock force-confirmation gate (`POST .../lock` with `force: true` blocked until
//!   checked), Materialize toggles (`POST .../materialize` boolean `apply_to_disk` and
//!   `commit_bootstrap` both track their checkboxes), Run Independent Challenge
//!   (`POST .../challenge`), and Edit Spec + Save (`PUT .../blueprints/bp-1` carrying the edit).
//! - INV-T3-UI-7: Dual-assertion error surfacing (never swallowed silently):
//!   - `POST /api/repos/create` returning `400 {"error":"directory not empty"}` surfaces that
//!     error text visibly in `#new-project-form` and leaves `selectedRepoId` unchanged.
//!   - `POST .../challenge` returning `409` surfaces a visible busy / already-challenging message
//!     in `#blueprint-drawer`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite diagnostics"
)]

use crate::pdd_t3_blueprints_ui::{SAMPLE_BP_JSON, assert_true, low, run_node_scenario};
use serde_json::{Value, json};

#[test]
fn inv_t3_ui_6_drawer_action_buttons_emit_expected_http_requests() {
    let scenario = format!(
        r#"
const bp = {SAMPLE_BP_JSON};
out.hasOpenFn = typeof ctx.openBlueprintDrawer === 'function';
if (out.hasOpenFn) {{
  ctx.__bp = bp;
  fetchHandler = async rec => {{
    if (rec.url.includes('/blueprints/bp-1/materialize')) return {{ ok:true, status:200, json:async()=>({{ blueprint:ctx.__bp, briefs:[], links:[], applied_files:[], embedded_in_wave1:false }}), text:async()=>'{{}}' }};
    if (rec.url.includes('/blueprints/bp-1')) return {{ ok:true, status:200, json:async()=>ctx.__bp, text:async()=>JSON.stringify(ctx.__bp) }};
    if (rec.url === '/api/board') return {{ ok:true, status:200, json:async()=>({{ cards:[] }}), text:async()=>'{{}}' }};
    if (rec.url === '/api/repos') return {{ ok:true, status:200, json:async()=>({{ repos:[{{ id:'repo-1', name:'demo', attention:{{}} }}] }}), text:async()=>'{{}}' }};
    if (rec.url.includes('/state')) return {{ ok:true, status:200, json:async()=>({{ repo:{{ id:'repo-1', name:'demo' }}, attention:{{}}, messages:[], interviews:[], briefs:[], blueprints:[ctx.__bp], blueprint_links:[], runs:[], repo_memory:'', user_memory:'' }}), text:async()=>'{{}}' }};
    return {{ ok:true, status:200, json:async()=>({{}}), text:async()=>'{{}}' }};
  }};
  run(`selectedRepoId='repo-1';repos=[{{id:'repo-1',name:'demo',attention:{{}}}}];repoSnap={{repo:{{id:'repo-1',name:'demo'}},blueprints:[__bp],blueprint_links:[],briefs:[],interviews:[],messages:[],attention:{{}}}};`);
  const drawer = doc.getElementById('blueprint-drawer');
  const isTabBtn = b => b.hasAttribute('data-bp-tab') || b.hasAttribute('data-tab') || b.getAttribute('role') === 'tab' || b.classList.contains('tab-btn');
  const findTab = re => {{
    const skip = /^(run |edit |save |copy|close|dismiss|lock |materialize |stage |address )/i;
    const btns = drawer.querySelectorAll('button');
    return btns.find(b => isTabBtn(b) && re.test(b.textContent))
      || btns.find(b => !skip.test(b.textContent.trim()) && re.test(b.textContent));
  }};
  const findActionBtn = re => drawer.querySelectorAll('button').find(b => !isTabBtn(b) && re.test(b.textContent));
  const openTab = async (status, tabHint, tabRe) => {{
    ctx.__bp = {{ ...bp, status }};
    run(`repoSnap.blueprints=[__bp];`);
    await ctx.openBlueprintDrawer('repo-1', 'bp-1', tabHint);
    const t = findTab(tabRe);
    if (t) await dispatch(t, 'click');
  }};
  const toggleBox = async el => {{ await dispatch(el, 'click'); await dispatch(el, 'change'); }};
  const findCheckbox = (re, fallbackIdx) => {{
    const boxes = drawer.querySelectorAll('input[type="checkbox"]');
    const labelOf = el => {{
      const p = el.closest('label') || el.parentNode;
      return `${{el.id}} ${{el.name}} ${{JSON.stringify(Object.fromEntries(el.attrs))}} ${{p ? p.textContent : ''}}`;
    }};
    return boxes.find(b => re.test(labelOf(b))) || boxes[fallbackIdx] || null;
  }};

  // 1. Draft blueprint with blocker: Lock without force box sends NO force:true POST;
  //    ticking box and clicking Lock sends exactly 1 POST .../lock with force===true.
  await openTab('draft', 'batch', /batch|plan/i);
  fetchLog.length = 0;
  const lockBtn1 = findActionBtn(/lock/i);
  out.hasLockBtn = Boolean(lockBtn1);
  if (lockBtn1) await dispatch(lockBtn1, 'click');
  out.lockCallsBefore = fetchLog.filter(r => r.method === 'POST' && r.url.endsWith('/blueprints/bp-1/lock'));

  const forceBox = findCheckbox(/force|blocker|confirm|override|lock/i, 0);
  out.hasForceBox = Boolean(forceBox);
  if (forceBox && !forceBox.checked) await toggleBox(forceBox);
  fetchLog.length = 0;
  const lockBtn2 = findActionBtn(/lock/i);
  if (lockBtn2) await dispatch(lockBtn2, 'click');
  out.lockCallsAfter = fetchLog.filter(r => r.method === 'POST' && r.url.endsWith('/blueprints/bp-1/lock'));

  // 2. Locked blueprint: Materialize sends boolean apply_to_disk & commit_bootstrap following toggles.
  const runMat = async (flipApply, ensureApplyTrue, flipCommit) => {{
    await openTab('locked', 'batch', /batch|plan/i);
    let applyBox = findCheckbox(/apply|disk/i, 0);
    if (applyBox && flipApply) await toggleBox(applyBox);
    if (applyBox && ensureApplyTrue && !applyBox.checked) await toggleBox(applyBox);
    let commitBox = findCheckbox(/commit|bootstrap/i, 1);
    if (commitBox && flipCommit) await toggleBox(commitBox);
    fetchLog.length = 0;
    const matBtn = findActionBtn(/materialize/i);
    if (matBtn) await dispatch(matBtn, 'click');
    const req = fetchLog.find(r => r.method === 'POST' && r.url.endsWith('/blueprints/bp-1/materialize'));
    return req ? JSON.parse(req.body || '{{}}') : null;
  }};
  out.matDefault = await runMat(false, false, false);
  out.matFlipApply = await runMat(true, false, false);
  out.matCommitBase = await runMat(false, true, false);
  out.matCommitFlipped = await runMat(false, true, true);

  // 3. Challenge Report tab: Run Independent Challenge emits POST .../challenge.
  await openTab('draft', 'challenge', /challenge/i);
  fetchLog.length = 0;
  const chalBtn = findActionBtn(/challenge/i);
  out.hasChalBtn = Boolean(chalBtn);
  if (chalBtn) await dispatch(chalBtn, 'click');
  out.chalCalls = fetchLog.filter(r => r.method === 'POST' && r.url.endsWith('/blueprints/bp-1/challenge'));

  // 4. Spec tab: Edit Spec -> mutate a field -> Save emits PUT .../blueprints/bp-1 with edited value.
  await openTab('draft', 'spec', /spec/i);
  const editBtn = findActionBtn(/edit/i);
  out.hasEditBtn = Boolean(editBtn);
  if (editBtn) await dispatch(editBtn, 'click');
  const fields = drawer.querySelectorAll('textarea, input');
  const targetField = fields.find(f => /problem|summary|title/i.test(`${{f.id}} ${{f.name}} ${{f.placeholder}}`)) || fields[0];
  out.hasEditField = Boolean(targetField);
  if (targetField) {{
    targetField.value = 'Edited double-entry problem statement';
    await dispatch(targetField, 'input');
    await dispatch(targetField, 'change');
  }}
  fetchLog.length = 0;
  const saveBtn = findActionBtn(/save/i);
  out.hasSaveBtn = Boolean(saveBtn);
  if (saveBtn) await dispatch(saveBtn, 'click');
  out.putCalls = fetchLog.filter(r => r.method === 'PUT' && r.url.endsWith('/blueprints/bp-1'));
}}
"#
    );
    let out = run_node_scenario(&scenario);
    assert_true(
        &out,
        "hasOpenFn|hasLockBtn|hasForceBox|hasChalBtn|hasEditBtn|hasEditField|hasSaveBtn",
    );

    // 1. Lock force-confirmation gate.
    let before_force = out["lockCallsBefore"].as_array().unwrap().iter().any(|r| {
        serde_json::from_str::<Value>(r["body"].as_str().unwrap_or("{}"))
            .is_ok_and(|b| b["force"] == json!(true))
    });
    assert!(
        !before_force,
        "Lock without force checkbox must NOT send POST .../lock with force:true, got {}",
        out["lockCallsBefore"]
    );
    let after_calls = out["lockCallsAfter"].as_array().unwrap();
    assert_eq!(
        after_calls.len(),
        1,
        "Lock after ticking force box must send exactly 1 POST .../lock, got {after_calls:?}"
    );
    let lock_body: Value =
        serde_json::from_str(after_calls[0]["body"].as_str().unwrap_or("{}")).unwrap();
    assert_eq!(
        lock_body["force"],
        json!(true),
        "POST .../lock body must have force===true, got {lock_body}"
    );

    // 2. Materialize boolean toggles.
    let (m1, m2) = (&out["matDefault"], &out["matFlipApply"]);
    assert!(
        m1["apply_to_disk"].is_boolean() && m1["commit_bootstrap"].is_boolean(),
        "POST .../materialize body must carry boolean apply_to_disk and commit_bootstrap, got {m1}"
    );
    assert_eq!(
        m2["apply_to_disk"].as_bool(),
        Some(!m1["apply_to_disk"].as_bool().unwrap()),
        "flipping apply_to_disk checkbox must flip POST body: default={m1}, flipped={m2}"
    );
    let (mc1, mc2) = (&out["matCommitBase"], &out["matCommitFlipped"]);
    assert!(
        mc1["commit_bootstrap"].is_boolean() && mc2["commit_bootstrap"].is_boolean(),
        "commit_bootstrap must be boolean: base={mc1}, flipped={mc2}"
    );
    assert_eq!(
        mc2["commit_bootstrap"].as_bool(),
        Some(!mc1["commit_bootstrap"].as_bool().unwrap()),
        "flipping commit_bootstrap checkbox must flip POST body: base={mc1}, flipped={mc2}"
    );

    // 3. Run Independent Challenge.
    assert!(
        !out["chalCalls"].as_array().unwrap().is_empty(),
        "Run Independent Challenge must POST .../blueprints/bp-1/challenge"
    );

    // 4. Edit Spec + Save -> PUT .../blueprints/bp-1 carrying the edited value.
    let put_calls = out["putCalls"].as_array().unwrap();
    assert!(
        !put_calls.is_empty(),
        "Save after Edit Spec must emit PUT .../blueprints/bp-1"
    );
    let put_body = put_calls[0]["body"].as_str().unwrap_or("");
    assert!(
        put_body.contains("Edited double-entry problem statement"),
        "PUT .../blueprints/bp-1 body must contain edited field value, got:\n{put_body}"
    );
}

#[test]
fn inv_t3_ui_7_errors_surfaced_visibly_never_swallowed() {
    let scenario = format!(
        r"
const bp = {SAMPLE_BP_JSON};
out.hasOpenFn = typeof ctx.openBlueprintDrawer === 'function';
if (out.hasOpenFn) {{
  ctx.__bp = bp;
  fetchHandler = async rec => {{
    if (rec.url === '/api/repos/create' && rec.method === 'POST') {{
      return {{ ok:false, status:400, text:async()=>JSON.stringify({{ error:'directory not empty' }}), json:async()=>({{ error:'directory not empty' }}) }};
    }}
    if (rec.url.endsWith('/blueprints/bp-1/challenge') && rec.method === 'POST') {{
      return {{ ok:false, status:409, text:async()=>'blueprint bp-1 is currently being challenged', json:async()=>({{ error:'blueprint bp-1 is currently being challenged' }}) }};
    }}
    if (rec.url.includes('/blueprints/bp-1')) return {{ ok:true, status:200, json:async()=>ctx.__bp, text:async()=>JSON.stringify(ctx.__bp) }};
    return {{ ok:true, status:200, json:async()=>({{}}), text:async()=>'{{}}' }};
  }};
  run(`selectedRepoId='repo-1';viewMode='board';repos=[{{id:'repo-1',name:'demo',attention:{{}}}}];repoSnap={{repo:{{id:'repo-1',name:'demo'}},blueprints:[__bp],blueprint_links:[],briefs:[],interviews:[],messages:[],attention:{{}}}};`);

  // 1. /api/repos/create returns 400 -> error visible in #new-project-form and selectedRepoId unchanged.
  const form = doc.getElementById('new-project-form');
  out.hasNewForm = Boolean(form);
  if (form) {{
    const ins = form.querySelectorAll('input');
    const nameIn = ins.find(i => /name/i.test(i.id+' '+i.name+' '+i.placeholder)) || ins[0];
    const pathIn = ins.find(i => i !== nameIn && /path|dir|folder/i.test(i.id+' '+i.name+' '+i.placeholder)) || ins[1] || ins[0];
    if (nameIn) nameIn.value = 'existing-app';
    if (pathIn) pathIn.value = '/tmp/occupied';
    await dispatch(form, 'submit');
    out.formHtmlAfterErr = form.innerHTML;
    out.repoAfterErr = run(`selectedRepoId`);
  }}

  // 2. POST .../challenge returns 409 -> visible busy/already-challenging message in #blueprint-drawer.
  await ctx.openBlueprintDrawer('repo-1', 'bp-1', 'challenge');
  const drawer = doc.getElementById('blueprint-drawer');
  const isTabBtn = b => b.hasAttribute('data-bp-tab') || b.hasAttribute('data-tab') || b.getAttribute('role') === 'tab' || b.classList.contains('tab-btn');
  const chalTab = drawer.querySelectorAll('button').find(b => isTabBtn(b) && /challenge/i.test(b.textContent));
  if (chalTab) await dispatch(chalTab, 'click');
  const chalBtn = drawer.querySelectorAll('button').find(b => !isTabBtn(b) && /challenge/i.test(b.textContent));
  out.hasChalBtn = Boolean(chalBtn);
  if (chalBtn) await dispatch(chalBtn, 'click');
  out.drawerAfter409 = drawer.innerHTML;
}}"
    );
    let out = run_node_scenario(&scenario);
    assert_true(&out, "hasOpenFn|hasNewForm|hasChalBtn");
    assert_eq!(
        out["repoAfterErr"],
        json!("repo-1"),
        "selectedRepoId must remain unchanged after /api/repos/create 400 error"
    );
    let form_err = low(&out, "formHtmlAfterErr");
    assert!(
        form_err.contains("directory not empty"),
        "#new-project-form must visibly show 400 error text 'directory not empty', got:\n{form_err}"
    );
    let drawer_409 = low(&out, "drawerAfter409");
    assert!(
        drawer_409.contains("already challenging")
            || drawer_409.contains("currently being challenged")
            || drawer_409.contains("busy")
            || drawer_409.contains("in progress")
            || drawer_409.contains("409"),
        "#blueprint-drawer must visibly show busy/already-challenging message on 409, got:\n{drawer_409}"
    );
}
