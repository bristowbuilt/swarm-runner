// =========================================================
// IN-APP LINEAR REPO TAB: DETAIL PANE, CREATE MODAL, EVENTS
// =========================================================
let linearSearchTimer = null;

function renderLinearDetailPaneHtml() {
  if (linearTab.detailLoading) {
    return '<div class="linear-detail-placeholder">Loading issue details…</div>';
  }
  const detail = linearTab.detail;
  if (!detail || !detail.issue) {
    return '<div class="linear-detail-placeholder">Select a Linear issue to inspect details, edit fields, comment, or launch a Swarm brief.</div>';
  }
  const iss = detail.issue;
  const meta = detail.metadata || linearTab.metadata || {};
  const states = meta.states || [];
  const cycles = meta.cycles || [];
  const projects = meta.projects || [];
  const users = meta.users || [];
  const comments = detail.comments || [];
  const descHtml = iss.description && iss.description.trim()
    ? (typeof renderMarkdown === 'function' ? renderMarkdown(iss.description) : `<pre>${esc(iss.description)}</pre>`)
    : '<span style="color:var(--mut)">No description yet.</span>';

  return `
    <div class="linear-detail-head">
      <div class="linear-detail-top">
        <div class="linear-issue-id-wrap">
          <span class="linear-issue-key">${esc(iss.identifier)}</span>
          ${iss.state ? `<span class="linear-state-pill"><span class="linear-state-dot" style="background:${linearSafeColor(iss.state.color)}"></span>${esc(iss.state.name)}</span>` : ''}
        </div>
        ${renderLinearActionBarHtml(iss, detail.link)}
      </div>
      <input class="input linear-title-input" id="lin-detail-title" value="${esc(iss.title)}" aria-label="Issue title">
    </div>

    <div class="linear-props-grid">
      <label class="linear-prop-field">
        <span class="linear-prop-label">State</span>
        <select class="select" data-lin-patch="state_id">
          ${states.map(s => `<option value="${esc(s.id)}" ${iss.state && iss.state.id === s.id ? 'selected' : ''}>${esc(s.name)}</option>`).join('')}
        </select>
      </label>
      <label class="linear-prop-field">
        <span class="linear-prop-label">Priority</span>
        <select class="select" data-lin-patch="priority">
          <option value="0" ${Number(iss.priority) === 0 ? 'selected' : ''}>No priority</option>
          <option value="1" ${Number(iss.priority) === 1 ? 'selected' : ''}>Urgent (P1)</option>
          <option value="2" ${Number(iss.priority) === 2 ? 'selected' : ''}>High (P2)</option>
          <option value="3" ${Number(iss.priority) === 3 ? 'selected' : ''}>Medium (P3)</option>
          <option value="4" ${Number(iss.priority) === 4 ? 'selected' : ''}>Low (P4)</option>
        </select>
      </label>
      <label class="linear-prop-field">
        <span class="linear-prop-label">Assignee</span>
        <select class="select" data-lin-patch="assignee_id">
          <option value="">Unassigned</option>
          ${users.map(u => `<option value="${esc(u.id)}" ${iss.assignee && iss.assignee.id === u.id ? 'selected' : ''}>${esc(u.name)}</option>`).join('')}
        </select>
      </label>
      <label class="linear-prop-field">
        <span class="linear-prop-label">Cycle</span>
        <select class="select" data-lin-patch="cycle_id">
          <option value="">No cycle</option>
          ${cycles.map(c => `<option value="${esc(c.id)}" ${iss.cycle && iss.cycle.id === c.id ? 'selected' : ''}>${esc(linearCycleLabel(c))}</option>`).join('')}
        </select>
      </label>
      <label class="linear-prop-field">
        <span class="linear-prop-label">Project</span>
        <select class="select" data-lin-patch="project_id">
          <option value="">No project</option>
          ${projects.map(p => `<option value="${esc(p.id)}" ${iss.project && iss.project.id === p.id ? 'selected' : ''}>${esc(p.name)}</option>`).join('')}
        </select>
      </label>
    </div>

    <div class="linear-section-card">
      <div class="linear-section-head">
        <span class="linear-section-title">Description</span>
        <button type="button" class="btn sm ghost" data-lin-toggle-desc="1">${linearTab.editingDesc ? 'Cancel' : 'Edit'}</button>
      </div>
      ${linearTab.editingDesc
        ? `<div class="linear-comment-form">
            <textarea class="textarea" id="lin-desc-editor" rows="6">${esc(iss.description || '')}</textarea>
            <div style="display:flex;justify-content:flex-end;gap:8px">
              <button type="button" class="btn sm" data-lin-toggle-desc="1">Cancel</button>
              <button type="button" class="btn primary sm" data-lin-save-desc="1">Save Description</button>
            </div>
          </div>`
        : `<div class="linear-desc-prose md-prose">${descHtml}</div>`}
    </div>

    <div class="linear-section-card">
      <div class="linear-section-head">
        <span class="linear-section-title">Comments (${comments.length})</span>
      </div>
      <div class="linear-comments-list">
        ${comments.length
          ? comments.map(c => {
              const bodyHtml = typeof renderMarkdown === 'function' ? renderMarkdown(c.body || '') : `<pre>${esc(c.body || '')}</pre>`;
              return `<div class="linear-comment-item">
                <div class="linear-comment-meta">
                  <strong>${esc(c.user_name || 'Linear User')}</strong>
                  <span class="mono">${esc((c.created_at || '').slice(0, 16).replace('T', ' '))}</span>
                </div>
                <div class="linear-desc-prose md-prose">${bodyHtml}</div>
              </div>`;
            }).join('')
          : '<div style="font-size:12.5px;color:var(--mut)">No comments yet.</div>'}
      </div>
      <form class="linear-comment-form" id="lin-comment-form">
        <textarea class="textarea" id="lin-comment-input" rows="3" placeholder="Add a Markdown comment to Linear…"></textarea>
        <div style="display:flex;justify-content:flex-end">
          <button type="submit" class="btn primary sm">Post Comment</button>
        </div>
      </form>
    </div>
  `;
}

