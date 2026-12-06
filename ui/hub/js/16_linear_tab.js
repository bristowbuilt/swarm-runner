// =========================================================
// IN-APP LINEAR REPO WORKSPACE TAB (STATE, API, TOOLBAR, LIST)
// =========================================================
const linearTab = {
  repoId: null,
  loading: false,
  configured: false,
  unconfiguredReason: '',
  error: '',
  metadata: null,
  binding: null,
  issues: [],
  selectedIssueId: null,
  detail: null,
  detailLoading: false,
  editingDesc: false,
  savingSync: false,
  actionBusy: false,
  createOpen: false,
  createBusy: false,
  filters: {
    q: '',
    state_id: '',
    cycle_id: '',
    project_id: '',
    assignee_id: '',
    priority: ''
  }
};

function linearPriorityMeta(prio) {
  const n = Number(prio || 0);
  if (n === 1) return { short: 'P1', label: 'Urgent', cls: 'p1' };
  if (n === 2) return { short: 'P2', label: 'High', cls: 'p2' };
  if (n === 3) return { short: 'P3', label: 'Medium', cls: 'p3' };
  if (n === 4) return { short: 'P4', label: 'Low', cls: 'p4' };
  return { short: 'P0', label: 'No priority', cls: 'p0' };
}

function linearSafeColor(raw) {
  const s = String(raw || '').trim();
  return /^#[0-9a-fA-F]{3,8}$/.test(s) ? s : '#94a3b8';
}

function linearCycleLabel(cycle) {
  if (!cycle) return '';
  const name = (cycle.name || '').trim();
  const base = name || `Cycle ${cycle.number}`;
  return cycle.is_active ? `${base} (Active)` : base;
}

function linearErrorMessage(rawText, fallback) {
  try {
    const parsed = JSON.parse(rawText);
    if (parsed && typeof parsed.error === 'string' && parsed.error.trim()) {
      return parsed.error.trim();
    }
  } catch (_) {}
  return (rawText || '').trim() || fallback;
}

function updateLinearTabBadge() {
  const badge = $('linear-tab-badge');
  if (!badge) return;
  if (linearTab.configured && linearTab.issues.length > 0) {
    badge.textContent = String(linearTab.issues.length);
    badge.style.display = 'inline-flex';
  } else {
    badge.style.display = 'none';
  }
}

async function loadLinearTab(repoId, force = false) {
  if (!repoId) return;
  const switching = linearTab.repoId !== repoId;
  if (switching) {
    linearTab.repoId = repoId;
    linearTab.configured = false;
    linearTab.metadata = null;
    linearTab.binding = null;
    linearTab.issues = [];
    linearTab.selectedIssueId = null;
    linearTab.detail = null;
    linearTab.editingDesc = false;
    linearTab.createOpen = false;
    linearTab.error = '';
    linearTab.filters = { q: '', state_id: '', cycle_id: '', project_id: '', assignee_id: '', priority: '' };
  } else if (!force && linearTab.metadata && !linearTab.error) {
    renderLinearTab();
    return;
  }

  linearTab.loading = true;
  linearTab.error = '';
  renderLinearTab();

  const metaResp = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/linear/metadata`);
  if (!metaResp) {
    linearTab.loading = false;
    renderLinearTab();
    return;
  }
  if (metaResp.status === 412 || metaResp.status === 400) {
    const raw = await metaResp.text();
    linearTab.loading = false;
    linearTab.configured = false;
    linearTab.unconfiguredReason = linearErrorMessage(
      raw,
      'Connect your Linear API key and bind a Linear team to this repository in Settings.'
    );
    updateLinearTabBadge();
    renderLinearTab();
    return;
  }
  if (!metaResp.ok) {
    const raw = await metaResp.text();
    linearTab.loading = false;
    linearTab.error = linearErrorMessage(raw, 'Failed to load Linear metadata.');
    renderLinearTab();
    return;
  }

  const metaData = await metaResp.json();
  linearTab.configured = true;
  linearTab.metadata = metaData;
  linearTab.binding = metaData.binding || null;
  await loadLinearIssues(repoId);
}

async function loadLinearIssues(repoId) {
  if (!repoId) return;
  linearTab.loading = true;
  linearTab.error = '';
  renderLinearTab();

  const qs = new URLSearchParams();
  const f = linearTab.filters;
  if (f.state_id) qs.set('state_id', f.state_id);
  if (f.cycle_id) qs.set('cycle_id', f.cycle_id);
  if (f.project_id) qs.set('project_id', f.project_id);
  if (f.assignee_id) qs.set('assignee_id', f.assignee_id);
  if (f.priority !== '') qs.set('priority', f.priority);
  if (f.q.trim()) qs.set('q', f.q.trim());

  const suffix = qs.toString() ? `?${qs.toString()}` : '';
  const resp = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/linear/issues${suffix}`);
  linearTab.loading = false;
  if (!resp) {
    renderLinearTab();
    return;
  }
  if (!resp.ok) {
    const raw = await resp.text();
    linearTab.error = linearErrorMessage(raw, 'Failed to load Linear issues.');
    renderLinearTab();
    return;
  }
  const data = await resp.json();
  linearTab.issues = Array.isArray(data.issues) ? data.issues : [];
  if (data.binding) linearTab.binding = data.binding;
  updateLinearTabBadge();

  if (linearTab.selectedIssueId && !linearTab.issues.some(i => i.id === linearTab.selectedIssueId)) {
    linearTab.selectedIssueId = linearTab.issues.length ? linearTab.issues[0].id : null;
    linearTab.detail = null;
  } else if (!linearTab.selectedIssueId && linearTab.issues.length) {
    linearTab.selectedIssueId = linearTab.issues[0].id;
  }

  renderLinearTab();
  if (linearTab.selectedIssueId) {
    await loadLinearIssueDetail(repoId, linearTab.selectedIssueId);
  }
}

