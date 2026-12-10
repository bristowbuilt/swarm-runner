// =========================================================
// IN-BOARD BRIEF PREVIEW & REVISION DRAWER + INTERVIEW DRAWER
// =========================================================
function isRepoAdvisorBusy(repoId) {
  if (!repoId) return false;
  const entry = repos.find(r => r.id === repoId);
  if (entry && entry.attention && entry.attention.advisor_busy) return true;
  if (repoSnap && repoSnap.repo && repoSnap.repo.id === repoId && repoSnap.attention && repoSnap.attention.advisor_busy) {
    return true;
  }
  return false;
}

function resolveRepoName(repoId) {
  const fromBoard = boardCards.find(c => c.repo_id === repoId);
  if (fromBoard && fromBoard.repo_name) return fromBoard.repo_name;
  const fromRepos = repos.find(r => r.id === repoId);
  if (fromRepos && fromRepos.name) return fromRepos.name;
  if (repoSnap && repoSnap.repo && repoSnap.repo.id === repoId) return repoSnap.repo.name;
  return repoId || '';
}

function closePlanDrawer() {
  planDrawer.open = false;
  const el = $('plan-drawer');
  if (el) el.classList.remove('open');
}

async function openPlanBriefDrawer(repoId, briefId, briefObj = null) {
  if (!repoId || !briefId) return;
  let brief = briefObj;
  if (!brief) {
    const card = boardCards.find(c => c.repo_id === repoId && c.id === briefId && c.brief);
    if (card) brief = card.brief;
  }
  if (!brief && repoSnap && repoSnap.repo && repoSnap.repo.id === repoId) {
    brief = (repoSnap.briefs || []).find(b => b.id === briefId) || null;
  }
  if (!brief) {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/state`);
    if (r && r.ok) {
      const snap = await r.json();
      brief = (snap.briefs || []).find(b => b.id === briefId) || null;
    }
  }
  if (!brief) {
    toast('Brief not found or already closed.', 'err');
    return;
  }
  getBriefDraft(brief);
  planDrawer = {
    open: true,
    kind: 'brief',
    repoId,
    repoName: resolveRepoName(repoId),
    id: brief.id,
    brief,
    interview: null,
    mode: 'preview',
    saving: false,
    launching: false,
    dismissing: false,
    revising: isRepoAdvisorBusy(repoId),
    reviseStatus: isRepoAdvisorBusy(repoId) ? 'Revising with Advisor…' : '',
    reviseFeedback: ''
  };
  $('plan-drawer').classList.add('open');
  renderPlanDrawer();
}

async function openPlanInterviewDrawer(repoId, cardId, cardObj = null) {
  if (!repoId || !cardId) return;
  let card = cardObj;
  if (!card) {
    const bc = boardCards.find(c => c.repo_id === repoId && c.id === cardId && c.interview);
    if (bc) card = bc.interview;
  }
  if (!card && repoSnap && repoSnap.repo && repoSnap.repo.id === repoId) {
    card = (repoSnap.interviews || []).find(c => c.id === cardId) || null;
  }
  if (!card) {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/state`);
    if (r && r.ok) {
      const snap = await r.json();
      card = (snap.interviews || []).find(c => c.id === cardId) || null;
    }
  }
  if (!card) {
    toast('Interview card not found or already answered.', 'err');
    return;
  }
  getInterviewDraft(card);
  planDrawer = {
    open: true,
    kind: 'interview',
    repoId,
    repoName: resolveRepoName(repoId),
    id: card.id,
    brief: null,
    interview: card,
    mode: 'preview',
    saving: false,
    launching: false,
    dismissing: false,
    revising: false,
    reviseStatus: '',
    reviseFeedback: ''
  };
  $('plan-drawer').classList.add('open');
  renderPlanDrawer();
}

function syncOpenPlanDrawerFromBoard() {
  if (!planDrawer.open || !planDrawer.repoId || !planDrawer.id) return;
  if (planDrawer.kind === 'brief') {
    const bc = boardCards.find(c => c.repo_id === planDrawer.repoId && c.id === planDrawer.id && c.brief);
    if (bc && bc.brief) {
      planDrawer.brief = bc.brief;
      if (!briefDrafts[bc.brief.id] || !briefDrafts[bc.brief.id].dirty) {
        resetBriefDraftFromServer(bc.brief);
      }
      const activeEl = document.activeElement;
      if (!(activeEl && $('plan-drawer').contains(activeEl) && (activeEl.tagName === 'INPUT' || activeEl.tagName === 'TEXTAREA' || activeEl.tagName === 'SELECT'))) {
        renderPlanDrawer();
      }
    }
  } else if (planDrawer.kind === 'interview') {
    const bc = boardCards.find(c => c.repo_id === planDrawer.repoId && c.id === planDrawer.id && c.interview);
    if (bc && bc.interview) {
      planDrawer.interview = bc.interview;
    }
  }
}