function renderLinearCreateModalHtml() {
  const meta = linearTab.metadata || {};
  const states = meta.states || [];
  const cycles = meta.cycles || [];
  const projects = meta.projects || [];
  const users = meta.users || [];
  const busyAttr = linearTab.createBusy ? 'disabled' : '';

  return `<div class="linear-modal-backdrop" data-lin-close-modal="backdrop">
    <form class="linear-modal-card" id="lin-create-form">
      <div class="linear-modal-head">
        <strong>New Linear Issue</strong>
        <button type="button" class="btn sm" data-lin-close-modal="1">Close</button>
      </div>
      <label class="linear-prop-field">
        <span class="linear-prop-label">Title</span>
        <input class="input" id="lin-new-title" placeholder="Concise issue title…" required>
      </label>
      <label class="linear-prop-field">
        <span class="linear-prop-label">Description (Markdown)</span>
        <textarea class="textarea" id="lin-new-desc" rows="4" placeholder="Context, acceptance criteria, and constraints…"></textarea>
      </label>
      <div class="linear-modal-grid">
        <label class="linear-prop-field">
          <span class="linear-prop-label">State</span>
          <select class="select" id="lin-new-state">
            <option value="">Default state</option>
            ${states.map(s => `<option value="${esc(s.id)}">${esc(s.name)}</option>`).join('')}
          </select>
        </label>
        <label class="linear-prop-field">
          <span class="linear-prop-label">Priority</span>
          <select class="select" id="lin-new-priority">
            <option value="0">No priority</option>
            <option value="1">Urgent (P1)</option>
            <option value="2" selected>High (P2)</option>
            <option value="3">Medium (P3)</option>
            <option value="4">Low (P4)</option>
          </select>
        </label>
        <label class="linear-prop-field">
          <span class="linear-prop-label">Assignee</span>
          <select class="select" id="lin-new-assignee">
            <option value="">Unassigned</option>
            ${users.map(u => `<option value="${esc(u.id)}">${esc(u.name)}</option>`).join('')}
          </select>
        </label>
        <label class="linear-prop-field">
          <span class="linear-prop-label">Cycle</span>
          <select class="select" id="lin-new-cycle">
            <option value="">No cycle</option>
            ${cycles.map(c => `<option value="${esc(c.id)}">${esc(linearCycleLabel(c))}</option>`).join('')}
          </select>
        </label>
        <label class="linear-prop-field">
          <span class="linear-prop-label">Project</span>
          <select class="select" id="lin-new-project">
            <option value="">No project</option>
            ${projects.map(p => `<option value="${esc(p.id)}">${esc(p.name)}</option>`).join('')}
          </select>
        </label>
      </div>
      <div style="display:flex;justify-content:flex-end;gap:8px;margin-top:4px">
        <button type="button" class="btn sm" data-lin-close-modal="1">Cancel</button>
        <button type="submit" class="btn primary sm" ${busyAttr}>${linearTab.createBusy ? 'Creating…' : 'Create Issue'}</button>
      </div>
    </form>
  </div>`;
}