async function loadLinearIssueDetail(repoId, issueId) {
  if (!repoId || !issueId) return;
  linearTab.selectedIssueId = issueId;
  linearTab.detailLoading = true;
  linearTab.editingDesc = false;
  renderLinearTab();

  const resp = await apiFetch(
    `/api/repos/${encodeURIComponent(repoId)}/linear/issues/${encodeURIComponent(issueId)}`
  );
  linearTab.detailLoading = false;
  if (!resp) {
    renderLinearTab();
    return;
  }
  if (!resp.ok) {
    const raw = await resp.text();
    toast(linearErrorMessage(raw, 'Failed to load Linear issue detail'), 'err');
    renderLinearTab();
    return;
  }
  const data = await resp.json();
  if (linearTab.selectedIssueId !== issueId) return;
  linearTab.detail = data;
  if (data.metadata) linearTab.metadata = data.metadata;
  if (data.binding) linearTab.binding = data.binding;
  renderLinearTab();
}

async function toggleLinearAutoSync() {
  if (!linearTab.repoId || !linearTab.binding || linearTab.savingSync) return;
  linearTab.savingSync = true;
  renderLinearTab();

  const repoId = linearTab.repoId;
  const curResp = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/integrations`);
  let cfg = { github: null, linear: { ...linearTab.binding } };
  if (curResp && curResp.ok) {
    cfg = await curResp.json();
  }
  const nextSync = !Boolean(linearTab.binding.auto_sync_lifecycle);
  cfg.linear = { ...(cfg.linear || linearTab.binding), auto_sync_lifecycle: nextSync };

  const putResp = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/integrations`, {
    method: 'PUT',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(cfg)
  });
  linearTab.savingSync = false;
  if (putResp && putResp.ok) {
    const saved = await putResp.json();
    linearTab.binding = saved.linear || cfg.linear;
    toast(`Linear auto-sync ${nextSync ? 'enabled' : 'paused'}`);
  } else if (putResp) {
    toast(linearErrorMessage(await putResp.text(), 'Failed to update auto-sync'), 'err');
  }
  renderLinearTab();
}