function patchPlanReviseBanner() {
  const stepEl = $('plan-revise-step');
  if (stepEl) {
    stepEl.textContent = planDrawer.reviseStatus || 'Working…';
  }
}

function renderPlanDrawer() {
  if (!planDrawer.open) return;
  const headEl = $('plan-drawer-head');
  const bodyEl = $('plan-drawer-body');
  const reviseBar = $('plan-revise-bar');
  const footEl = $('plan-drawer-foot');
  const busy = Boolean(planDrawer.revising || isRepoAdvisorBusy(planDrawer.repoId));
  const actionLocked = busy || planDrawer.saving || planDrawer.launching || planDrawer.dismissing;

  if (planDrawer.kind === 'brief' && planDrawer.brief) {
    const brief = planDrawer.brief;
    const draft = getBriefDraft(brief);
    const tier = typeof normalizeProofTier === 'function' ? normalizeProofTier(draft.proof_tier || brief.proof_tier) : (draft.proof_tier || brief.proof_tier || 'standard');
    const mode = draft.workflow_mode || brief.workflow_mode || 'standard';
    const decs = Array.isArray(draft.locked_decisions) ? draft.locked_decisions : [];
    const tierShort = typeof getPddGuide === 'function' ? getPddGuide(tier).short : tier;
    const modeShort = typeof getWorkflowGuide === 'function' ? getWorkflowGuide(mode).short : mode;

    headEl.innerHTML = `
      <div class="plan-drawer-head-left">
        <strong id="plan-drawer-title" style="font-size:15px;letter-spacing:-0.015em">Brief Preview</strong>
        <span class="pill acc">${esc(planDrawer.repoName || planDrawer.repoId)}</span>
        <span class="pill mut">${esc(modeShort)}</span>
        <span class="pill ok">${esc(tierShort)}</span>
        ${draft.dirty ? '<span class="pill warn">unsaved</span>' : ''}
      </div>
      <div class="plan-drawer-head-right">
        <button type="button" class="btn sm ghost" data-open-advisor-chat="${esc(planDrawer.repoId)}">Open Advisor Chat →</button>
        <button type="button" class="btn sm" data-close-plan-drawer="1" aria-label="Close brief drawer">×</button>
      </div>`;

    const revisingBanner = busy
      ? `<div class="plan-revise-banner" id="plan-revise-banner">
           <div class="plan-revise-banner-left">
             <span class="dot acc pulse"></span>
             <strong>Revising with Advisor…</strong>
             <span class="plan-revise-step" id="plan-revise-step">${esc(planDrawer.reviseStatus || 'Inspecting repo and updating brief in place…')}</span>
           </div>
           <span class="pill acc">revising</span>
         </div>`
      : '';

    const tierOpts = (typeof PROOF_TIER_PRESETS !== 'undefined' ? PROOF_TIER_PRESETS : ['fast', 'standard', 'formal'])
      .map(t => `<option value="${t}" ${tier === t ? 'selected' : ''}>${esc(typeof getPddGuide === 'function' ? getPddGuide(t).label : t)}</option>`)
      .join('');
    const modeOpts = ['standard', 'design_iteration', 'quick_fix']
      .map(m => `<option value="${m}" ${mode === m ? 'selected' : ''}>${esc(typeof getWorkflowGuide === 'function' ? getWorkflowGuide(m).label : m)}</option>`)
      .join('');
    const explainerHtml = typeof renderPddExplainerBox === 'function' ? renderPddExplainerBox(tier, mode) : '';

    const goalContent = planDrawer.mode === 'edit'
      ? `<textarea class="textarea plan-goal-editor" data-brief-field="goal" data-brief-for="${esc(brief.id)}" ${busy ? 'disabled' : ''}>${esc(draft.goal)}</textarea>`
      : `<div class="plan-md-preview"><div class="prose">${renderMarkdown(draft.goal)}</div></div>`;

    const decisionsHtml = planDrawer.mode === 'edit'
      ? `<div class="plan-decisions-box">
           <div class="field-label">Locked Decisions (${decs.length})</div>
           ${decs.map((dec, idx) => `
             <div class="decision-edit-row">
               <input class="input" data-decision-idx="${idx}" data-brief-for="${esc(brief.id)}" value="${esc(dec)}" ${busy ? 'disabled' : ''}>
               <button type="button" class="btn sm ghost" data-remove-decision="${idx}" data-brief-for="${esc(brief.id)}" title="Remove decision" ${busy ? 'disabled' : ''}>×</button>
             </div>`).join('')}
           <div class="decision-edit-row">
             <input class="input" id="plan-add-decision-input" placeholder="Add a locked decision…" ${busy ? 'disabled' : ''}>
             <button type="button" class="btn sm" id="plan-add-decision-btn" ${busy ? 'disabled' : ''}>+ Add</button>
           </div>
         </div>`
      : `<div class="plan-decisions-box">
           <div style="display:flex;align-items:center;justify-content:space-between;gap:8px">
             <div class="field-label" style="margin:0">Locked Decisions (${decs.length})</div>
             <button type="button" class="btn sm ghost" data-brief-mode="edit" ${busy ? 'disabled' : ''}>Edit</button>
           </div>
           ${decs.length
             ? `<ul class="decision-list">${decs.map(item => `<li>${esc(item)}</li>`).join('')}</ul>`
             : '<div style="font-size:12px;color:var(--mut)">No locked decisions recorded yet.</div>'}
         </div>`;

    bodyEl.innerHTML = `
      ${revisingBanner}
      <div>
        <div class="field-label">Title</div>
        <input class="input" data-brief-field="title" data-brief-for="${esc(brief.id)}" value="${esc(draft.title)}" ${busy ? 'disabled' : ''}>
      </div>
      <div class="plan-brief-meta-grid">
        <div>
          <div class="field-label">Workflow Style</div>
          <select class="select" data-brief-field="workflow_mode" data-brief-for="${esc(brief.id)}" ${busy ? 'disabled' : ''}>${modeOpts}</select>
        </div>
        <div>
          <div class="field-label">Verification Preset</div>
          <select class="select" data-brief-field="proof_tier" data-brief-for="${esc(brief.id)}" ${busy ? 'disabled' : ''}>${tierOpts}</select>
        </div>
      </div>
      ${explainerHtml}
      <div>
        <div class="plan-goal-head">
          <div class="field-label" style="margin:0">Self-Contained Swarm Brief</div>
          <div class="seg-toggle" role="tablist" aria-label="Brief goal view mode">
            <button type="button" class="btn sm ${planDrawer.mode === 'preview' ? 'active' : ''}" data-brief-mode="preview">Preview</button>
            <button type="button" class="btn sm ${planDrawer.mode === 'edit' ? 'active' : ''}" data-brief-mode="edit">Edit</button>
          </div>
        </div>
        ${goalContent}
      </div>
      ${decisionsHtml}`;

    reviseBar.style.display = 'block';
    reviseBar.innerHTML = `
      <form class="plan-revise-form" id="plan-revise-form">
        <input class="input" id="plan-revise-input" value="${esc(planDrawer.reviseFeedback || '')}" placeholder="Ask Advisor to revise this brief in place (e.g. tighten scope, switch to formal tier)…" ${busy ? 'disabled' : ''}>
        <button type="submit" class="btn primary" id="plan-revise-btn" ${actionLocked ? 'disabled' : ''}>${busy ? 'Revising…' : 'Ask Advisor to Revise'}</button>
      </form>`;

    footEl.innerHTML = `
      <button type="button" class="btn danger sm" data-dismiss-brief="${esc(brief.id)}" ${actionLocked ? 'disabled' : ''}>${planDrawer.dismissing ? 'Dismissing…' : 'Dismiss'}</button>
      <div class="plan-drawer-foot-right">
        <button type="button" class="btn" data-save-brief="${esc(brief.id)}" ${actionLocked ? 'disabled' : ''}>${planDrawer.saving ? 'Saving…' : 'Save Edits'}</button>
        <button type="button" class="btn primary" data-launch-brief="${esc(brief.id)}" ${actionLocked ? 'disabled' : ''}>${planDrawer.launching ? 'Launching…' : 'Launch Swarm'}</button>
      </div>`;
    return;
  }

  if (planDrawer.kind === 'interview' && planDrawer.interview) {
    const card = planDrawer.interview;
    const draft = getInterviewDraft(card);

    headEl.innerHTML = `
      <div class="plan-drawer-head-left">
        <strong id="plan-drawer-title" style="font-size:15px;letter-spacing:-0.015em">${esc(card.title)}</strong>
        <span class="pill acc">${esc(planDrawer.repoName || planDrawer.repoId)}</span>
        <span class="pill mut">${esc(card.id)}</span>
        <span class="pill warn">interview</span>
      </div>
      <div class="plan-drawer-head-right">
        <button type="button" class="btn sm ghost" data-open-advisor-chat="${esc(planDrawer.repoId)}">Open Advisor Chat →</button>
        <button type="button" class="btn sm" data-close-plan-drawer="1" aria-label="Close interview drawer">×</button>
      </div>`;

    const qs = (card.questions || []).map((q, idx) => {
      const qd = draft[q.id] || { selected: [], custom_note: '' };
      const opts = (q.options || []).map(o => {
        const sel = qd.selected.includes(o.label);
        return `<button type="button" class="opt-chip ${sel ? 'selected' : ''}"
          data-int-opt="${esc(card.id)}" data-qid="${esc(q.id)}" data-multi="${q.multi_select ? '1' : '0'}" data-label="${esc(o.label)}">
          <span>${esc(o.label)}</span>${o.recommended ? '<span class="opt-rec">Recommended</span>' : ''}
        </button>`;
      }).join('');
      return `<div class="q-block">
        <div class="q-prompt">${idx + 1}. ${esc(q.prompt)}</div>
        <div class="q-opts">${opts}</div>
        <input class="input" placeholder="Other / custom note (optional)" value="${esc(qd.custom_note || '')}" data-int-note="${esc(card.id)}" data-qid="${esc(q.id)}">
      </div>`;
    }).join('');

    bodyEl.innerHTML = qs;
    reviseBar.style.display = 'none';
    reviseBar.innerHTML = '';
    footEl.innerHTML = `
      <button type="button" class="btn danger sm" data-dismiss-interview="${esc(card.id)}" ${actionLocked ? 'disabled' : ''}>${planDrawer.dismissing ? 'Dismissing…' : 'Dismiss'}</button>
      <div class="plan-drawer-foot-right">
        <button type="button" class="btn" data-recommend-interview="${esc(card.id)}" ${actionLocked ? 'disabled' : ''}>Use Recommended</button>
        <button type="button" class="btn primary" data-submit-interview="${esc(card.id)}" ${actionLocked ? 'disabled' : ''}>Submit Answers</button>
      </div>`;
  }
}

