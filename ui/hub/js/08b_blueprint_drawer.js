// =========================================================
// 4-TAB BLUEPRINT ARCHITECTURE WORKSHOP DRAWER
// =========================================================
function isBlueprintDrawerInputFocused() {
  const drawer = $('blueprint-drawer');
  const active = document.activeElement;
  if (!drawer || !active || !drawer.contains(active)) return false;
  return active.tagName === 'INPUT' || active.tagName === 'TEXTAREA' || active.tagName === 'SELECT';
}

function closeBlueprintDrawer() {
  blueprintDrawer.open = false;
  const el = $('blueprint-drawer');
  if (el) el.classList.remove('open');
}

async function openBlueprintDrawer(repoId, bpId, tab = 'spec') {
  if (!repoId || !bpId) return;
  let bp = (repoSnap && repoSnap.repo && repoSnap.repo.id === repoId)
    ? ((repoSnap.blueprints || []).find(b => b.id === bpId) || null)
    : null;
  if (!bp) {
    const bc = (boardCards || []).find(c => c.repo_id === repoId && c.id === bpId && c.blueprint);
    if (bc) bp = bc.blueprint;
  }
  if (!bp) {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/blueprints/${encodeURIComponent(bpId)}`);
    if (r && r.ok) bp = await r.json();
  }
  if (!bp) { toast('Blueprint not found.', 'err'); return; }
  blueprintDrawer = {
    open: true, repoId, repoName: resolveRepoName(repoId), id: bp.id, blueprint: bp,
    tab: normalizeBpTab(tab), editing: false, draftSpec: cloneBpSpec(bp.spec),
    saving: false, challenging: String(bp.status || '').toLowerCase() === 'challenging',
    addressing: false, locking: false, materializing: false, dismissing: false,
    forceLock: false, applyToDisk: true, commitBootstrap: false, error: ''
  };
  const el = $('blueprint-drawer');
  if (el) el.classList.add('open');
  renderBlueprintDrawer();
}

function syncOpenBlueprintDrawer(repoId, bp) {
  if (!blueprintDrawer.open || !bp || blueprintDrawer.repoId !== repoId || blueprintDrawer.id !== bp.id) return;
  blueprintDrawer.blueprint = bp;
  blueprintDrawer.challenging = String(bp.status || '').toLowerCase() === 'challenging';
  if (!blueprintDrawer.editing) blueprintDrawer.draftSpec = cloneBpSpec(bp.spec);
  if (!isBlueprintDrawerInputFocused()) renderBlueprintDrawer();
}

function handleBlueprintChallengeStateWs(ev) {
  if (!blueprintDrawer.open || !ev || blueprintDrawer.repoId !== ev.repo_id || blueprintDrawer.id !== ev.blueprint_id) return;
  blueprintDrawer.challenging = Boolean(ev.busy);
  if (blueprintDrawer.blueprint) {
    if (ev.busy) blueprintDrawer.blueprint = Object.assign({}, blueprintDrawer.blueprint, { status: 'challenging' });
    else if (blueprintDrawer.blueprint.status === 'challenging') {
      blueprintDrawer.blueprint = Object.assign({}, blueprintDrawer.blueprint, { status: 'draft' });
    }
  }
  if (ev.error) blueprintDrawer.error = String(ev.error);
  if (!isBlueprintDrawerInputFocused()) renderBlueprintDrawer();
}

function renderBpSpecTab(bp) {
  const spec = bp.spec || {};
  const canEdit = String(bp.status || '').toLowerCase() === 'draft' && !blueprintDrawer.challenging;
  if (blueprintDrawer.editing) {
    const d = blueprintDrawer.draftSpec || cloneBpSpec(spec);
    const lines = arr => (Array.isArray(arr) ? arr : []).join('\n');
    return `<div class="bp-tab-toolbar">
      <strong>Edit Blueprint Spec</strong>
      <div style="display:flex;gap:6px">
        <button type="button" class="btn sm" data-bp-edit="cancel" ${blueprintDrawer.saving ? 'disabled' : ''}>Cancel</button>
        <button type="button" class="btn primary sm" data-bp-save-spec="1" ${blueprintDrawer.saving ? 'disabled' : ''}>${blueprintDrawer.saving ? 'Saving…' : 'Save Spec'}</button>
      </div>
    </div>
    <form class="bp-edit-form" id="bp-spec-edit-form">
      <div class="bp-edit-grid">
        <div class="bp-edit-field"><div class="field-label">Title</div><input class="input" id="bp-edit-title" name="title" data-bp-field="title" value="${esc(d.title || '')}" placeholder="Blueprint title"></div>
        <div class="bp-edit-field"><div class="field-label">Summary</div><input class="input" id="bp-edit-summary" name="summary" data-bp-field="summary" value="${esc(d.summary || '')}" placeholder="One-line summary"></div>
      </div>
      <div class="bp-edit-field"><div class="field-label">Problem</div><textarea class="textarea" id="bp-edit-problem" name="problem" data-bp-field="problem" placeholder="Problem statement">${esc(d.problem || '')}</textarea></div>
      <div class="bp-edit-grid">
        <div class="bp-edit-field"><div class="field-label">Goals (one per line)</div><textarea class="textarea" id="bp-edit-goals" name="goals" data-bp-field="goals" data-bp-list="1">${esc(lines(d.goals))}</textarea></div>
        <div class="bp-edit-field"><div class="field-label">Non-Goals (one per line)</div><textarea class="textarea" id="bp-edit-non-goals" name="non_goals" data-bp-field="non_goals" data-bp-list="1">${esc(lines(d.non_goals))}</textarea></div>
      </div>
      <div class="bp-edit-field"><div class="field-label">Architecture Overview</div><textarea class="textarea" id="bp-edit-arch" name="architecture_overview" data-bp-field="architecture_overview">${esc(d.architecture_overview || '')}</textarea></div>
      <div class="bp-edit-grid">
        <div class="bp-edit-field"><div class="field-label">Contracts (one per line)</div><textarea class="textarea" id="bp-edit-contracts" name="contracts" data-bp-field="contracts" data-bp-list="1">${esc(lines(d.contracts))}</textarea></div>
        <div class="bp-edit-field"><div class="field-label">Invariants (one per line)</div><textarea class="textarea" id="bp-edit-invariants" name="invariants" data-bp-field="invariants" data-bp-list="1">${esc(lines(d.invariants))}</textarea></div>
      </div>
      <div class="bp-edit-field"><div class="field-label">Verification Plan</div><textarea class="textarea" id="bp-edit-verification" name="verification_plan" data-bp-field="verification_plan">${esc(d.verification_plan || '')}</textarea></div>
    </form>`;
  }
  const mdHtml = typeof renderMarkdown === 'function'
    ? renderMarkdown(buildBlueprintSpecMarkdown(spec))
    : `<pre>${esc(buildBlueprintSpecMarkdown(spec))}</pre>`;
  return `<div class="bp-tab-toolbar">
    <span class="pill mut">Slug: ${esc(spec.slug || '—')}</span>
    <button type="button" class="btn sm" data-bp-edit="start" ${canEdit ? '' : 'disabled'}>Edit Spec</button>
  </div>
  <div class="bp-spec-surface"><div class="prose">${mdHtml}</div></div>`;
}

function renderBpRulesTab(bp) {
  const spec = bp.spec || {};
  const rules = spec.rules || {};
  const layers = Array.isArray(rules.layers) ? rules.layers : [];
  const tomlText = renderBlueprintTomlPreview(spec);
  const posture = (String(spec.kind || '').toLowerCase() === 'greenfield' || String(rules.posture || '').toLowerCase() === 'greenfield')
    ? 'greenfield'
    : 'brownfield';
  const pills = [
    `<span class="pill acc">posture: ${esc(posture)}</span>`,
    `<span class="pill ok">tier: ${esc(rules.proof_tier || 'standard')}</span>`,
    ...(rules.domains || []).map(d => `<span class="pill mut">domain: ${esc(d)}</span>`),
    ...(rules.jigs || []).map(j => `<span class="pill mut">jig: ${esc(j)}</span>`),
    rules.architecture ? `<span class="pill mut">arch: ${esc(rules.architecture)}</span>` : '',
    rules.max_file_lines ? `<span class="pill mut">max_file_lines: ${esc(rules.max_file_lines)}</span>` : '',
    rules.max_files_per_worker ? `<span class="pill mut">max_files_per_worker: ${esc(rules.max_files_per_worker)}</span>` : ''
  ].filter(Boolean).join('');
  const layersHtml = layers.length
    ? `<div class="bp-layer-grid">${layers.map(l => `<div class="bp-layer-card">
        <div class="bp-layer-head"><strong>${esc(l.name)}</strong><span class="pill ${l.pure ? 'ok' : 'mut'}">${l.pure ? 'pure' : 'impure'}</span></div>
        <div class="bp-layer-paths">${esc((l.paths || []).join(', '))}</div>
        ${l.responsibility ? `<div style="font-size:12px;color:var(--fg-soft)">${esc(l.responsibility)}</div>` : ''}
      </div>`).join('')}</div>`
    : '<div style="font-size:12px;color:var(--mut)">No layers defined yet.</div>';
  return `<div class="bp-rules-pills">${pills}</div>
    ${layersHtml}
    <div class="bp-toml-wrap">
      <div class="bp-toml-head"><span>.swarm.toml (generated preview)</span><button type="button" class="btn sm" data-bp-copy-toml="1">Copy .swarm.toml</button></div>
      <pre class="bp-toml-pre" id="bp-toml-preview">${esc(tomlText)}</pre>
    </div>`;
}

function renderBpChallengeTab(bp) {
  const status = String(bp.status || 'draft').toLowerCase();
  const isChal = blueprintDrawer.challenging || status === 'challenging';
  const rounds = Array.isArray(bp.challenges) ? bp.challenges.slice().reverse() : [];
  const disableAct = isChal || status !== 'draft' || blueprintDrawer.addressing;
  const banner = isChal
    ? `<div class="bp-challenge-banner"><div class="bp-challenge-banner-left"><span class="bp-spinner" aria-hidden="true"></span><strong>Challenging architecture…</strong><span>Independent Reviewer model auditing this Blueprint with zero Advisor chat history.</span></div><span class="pill acc">challenging</span></div>`
    : '';
  const roundsHtml = rounds.length
    ? rounds.map(r => {
        const verdict = String(r.verdict || 'revise').toLowerCase();
        const findings = Array.isArray(r.findings) ? r.findings : [];
        const groups = ['blocker', 'major', 'minor'].map(sev => {
          const items = findings.filter(f => String((f && f.severity) || 'minor').toLowerCase() === sev);
          if (!items.length) return '';
          return `<div class="bp-finding-group"><div class="bp-finding-group-label">${sev} (${items.length})</div>${items.map(f => `<div class="bp-finding-card sev-${sev}">
              <div class="bp-finding-head"><span class="pill bp-sev-${sev}">${sev}</span>${f.category ? `<span class="pill mut">${esc(f.category)}</span>` : ''}<strong>${esc(f.title || '')}</strong></div>
              ${f.detail ? `<div>${esc(f.detail)}</div>` : ''}
              ${f.recommendation ? `<div class="bp-finding-rec"><strong>Recommendation:</strong> ${esc(f.recommendation)}</div>` : ''}
            </div>`).join('')}</div>`;
        }).filter(Boolean).join('');
        return `<div class="bp-round-card">
          <div class="bp-round-head">
            <div style="display:flex;align-items:center;gap:7px;flex-wrap:wrap"><strong>Round ${esc(r.round)}</strong><span class="pill mut">${esc(r.model || 'reviewer')}</span><span class="pill bp-verdict-${esc(verdict)}">${esc(verdict)}</span></div>
            <span style="font-size:11.5px;color:var(--mut);font-family:var(--mono)">${esc((r.created_at_utc || '').slice(0, 19).replace('T', ' '))}</span>
          </div>
          ${r.summary ? `<div style="font-size:12.5px;color:var(--fg-soft)">${esc(r.summary)}</div>` : ''}
          ${groups || '<div style="font-size:12px;color:var(--ok)">No findings reported in this round.</div>'}
        </div>`;
      }).join('')
    : '<div class="bp-round-card"><div style="font-size:12.5px;color:var(--mut)">No challenge rounds yet. Run an independent Challenge before locking this Blueprint.</div></div>';
  return `<div class="bp-tab-toolbar">
    <div style="display:flex;gap:8px;flex-wrap:wrap">
      <button type="button" class="btn primary sm" data-bp-action="challenge" ${disableAct ? 'disabled' : ''}>${isChal ? 'Challenging…' : 'Run Independent Challenge'}</button>
      <button type="button" class="btn sm" data-bp-action="address" ${disableAct ? 'disabled' : ''}>${blueprintDrawer.addressing ? 'Sending…' : 'Address Findings with Advisor'}</button>
    </div>
    <span class="pill mut">${rounds.length} round${rounds.length === 1 ? '' : 's'}</span>
  </div>${banner}${roundsHtml}`;
}

function renderBpBatchTab(bp) {
  const status = String(bp.status || 'draft').toLowerCase();
  const tickets = (bp.spec && Array.isArray(bp.spec.tickets)) ? bp.spec.tickets : [];
  const links = Array.isArray(bp.materialized_links) ? bp.materialized_links : [];
  const waves = blueprintWaveNumbers(bp);
  const canStageWaves = status === 'materialized' || links.length > 0;
  const slug = esc((bp.spec && bp.spec.slug) || 'spec');

  const wavesHtml = waves.map(w => {
    const wTickets = tickets.filter(t => Number(t.wave) === w);
    const stageBtn = canStageWaves ? `<button type="button" class="btn primary sm" data-bp-stage-wave="${w}">Stage Wave ${w} in Batch</button>` : '';
    return `<div class="bp-wave-group">
      <div class="bp-wave-head"><strong>Wave ${w} <span class="pill mut">${wTickets.length} ticket${wTickets.length === 1 ? '' : 's'}</span></strong>${stageBtn}</div>
      ${wTickets.map(tk => {
        const tierLabel = `Proof: ${tk.proof_tier || 'standard'}`;
        const modeRaw = tk.workflow_mode || 'standard';
        const modeLabel = typeof getWorkflowGuide === 'function' ? getWorkflowGuide(modeRaw).short : modeRaw;
        return `<div class="bp-ticket-card">
        <div class="bp-ticket-top">
          <div style="display:flex;align-items:center;gap:7px;flex-wrap:wrap"><span class="track-id-badge">${esc(tk.key)}</span><strong>${esc(tk.title)}</strong></div>
          <div style="display:flex;align-items:center;gap:5px;flex-wrap:wrap"><span class="pill acc">${esc(tierLabel)}</span><span class="pill mut">${esc(modeLabel)}</span></div>
        </div>
        ${tk.goal ? `<div style="font-size:12.2px;color:var(--fg-soft)">${esc(tk.goal)}</div>` : ''}
        <div class="bp-ticket-paths">Paths: ${esc((tk.owned_paths || []).join(', ') || '—')}${(tk.depends_on || []).length ? ` · Depends on: ${esc(tk.depends_on.join(', '))}` : ''}</div>
      </div>`;
      }).join('')}
    </div>`;
  }).join('');

  let gateHtml = '';
  if (status === 'draft') {
    const forceInfo = blueprintNeedsForceLock(bp);
    const lockDisabled = blueprintDrawer.locking || blueprintDrawer.challenging || (forceInfo.needs && !blueprintDrawer.forceLock);
    gateHtml = `<div class="bp-gate-box">
      <strong>Lock Blueprint</strong>
      <div style="font-size:12.2px;color:var(--fg-soft)">${forceInfo.needs ? esc(forceInfo.reason) : 'Latest Challenge passed with 0 blockers — ready to lock.'}</div>
      ${forceInfo.needs ? `<label class="bp-check-row"><input type="checkbox" id="bp-force-lock" name="force_lock" data-bp-check="forceLock" ${blueprintDrawer.forceLock ? 'checked' : ''}><span>Force lock override — I confirm locking despite unchallenged or unresolved blocker findings</span></label>` : ''}
      <div><button type="button" class="btn primary sm" data-bp-action="lock" ${lockDisabled ? 'disabled' : ''}>${blueprintDrawer.locking ? 'Locking…' : 'Lock Blueprint'}</button></div>
    </div>`;
  } else if (status === 'locked') {
    gateHtml = `<div class="bp-gate-box">
      <strong>Materialize Batch</strong>
      <label class="bp-check-row"><input type="checkbox" id="bp-apply-to-disk" name="apply_to_disk" data-bp-check="applyToDisk" ${blueprintDrawer.applyToDisk ? 'checked' : ''}><span>Apply <code>.swarm/specs/${slug}.md</code> &amp; <code>.swarm.toml</code> to disk (clean local repo)</span></label>
      <label class="bp-check-row"><input type="checkbox" id="bp-commit-bootstrap" name="commit_bootstrap" data-bp-check="commitBootstrap" ${blueprintDrawer.commitBootstrap ? 'checked' : ''} ${blueprintDrawer.applyToDisk ? '' : 'disabled'}><span>Commit bootstrap files (<code>docs(blueprint): lock ...</code>)</span></label>
      <div class="bp-pr-note">Safe default: when <code>pr_per_swarm</code> is enabled or the working tree is dirty, Materialize writes zero files to disk and embeds <code>.swarm.toml</code> &amp; <code>.swarm/specs/${slug}.md</code> into Wave 1's brief for the pull request.</div>
      <div><button type="button" class="btn primary sm" data-bp-action="materialize" ${blueprintDrawer.materializing ? 'disabled' : ''}>${blueprintDrawer.materializing ? 'Materializing…' : 'Materialize Batch'}</button></div>
    </div>`;
  } else if (status === 'materialized') {
    const applied = Array.isArray(bp.applied_files) && bp.applied_files.length
      ? `Applied files: ${bp.applied_files.join(', ')}`
      : 'Config & spec embedded in Wave 1 brief (working tree untouched).';
    gateHtml = `<div class="bp-gate-box"><strong>Materialized into ${links.length || tickets.length} Linked Briefs</strong><div style="font-size:12px;color:var(--fg-soft)">${esc(applied)}</div></div>`;
  }
  return `${gateHtml}${wavesHtml}`;
}

function renderBlueprintDrawer() {
  if (!blueprintDrawer.open || !blueprintDrawer.blueprint) return;
  const bp = blueprintDrawer.blueprint;
  const spec = bp.spec || {};
  const status = blueprintDrawer.challenging ? 'challenging' : String(bp.status || 'draft').toLowerCase();
  const tab = blueprintDrawer.tab || 'spec';

  $('bp-drawer-head').innerHTML = `<div class="bp-drawer-head-left">
      <div class="bp-drawer-title-row">
        <strong id="bp-drawer-title" style="font-size:15.5px;letter-spacing:-0.015em">${esc(spec.title || bp.id)}</strong>
        <span class="pill acc">${esc(blueprintKindLabel(spec.kind))}</span>
        <span class="pill ${blueprintStatusTone(status)}">${esc(status)}</span>
        <span class="pill mut">rev ${esc(bp.revision || 1)}</span>
      </div>
      <div style="font-size:12px;color:var(--mut)">${esc(blueprintDrawer.repoName || blueprintDrawer.repoId)} · ${esc(spec.summary || bp.id)}</div>
    </div>
    <div class="bp-drawer-head-right"><button type="button" class="btn sm" data-close-bp-drawer="1" aria-label="Close blueprint drawer">×</button></div>`;

  const tabs = [['spec', 'Spec'], ['rules', 'Rules (.swarm.toml)'], ['challenge', 'Challenge Report'], ['batch', 'Batch Plan']];
  $('bp-drawer-tabs').innerHTML = tabs.map(([k, label]) =>
    `<button type="button" class="tab-btn ${tab === k ? 'active' : ''}" data-bp-tab="${k}" role="tab" aria-selected="${tab === k ? 'true' : 'false'}">${label}</button>`
  ).join('');

  const alertEl = $('bp-drawer-alert');
  if (blueprintDrawer.error) {
    alertEl.innerHTML = `<span>${esc(blueprintDrawer.error)}</span><button type="button" class="btn sm ghost" data-bp-clear-err="1">×</button>`;
    alertEl.classList.add('show');
  } else {
    alertEl.innerHTML = '';
    alertEl.classList.remove('show');
  }

  const bodyEl = $('bp-drawer-body');
  if (tab === 'rules') bodyEl.innerHTML = renderBpRulesTab(bp);
  else if (tab === 'challenge') bodyEl.innerHTML = renderBpChallengeTab(bp);
  else if (tab === 'batch') bodyEl.innerHTML = renderBpBatchTab(bp);
  else bodyEl.innerHTML = renderBpSpecTab(bp);

  const canDismiss = status === 'draft' || status === 'locked';
  $('bp-drawer-foot').innerHTML = `${canDismiss ? `<button type="button" class="btn danger sm" data-bp-action="dismiss" ${blueprintDrawer.dismissing ? 'disabled' : ''}>${blueprintDrawer.dismissing ? 'Dismissing…' : 'Dismiss Blueprint'}</button>` : '<span></span>'}<div class="bp-drawer-foot-right"><button type="button" class="btn sm" data-close-bp-drawer="1">Close</button></div>`;
}

async function refreshAfterBlueprintMutation(repoId, bp) {
  if (repoSnap && repoSnap.repo && repoSnap.repo.id === repoId && bp && bp.id) {
    const list = Array.isArray(repoSnap.blueprints) ? repoSnap.blueprints.slice() : [];
    const idx = list.findIndex(x => x && x.id === bp.id);
    if (idx >= 0) list[idx] = bp;
    else list.unshift(bp);
    repoSnap.blueprints = list;
    if (viewMode === 'repo') { renderHeader(); renderAdvisorChat(); }
  }
  await loadBoardCards();
}

async function saveBlueprintSpecEdits() {
  const { repoId, id, draftSpec } = blueprintDrawer;
  if (!repoId || !id || !draftSpec) return;
  const spec = cloneBpSpec(draftSpec);
  const form = $('bp-spec-edit-form');
  if (form) {
    form.querySelectorAll('[data-bp-field]').forEach(el => {
      const f = el.dataset.bpField;
      spec[f] = el.dataset.bpList === '1'
        ? String(el.value || '').split('\n').map(s => s.trim()).filter(Boolean)
        : String(el.value || '').trim();
    });
  }
  blueprintDrawer.saving = true; blueprintDrawer.error = ''; renderBlueprintDrawer();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/blueprints/${encodeURIComponent(id)}`, {
      method: 'PUT', headers: { 'content-type': 'application/json' }, body: JSON.stringify(spec)
    });
    if (!r) return;
    if (r.ok) {
      const updated = await r.json();
      blueprintDrawer.blueprint = updated; blueprintDrawer.draftSpec = cloneBpSpec(updated.spec); blueprintDrawer.editing = false;
      toast('Saved Blueprint spec');
      await refreshAfterBlueprintMutation(repoId, updated);
    } else {
      blueprintDrawer.error = extractApiErrorMessage(await r.text(), `Save failed (HTTP ${r.status})`);
      toast(blueprintDrawer.error, 'err');
    }
  } finally { blueprintDrawer.saving = false; renderBlueprintDrawer(); }
}