async function patchLinearIssue(patch) {
  if (!linearTab.repoId || !linearTab.selectedIssueId) return;
  const repoId = linearTab.repoId;
  const issueId = linearTab.selectedIssueId;
  const resp = await apiFetch(
    `/api/repos/${encodeURIComponent(repoId)}/linear/issues/${encodeURIComponent(issueId)}`,
    {
      method: 'PATCH',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(patch)
    }
  );
  if (!resp) return;
  if (!resp.ok) {
    toast(linearErrorMessage(await resp.text(), 'Failed to update Linear issue'), 'err');
    return;
  }
  const data = await resp.json();
  if (data.issue && linearTab.detail) {
    linearTab.detail.issue = data.issue;
    linearTab.issues = linearTab.issues.map(it =>
      it.id === data.issue.id ? { ...data.issue, link: it.link } : it
    );
  }
  linearTab.editingDesc = false;
  toast('Linear issue updated');
  renderLinearTab();
}

async function submitLinearComment(body) {
  if (!linearTab.repoId || !linearTab.selectedIssueId) return false;
  const clean = String(body || '').trim();
  if (!clean) {
    toast('Comment body cannot be empty', 'err');
    return false;
  }
  const resp = await apiFetch(
    `/api/repos/${encodeURIComponent(linearTab.repoId)}/linear/issues/${encodeURIComponent(linearTab.selectedIssueId)}/comments`,
    {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ body: clean })
    }
  );
  if (!resp) return false;
  if (!resp.ok) {
    toast(linearErrorMessage(await resp.text(), 'Failed to post comment'), 'err');
    return false;
  }
  const data = await resp.json();
  if (linearTab.detail && data.comment) {
    linearTab.detail.comments = [...(linearTab.detail.comments || []), data.comment];
  }
  toast('Comment posted to Linear');
  renderLinearTab();
  return true;
}

async function sendLinearIssueToAdvisor(issueId) {
  if (!linearTab.repoId || !issueId || linearTab.actionBusy) return;
  linearTab.actionBusy = true;
  renderLinearTab();
  const resp = await apiFetch(
    `/api/repos/${encodeURIComponent(linearTab.repoId)}/linear/issues/${encodeURIComponent(issueId)}/send-to-advisor`,
    { method: 'POST' }
  );
  linearTab.actionBusy = false;
  if (!resp) {
    renderLinearTab();
    return;
  }
  if (!resp.ok) {
    toast(linearErrorMessage(await resp.text(), 'Failed to send issue to Advisor'), 'err');
    renderLinearTab();
    return;
  }
  const data = await resp.json();
  if (linearTab.detail && data.link) linearTab.detail.link = data.link;
  toast('Sent Linear issue to Advisor');
  await loadRepoState(linearTab.repoId);
  setTab('advisor');
}

async function createBriefFromLinearIssue(issueId) {
  if (!linearTab.repoId || !issueId || linearTab.actionBusy) return;
  linearTab.actionBusy = true;
  renderLinearTab();
  const resp = await apiFetch(
    `/api/repos/${encodeURIComponent(linearTab.repoId)}/linear/issues/${encodeURIComponent(issueId)}/create-brief`,
    { method: 'POST' }
  );
  linearTab.actionBusy = false;
  if (!resp) {
    renderLinearTab();
    return;
  }
  if (!resp.ok) {
    toast(linearErrorMessage(await resp.text(), 'Failed to create brief'), 'err');
    renderLinearTab();
    return;
  }
  const data = await resp.json();
  if (linearTab.detail && data.link) linearTab.detail.link = data.link;
  linearTab.issues = linearTab.issues.map(it =>
    it.id === issueId ? { ...it, link: data.link || it.link } : it
  );
  toast('Created Pending Brief (ready for launch or Batch)');
  await loadRepoState(linearTab.repoId);
  renderLinearTab();
}

async function submitCreateLinearIssue(payload) {
  if (!linearTab.repoId || linearTab.createBusy) return;
  linearTab.createBusy = true;
  renderLinearTab();
  const resp = await apiFetch(`/api/repos/${encodeURIComponent(linearTab.repoId)}/linear/issues`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(payload)
  });
  linearTab.createBusy = false;
  if (!resp) {
    renderLinearTab();
    return;
  }
  if (!resp.ok) {
    toast(linearErrorMessage(await resp.text(), 'Failed to create Linear issue'), 'err');
    renderLinearTab();
    return;
  }
  const data = await resp.json();
  linearTab.createOpen = false;
  toast(`Created ${data.issue ? data.issue.identifier : 'Linear issue'}`);
  if (data.issue && data.issue.id) linearTab.selectedIssueId = data.issue.id;
  await loadLinearIssues(linearTab.repoId);
}