async function savePlanBriefEdits(repoId, briefId, { silent = false } = {}) {
  const draft = briefDrafts[briefId];
  if (!repoId || !briefId || !draft) return false;
  const title = String(draft.title || '').trim();
  const goal = String(draft.goal || '').trim();
  if (!title) { toast('Brief title cannot be empty.', 'err'); return false; }
  if (!goal) { toast('Brief goal cannot be empty.', 'err'); return false; }
  const cleanDecisions = (draft.locked_decisions || []).map(s => String(s || '').trim()).filter(Boolean);
  planDrawer.saving = true;
  if (planDrawer.open) renderPlanDrawer();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/briefs/${encodeURIComponent(briefId)}`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        title,
        goal,
        locked_decisions: cleanDecisions,
        proof_tier: typeof normalizeProofTier === 'function' ? normalizeProofTier(draft.proof_tier) : (draft.proof_tier || 'standard'),
        workflow_mode: draft.workflow_mode || 'standard'
      })
    });
    if (!r) return false;
    if (r.ok) {
      const updated = await r.json();
      resetBriefDraftFromServer(updated);
      if (planDrawer.open && planDrawer.id === briefId) {
        planDrawer.brief = updated;
      }
      if (!silent) toast('Saved brief edits');
      await loadBoardCards();
      if (viewMode === 'repo' && selectedRepoId === repoId) await loadRepoState(repoId);
      return true;
    }
    toast((await r.text()).trim() || `Save failed (HTTP ${r.status})`, 'err');
    return false;
  } finally {
    planDrawer.saving = false;
    if (planDrawer.open) renderPlanDrawer();
  }
}

async function revisePlanBriefWithAdvisor(repoId, briefId, rawFeedback) {
  const feedback = String(rawFeedback || '').trim();
  if (!feedback) {
    toast('Describe what you want the Advisor to revise.', 'err');
    return;
  }
  planDrawer.revising = true;
  planDrawer.reviseStatus = 'Revising with Advisor…';
  planDrawer.reviseFeedback = '';
  renderPlanDrawer();
  const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/briefs/${encodeURIComponent(briefId)}/revise`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ feedback })
  });
  if (!r) {
    planDrawer.revising = false;
    planDrawer.reviseFeedback = feedback;
    renderPlanDrawer();
    return;
  }
  if (r.ok) {
    toast('Advisor revising brief in place…');
  } else {
    planDrawer.revising = false;
    planDrawer.reviseStatus = '';
    planDrawer.reviseFeedback = feedback;
    renderPlanDrawer();
    toast((await r.text()).trim() || `Revision failed (HTTP ${r.status})`, 'err');
  }
}