async function challengeBlueprintFromAction(repoId, bpId) {
  if (!repoId || !bpId) return;
  const inDrawer = blueprintDrawer.open && blueprintDrawer.repoId === repoId && blueprintDrawer.id === bpId;
  if (inDrawer) blueprintDrawer.error = '';
  const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/blueprints/${encodeURIComponent(bpId)}/challenge`, { method: 'POST' });
  if (!r) return;
  if (r.ok) {
    const updated = await r.json();
    if (inDrawer) { blueprintDrawer.blueprint = updated; blueprintDrawer.challenging = true; renderBlueprintDrawer(); }
    toast('Independent Challenger started');
    await refreshAfterBlueprintMutation(repoId, updated);
  } else {
    const msg = extractApiErrorMessage(await r.text(), r.status === 409 ? 'Blueprint is already challenging (409)' : `Challenge failed (HTTP ${r.status})`);
    if (inDrawer) { blueprintDrawer.error = msg; renderBlueprintDrawer(); }
    toast(msg, 'err');
  }
}

async function addressBlueprintFindingsFromAction(repoId, bpId) {
  if (!repoId || !bpId) return;
  const inDrawer = blueprintDrawer.open && blueprintDrawer.repoId === repoId && blueprintDrawer.id === bpId;
  if (inDrawer) { blueprintDrawer.addressing = true; blueprintDrawer.error = ''; renderBlueprintDrawer(); }
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/blueprints/${encodeURIComponent(bpId)}/address-findings`, {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({})
    });
    if (!r) return;
    if (r.ok) {
      toast('Advisor addressing Challenger findings…');
      if (viewMode === 'repo' && selectedRepoId === repoId) await loadRepoState(repoId);
    } else {
      const msg = extractApiErrorMessage(await r.text(), `Address findings failed (HTTP ${r.status})`);
      if (inDrawer) blueprintDrawer.error = msg;
      toast(msg, 'err');
    }
  } finally { if (inDrawer) { blueprintDrawer.addressing = false; renderBlueprintDrawer(); } }
}