(function bindLinearWorkspaceEvents() {
  const ws = $('linear-workspace');
  if (!ws) return;

  ws.addEventListener('click', async e => {
    if (e.target.closest('[data-lin-open-settings]')) {
      if (typeof openSettingsModal === 'function') openSettingsModal('integrations');
      return;
    }
    if (e.target.closest('[data-lin-toggle-sync]')) {
      await toggleLinearAutoSync();
      return;
    }
    if (e.target.closest('[data-lin-refresh]')) {
      await loadLinearTab(linearTab.repoId, true);
      return;
    }
    if (e.target.closest('[data-lin-open-create]')) {
      linearTab.createOpen = true;
      renderLinearTab();
      const inp = $('lin-new-title');
      if (inp) inp.focus();
      return;
    }
    const closeEl = e.target.closest('[data-lin-close-modal]');
    if (closeEl && (closeEl.dataset.linCloseModal !== 'backdrop' || e.target === closeEl)) {
      linearTab.createOpen = false;
      renderLinearTab();
      return;
    }
    const sel = e.target.closest('[data-lin-select]');
    if (sel) {
      await loadLinearIssueDetail(linearTab.repoId, sel.dataset.linSelect);
      return;
    }
    const sendAdv = e.target.closest('[data-lin-send-advisor]');
    if (sendAdv) {
      await sendLinearIssueToAdvisor(sendAdv.dataset.linSendAdvisor);
      return;
    }
    const createBrief = e.target.closest('[data-lin-create-brief]');
    if (createBrief) {
      await createBriefFromLinearIssue(createBrief.dataset.linCreateBrief);
      return;
    }
    const viewBrief = e.target.closest('[data-lin-view-brief]');
    if (viewBrief && typeof openPlanBriefDrawer === 'function') {
      const bid = viewBrief.dataset.linViewBrief;
      const briefObj = repoSnap && (repoSnap.briefs || []).find(b => b.id === bid);
      await openPlanBriefDrawer(linearTab.repoId, bid, briefObj || null);
      return;
    }
    const viewRun = e.target.closest('[data-lin-view-run]');
    if (viewRun) {
      selectedRunId = viewRun.dataset.linViewRun;
      if (typeof renderHeader === 'function') renderHeader();
      if (typeof connectRunWs === 'function') connectRunWs(linearTab.repoId, selectedRunId);
      if (typeof loadRunBoard === 'function') await loadRunBoard(linearTab.repoId, selectedRunId);
      setTab('overview');
      return;
    }
    if (e.target.closest('[data-lin-toggle-desc]')) {
      linearTab.editingDesc = !linearTab.editingDesc;
      renderLinearTab();
      return;
    }
    if (e.target.closest('[data-lin-save-desc]')) {
      const editor = $('lin-desc-editor');
      if (editor) await patchLinearIssue({ description: editor.value });
    }
  });

  ws.addEventListener('change', async e => {
    const flt = e.target.closest('[data-lin-filter]');
    if (flt && flt.tagName === 'SELECT') {
      linearTab.filters[flt.dataset.linFilter] = flt.value;
      await loadLinearIssues(linearTab.repoId);
      return;
    }
    const patchEl = e.target.closest('[data-lin-patch]');
    if (patchEl) {
      const key = patchEl.dataset.linPatch;
      const val = key === 'priority' ? Number(patchEl.value) : patchEl.value;
      await patchLinearIssue({ [key]: val });
      return;
    }
    if (e.target && e.target.id === 'lin-detail-title') {
      const nextTitle = e.target.value.trim();
      const curTitle = linearTab.detail && linearTab.detail.issue ? linearTab.detail.issue.title : '';
      if (nextTitle && nextTitle !== curTitle) {
        await patchLinearIssue({ title: nextTitle });
      }
    }
  });

  ws.addEventListener('input', e => {
    const flt = e.target.closest('[data-lin-filter="q"]');
    if (!flt) return;
    linearTab.filters.q = flt.value;
    clearTimeout(linearSearchTimer);
    linearSearchTimer = setTimeout(() => loadLinearIssues(linearTab.repoId), 240);
  });

  ws.addEventListener('submit', async e => {
    if (e.target && e.target.id === 'lin-comment-form') {
      e.preventDefault();
      const inp = $('lin-comment-input');
      if (!inp) return;
      const ok = await submitLinearComment(inp.value);
      if (ok && $('lin-comment-input')) $('lin-comment-input').value = '';
      return;
    }
    if (e.target && e.target.id === 'lin-create-form') {
      e.preventDefault();
      const payload = {
        title: ($('lin-new-title') ? $('lin-new-title').value : '').trim(),
        description: ($('lin-new-desc') ? $('lin-new-desc').value : '').trim() || null,
        priority: Number($('lin-new-priority') ? $('lin-new-priority').value : 2),
        state_id: ($('lin-new-state') ? $('lin-new-state').value : '') || null,
        assignee_id: ($('lin-new-assignee') ? $('lin-new-assignee').value : '') || null,
        cycle_id: ($('lin-new-cycle') ? $('lin-new-cycle').value : '') || null,
        project_id: ($('lin-new-project') ? $('lin-new-project').value : '') || null
      };
      await submitCreateLinearIssue(payload);
    }
  });
})();