function renderLinearActionBarHtml(issue, link) {
  const busyAttr = linearTab.actionBusy ? 'disabled' : '';
  const safeExt = link || issue.link || null;
  const urlInfo = typeof classifyMdUrl === 'function' ? classifyMdUrl(issue.url) : { kind: 'unsafe' };
  return `<div class="linear-detail-actions">
    <button type="button" class="btn primary sm" data-lin-send-advisor="${esc(issue.id)}" ${busyAttr}>Send to Advisor</button>
    <button type="button" class="btn sm" data-lin-create-brief="${esc(issue.id)}" ${busyAttr}>Create Brief</button>
    ${safeExt && safeExt.brief_id ? `<button type="button" class="btn sm" data-lin-view-brief="${esc(safeExt.brief_id)}">View Linked Brief</button>` : ''}
    ${safeExt && safeExt.run_id ? `<button type="button" class="btn sm" data-lin-view-run="${esc(safeExt.run_id)}">View Linked Run</button>` : ''}
    ${urlInfo.kind === 'http' ? `<a class="btn sm ghost" href="${urlInfo.href}" target="_blank" rel="noopener">Open in Linear ↗</a>` : ''}
  </div>`;
}

function renderLinearToolbarHtml() {
  const meta = linearTab.metadata || {};
  const team = meta.team || (linearTab.binding ? { key: linearTab.binding.team_key, name: linearTab.binding.team_name } : null);
  const autoSync = Boolean(linearTab.binding && linearTab.binding.auto_sync_lifecycle);
  const states = meta.states || [];
  const cycles = meta.cycles || [];
  const projects = meta.projects || [];
  const users = meta.users || [];
  const f = linearTab.filters;

  return `<div class="linear-toolbar">
    <div class="linear-toolbar-top">
      <div class="linear-toolbar-left">
        ${team ? `<span class="linear-team-badge"><span class="linear-team-key">${esc(team.key)}</span><span>${esc(team.name)}</span></span>` : ''}
        <button type="button" class="linear-autosync-switch ${autoSync ? 'on' : ''}" role="switch" aria-checked="${autoSync ? 'true' : 'false'}" data-lin-toggle-sync="1" ${linearTab.savingSync ? 'disabled' : ''}>
          <span class="integration-switch-track"><span class="integration-switch-thumb"></span></span>
          <span>Auto-sync lifecycle</span>
        </button>
      </div>
      <div class="linear-toolbar-right">
        <button type="button" class="btn sm" data-lin-refresh="1" ${linearTab.loading ? 'disabled' : ''}>${linearTab.loading ? 'Refreshing…' : 'Refresh'}</button>
        <button type="button" class="btn primary sm" data-lin-open-create="1">+ New Issue</button>
      </div>
    </div>
    <div class="linear-filters">
      <input class="input linear-search-input" data-lin-filter="q" value="${esc(f.q)}" placeholder="Search Linear issues…">
      <select class="select linear-filter-select" data-lin-filter="state_id" aria-label="Filter by state">
        <option value="">All States</option>
        ${states.map(s => `<option value="${esc(s.id)}" ${f.state_id === s.id ? 'selected' : ''}>${esc(s.name)}</option>`).join('')}
      </select>
      <select class="select linear-filter-select" data-lin-filter="cycle_id" aria-label="Filter by cycle">
        <option value="">All Cycles</option>
        ${cycles.map(c => `<option value="${esc(c.id)}" ${f.cycle_id === c.id ? 'selected' : ''}>${esc(linearCycleLabel(c))}</option>`).join('')}
      </select>
      <select class="select linear-filter-select" data-lin-filter="project_id" aria-label="Filter by project">
        <option value="">All Projects</option>
        ${projects.map(p => `<option value="${esc(p.id)}" ${f.project_id === p.id ? 'selected' : ''}>${esc(p.name)}</option>`).join('')}
      </select>
      <select class="select linear-filter-select" data-lin-filter="assignee_id" aria-label="Filter by assignee">
        <option value="">All Assignees</option>
        ${users.map(u => `<option value="${esc(u.id)}" ${f.assignee_id === u.id ? 'selected' : ''}>${esc(u.name)}</option>`).join('')}
      </select>
      <select class="select linear-filter-select" data-lin-filter="priority" aria-label="Filter by priority">
        <option value="">All Priorities</option>
        <option value="1" ${f.priority === '1' ? 'selected' : ''}>P1 · Urgent</option>
        <option value="2" ${f.priority === '2' ? 'selected' : ''}>P2 · High</option>
        <option value="3" ${f.priority === '3' ? 'selected' : ''}>P3 · Medium</option>
        <option value="4" ${f.priority === '4' ? 'selected' : ''}>P4 · Low</option>
        <option value="0" ${f.priority === '0' ? 'selected' : ''}>P0 · None</option>
      </select>
    </div>
  </div>`;
}