async function lockBlueprintFromDrawer() {
  const { repoId, id, blueprint } = blueprintDrawer;
  if (!repoId || !id || !blueprint) return;
  const forceInfo = blueprintNeedsForceLock(blueprint);
  if (forceInfo.needs && !blueprintDrawer.forceLock) {
    blueprintDrawer.error = 'Confirm the force-lock checkbox before locking an unchallenged or blocker-failing Blueprint.';
    renderBlueprintDrawer();
    return;
  }
  blueprintDrawer.locking = true; blueprintDrawer.error = ''; renderBlueprintDrawer();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/blueprints/${encodeURIComponent(id)}/lock`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ force: Boolean(forceInfo.needs && blueprintDrawer.forceLock) })
    });
    if (!r) return;
    if (r.ok) {
      const updated = await r.json();
      blueprintDrawer.blueprint = updated; blueprintDrawer.forceLock = false;
      toast('Blueprint locked');
      await refreshAfterBlueprintMutation(repoId, updated);
    } else {
      blueprintDrawer.error = extractApiErrorMessage(await r.text(), `Lock failed (HTTP ${r.status})`);
      toast(blueprintDrawer.error, 'err');
    }
  } finally { blueprintDrawer.locking = false; renderBlueprintDrawer(); }
}

async function materializeBlueprintFromDrawer() {
  const { repoId, id } = blueprintDrawer;
  if (!repoId || !id) return;
  const applyBox = $('bp-apply-to-disk');
  const commitBox = $('bp-commit-bootstrap');
  const applyToDisk = applyBox ? Boolean(applyBox.checked) : Boolean(blueprintDrawer.applyToDisk);
  const commitBootstrap = applyToDisk && (commitBox ? Boolean(commitBox.checked) : Boolean(blueprintDrawer.commitBootstrap));
  blueprintDrawer.materializing = true; blueprintDrawer.error = ''; renderBlueprintDrawer();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/blueprints/${encodeURIComponent(id)}/materialize`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ apply_to_disk: applyToDisk, commit_bootstrap: commitBootstrap })
    });
    if (!r) return;
    if (r.ok) {
      const res = await r.json();
      if (res && res.blueprint) blueprintDrawer.blueprint = res.blueprint;
      toast('Blueprint materialized into linked Batch briefs');
      await refreshAfterBlueprintMutation(repoId, blueprintDrawer.blueprint);
    } else {
      blueprintDrawer.error = extractApiErrorMessage(await r.text(), `Materialize failed (HTTP ${r.status})`);
      toast(blueprintDrawer.error, 'err');
    }
  } finally { blueprintDrawer.materializing = false; renderBlueprintDrawer(); }
}