async function launchBriefFromAction(repoId, briefId) {
  if (!repoId || !briefId) return;
  const draft = briefDrafts[briefId];
  if (draft && draft.dirty) {
    const saved = await savePlanBriefEdits(repoId, briefId, { silent: true });
    if (!saved) return;
  }
  planDrawer.launching = true;
  if (planDrawer.open) renderPlanDrawer();
  try {
    const d = briefDrafts[briefId] || {};
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/briefs/${encodeURIComponent(briefId)}/launch`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        title: d.title,
        goal: d.goal,
        proof_tier: d.proof_tier ? (typeof normalizeProofTier === 'function' ? normalizeProofTier(d.proof_tier) : d.proof_tier) : undefined,
        workflow_mode: d.workflow_mode
      })
    });
    if (!r) return;
    if (r.ok) {
      const run = await r.json();
      delete briefDrafts[briefId];
      closePlanDrawer();
      toast(`Launched swarm ${run.run_id}`);
      const reposResp = await apiFetch('/api/repos');
      if (reposResp && reposResp.ok) {
        repos = (await reposResp.json()).repos || [];
        renderRepos();
      }
      await loadBoardCards();
      selectedRepoId = repoId;
      selectedRunId = run.run_id;
      setViewMode('repo');
      await loadRepoState(repoId, { forceRunId: run.run_id, forceTab: 'overview' });
    } else {
      toast((await r.text()).trim() || `Launch failed (HTTP ${r.status})`, 'err');
    }
  } finally {
    planDrawer.launching = false;
    if (planDrawer.open) renderPlanDrawer();
  }
}

async function dismissBriefFromAction(repoId, briefId) {
  if (!repoId || !briefId) return;
  planDrawer.dismissing = true;
  if (planDrawer.open) renderPlanDrawer();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/briefs/${encodeURIComponent(briefId)}/dismiss`, {
      method: 'POST'
    });
    if (!r) return;
    if (r.ok) {
      delete briefDrafts[briefId];
      closePlanDrawer();
      boardCards = boardCards.filter(c => !(c.repo_id === repoId && c.id === briefId));
      renderKanbanBoard();
      renderCampaignBar();
      toast('Brief dismissed');
      const reposResp = await apiFetch('/api/repos');
      if (reposResp && reposResp.ok) { repos = (await reposResp.json()).repos || []; renderRepos(); }
      await loadBoardCards();
      if (viewMode === 'repo' && selectedRepoId === repoId) await loadRepoState(repoId);
    } else {
      toast((await r.text()).trim() || `Dismiss failed (HTTP ${r.status})`, 'err');
    }
  } finally {
    planDrawer.dismissing = false;
    if (planDrawer.open) renderPlanDrawer();
  }
}

async function dismissInterviewFromAction(repoId, cardId) {
  if (!repoId || !cardId) return;
  planDrawer.dismissing = true;
  if (planDrawer.open) renderPlanDrawer();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/interviews/${encodeURIComponent(cardId)}/dismiss`, {
      method: 'POST'
    });
    if (!r) return;
    if (r.ok) {
      delete interviewDrafts[cardId];
      closePlanDrawer();
      boardCards = boardCards.filter(c => !(c.repo_id === repoId && c.id === cardId));
      renderKanbanBoard();
      renderCampaignBar();
      toast('Interview dismissed');
      const reposResp = await apiFetch('/api/repos');
      if (reposResp && reposResp.ok) { repos = (await reposResp.json()).repos || []; renderRepos(); }
      await loadBoardCards();
      if (viewMode === 'repo' && selectedRepoId === repoId) await loadRepoState(repoId);
    } else {
      toast((await r.text()).trim() || `Dismiss failed (HTTP ${r.status})`, 'err');
    }
  } finally {
    planDrawer.dismissing = false;
    if (planDrawer.open) renderPlanDrawer();
  }
}