function renderLinearIssueListHtml() {
  if (linearTab.loading && !linearTab.issues.length) return '<div class="linear-detail-placeholder">Loading Linear issues…</div>';
  if (!linearTab.issues.length) return '<div class="linear-detail-placeholder">No Linear issues match the current filters.</div>';
  return linearTab.issues.map(iss => {
    const prio = linearPriorityMeta(iss.priority);
    const st = iss.state;
    const labels = (iss.labels || []).slice(0, 3);
    const link = iss.link;
    const linkBadge = link && link.run_id ? '<span class="linear-link-badge">Swarm Run</span>' : (link && link.brief_id ? '<span class="linear-link-badge">Brief Linked</span>' : '');
    return `<button type="button" class="linear-issue-row ${linearTab.selectedIssueId === iss.id ? 'selected' : ''}" data-lin-select="${esc(iss.id)}">
      <div class="linear-issue-head">
        <span class="linear-issue-id-wrap"><span class="linear-issue-key">${esc(iss.identifier)}</span><span class="linear-prio-badge ${prio.cls}">${prio.short}</span></span>
        ${st ? `<span class="linear-state-pill"><span class="linear-state-dot" style="background:${linearSafeColor(st.color)}"></span>${esc(st.name)}</span>` : ''}
      </div>
      <div class="linear-issue-title">${esc(iss.title)}</div>
      <div class="linear-issue-meta">
        ${iss.cycle ? `<span>${esc(linearCycleLabel(iss.cycle))}</span>` : ''}${iss.project ? `<span>· ${esc(iss.project.name)}</span>` : ''}${iss.assignee ? `<span>· ${esc(iss.assignee.name)}</span>` : ''}
        ${labels.map(l => `<span class="linear-label-chip"><span class="linear-state-dot" style="background:${linearSafeColor(l.color)}"></span>${esc(l.name)}</span>`).join('')}
        ${linkBadge}
      </div>
    </button>`;
  }).join('');
}

function renderLinearTab() {
  const root = $('linear-workspace');
  if (!root) return;
  if (!linearTab.configured) {
    const msg = linearTab.loading ? 'Connecting to Linear…' : (linearTab.unconfiguredReason || 'Connect Linear in Settings to browse issues, create briefs, and auto-sync swarm progress.');
    root.innerHTML = `<div class="linear-empty-wrap"><div class="linear-empty-card">
      <div class="linear-empty-title">Linear Workspace</div>
      <div class="linear-empty-desc">${esc(msg)}</div>
      ${linearTab.error ? `<div class="linear-err-banner">${esc(linearTab.error)}</div>` : ''}
      <div><button type="button" class="btn primary" data-lin-open-settings="1">Connect Linear in Settings</button></div>
    </div></div>`;
    return;
  }
  root.innerHTML = `${renderLinearToolbarHtml()}
    ${linearTab.error ? `<div style="padding:10px 18px 0"><div class="linear-err-banner">${esc(linearTab.error)}</div></div>` : ''}
    <div class="linear-split">
      <div class="linear-list-col">${renderLinearIssueListHtml()}</div>
      <div class="linear-detail-col">${typeof renderLinearDetailPaneHtml === 'function' ? renderLinearDetailPaneHtml() : ''}</div>
    </div>
    ${linearTab.createOpen && typeof renderLinearCreateModalHtml === 'function' ? renderLinearCreateModalHtml() : ''}`;
}