async function dismissBlueprintFromDrawer() {
  const { repoId, id } = blueprintDrawer;
  if (!repoId || !id) return;
  blueprintDrawer.dismissing = true; blueprintDrawer.error = ''; renderBlueprintDrawer();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/blueprints/${encodeURIComponent(id)}/dismiss`, { method: 'POST' });
    if (!r) return;
    if (r.ok) {
      const updated = await r.json();
      closeBlueprintDrawer(); toast('Blueprint dismissed');
      await refreshAfterBlueprintMutation(repoId, updated);
    } else {
      blueprintDrawer.error = extractApiErrorMessage(await r.text(), `Dismiss failed (HTTP ${r.status})`);
      toast(blueprintDrawer.error, 'err');
    }
  } finally { blueprintDrawer.dismissing = false; if (blueprintDrawer.open) renderBlueprintDrawer(); }
}

$('blueprint-drawer').addEventListener('click', async e => {
  if (e.target === $('blueprint-drawer') || e.target.closest('[data-close-bp-drawer]')) { closeBlueprintDrawer(); return; }
  if (e.target.closest('[data-bp-clear-err]')) { blueprintDrawer.error = ''; renderBlueprintDrawer(); return; }
  const tabBtn = e.target.closest('[data-bp-tab]');
  if (tabBtn) { blueprintDrawer.tab = normalizeBpTab(tabBtn.dataset.bpTab); blueprintDrawer.editing = false; renderBlueprintDrawer(); return; }
  const editBtn = e.target.closest('[data-bp-edit]');
  if (editBtn) {
    blueprintDrawer.editing = editBtn.dataset.bpEdit === 'start';
    if (blueprintDrawer.editing && blueprintDrawer.blueprint) blueprintDrawer.draftSpec = cloneBpSpec(blueprintDrawer.blueprint.spec);
    renderBlueprintDrawer();
    return;
  }
  if (e.target.closest('[data-bp-save-spec]')) { await saveBlueprintSpecEdits(); return; }
  const copyBtn = e.target.closest('[data-bp-copy-toml]');
  if (copyBtn && blueprintDrawer.blueprint) { await copyTextToClipboard(renderBlueprintTomlPreview(blueprintDrawer.blueprint.spec)); flashCopyFeedback(copyBtn); return; }
  const stageBtn = e.target.closest('[data-bp-stage-wave]');
  if (stageBtn) {
    const wave = Number(stageBtn.dataset.bpStageWave);
    const { repoId, repoName, id } = blueprintDrawer;
    closeBlueprintDrawer();
    if (viewMode !== 'board') { setViewMode('board'); await loadBoardCards(); }
    stageBlueprintWave(repoId, repoName, id, wave);
    return;
  }
  const actBtn = e.target.closest('[data-bp-action]');
  if (actBtn) {
    const act = actBtn.dataset.bpAction;
    if (act === 'challenge') await challengeBlueprintFromAction(blueprintDrawer.repoId, blueprintDrawer.id);
    else if (act === 'address') await addressBlueprintFindingsFromAction(blueprintDrawer.repoId, blueprintDrawer.id);
    else if (act === 'lock') await lockBlueprintFromDrawer();
    else if (act === 'materialize') await materializeBlueprintFromDrawer();
    else if (act === 'dismiss') await dismissBlueprintFromDrawer();
  }
});

$('blueprint-drawer').addEventListener('input', e => {
  const field = e.target.closest('[data-bp-field]');
  if (!field || !blueprintDrawer.draftSpec) return;
  const k = field.dataset.bpField;
  blueprintDrawer.draftSpec[k] = field.dataset.bpList === '1'
    ? String(field.value || '').split('\n').map(s => s.trim()).filter(Boolean)
    : field.value;
});

$('blueprint-drawer').addEventListener('change', e => {
  const field = e.target.closest('[data-bp-field]');
  if (field && blueprintDrawer.draftSpec) {
    const k = field.dataset.bpField;
    blueprintDrawer.draftSpec[k] = field.dataset.bpList === '1'
      ? String(field.value || '').split('\n').map(s => s.trim()).filter(Boolean)
      : field.value;
    return;
  }
  const cb = e.target.closest('[data-bp-check]');
  if (!cb) return;
  const key = cb.dataset.bpCheck;
  blueprintDrawer[key] = Boolean(cb.checked);
  if (key === 'applyToDisk' && !blueprintDrawer.applyToDisk) blueprintDrawer.commitBootstrap = false;
  renderBlueprintDrawer();
});
