// =========================================================
// REPO WORKSPACE -> GITHUB TAB (STATE, LISTS, FORMS, ACTIONS)
// =========================================================
const ghTabState = {
  repoId: null,
  subview: 'pulls', // 'pulls' | 'issues' | 'actions'
  prFilter: 'open',
  issueFilter: 'open',
  loading: false,
  busyAction: false,
  error: '',
  unconfiguredReason: '',
  authStatus: null,
  repoConfig: null,
  pulls: [],
  issues: [],
  issueLinks: [],
  actionRuns: [],
  selectedPrNumber: null,
  selectedPrDetail: null,
  selectedIssueNumber: null,
  selectedIssueDetail: null,
  openComposer: null, // 'new-issue' | 'new-pr' | 'push-pr' | null
  mergeMethod: 'squash',
  confirmMergePr: null
};

function resetGitHubTabState() {
  ghTabState.repoId = null;
  ghTabState.loading = false;
  ghTabState.busyAction = false;
  ghTabState.error = '';
  ghTabState.unconfiguredReason = '';
  ghTabState.repoConfig = null;
  ghTabState.pulls = [];
  ghTabState.issues = [];
  ghTabState.issueLinks = [];
  ghTabState.actionRuns = [];
  ghTabState.selectedPrNumber = null;
  ghTabState.selectedPrDetail = null;
  ghTabState.selectedIssueNumber = null;
  ghTabState.selectedIssueDetail = null;
  ghTabState.openComposer = null;
  ghTabState.confirmMergePr = null;
  updateGitHubTabBadge();
}

function updateGitHubTabBadge() {
  const badge = $('github-tab-badge');
  if (!badge) return;
  const openCount = ghTabState.pulls.length;
  if (openCount > 0) {
    badge.style.display = 'inline-flex';
    badge.textContent = `${openCount} PR${openCount === 1 ? '' : 's'}`;
  } else {
    badge.style.display = 'none';
  }
}

function safeExternalLink(url, label) {
  if (!url) return '';
  const cls = typeof classifyMdUrl === 'function' ? classifyMdUrl(url) : { kind: 'unsafe' };
  if (cls.kind !== 'http') return '';
  return `<a class="btn sm ghost" href="${cls.href}" target="_blank" rel="noopener">${esc(label)} ↗</a>`;
}

async function readApiErr(resp, fallback) {
  try {
    const txt = await resp.text();
    try {
      const parsed = JSON.parse(txt);
      if (parsed && parsed.error) return String(parsed.error);
    } catch (_) {}
    if (txt && txt.trim()) return txt.trim();
  } catch (_) {}
  return fallback;
}

function isGitHubTabInputActive() {
  if (ghTabState.openComposer || ghTabState.confirmMergePr !== null) return true;
  const panel = $('panel-github');
  if (!panel) return false;
  const ae = document.activeElement;
  if (ae && panel.contains(ae) && /^(INPUT|TEXTAREA|SELECT)$/.test(ae.tagName)) return true;
  return Array.from(panel.querySelectorAll('input, textarea')).some(el => String(el.value || '').trim().length > 0);
}

async function loadGitHubTab(repoId, opts = {}) {
  if (!repoId) return;
  if (opts.auto && (ghTabState.repoId === repoId || isGitHubTabInputActive())) return;
  ghTabState.repoId = repoId;
  ghTabState.loading = true;
  ghTabState.error = '';
  ghTabState.unconfiguredReason = '';
  renderGitHubTab();

  const [authResp, cfgResp] = await Promise.all([
    apiFetch('/api/settings/integrations'),
    apiFetch(`/api/repos/${encodeURIComponent(repoId)}/integrations`)
  ]);
  if (authResp && authResp.ok) ghTabState.authStatus = await authResp.json();
  if (cfgResp && cfgResp.ok) ghTabState.repoConfig = await cfgResp.json();

  const hasToken = Boolean(ghTabState.authStatus && ghTabState.authStatus.github && ghTabState.authStatus.github.configured);
  const binding = ghTabState.repoConfig && ghTabState.repoConfig.github;
  if (!hasToken || !binding) {
    ghTabState.loading = false;
    ghTabState.unconfiguredReason = !hasToken
      ? 'No GitHub token is configured yet.'
      : 'No GitHub owner/repo binding is configured for this repository.';
    renderGitHubTab();
    return;
  }

  await refreshGitHubSubview(repoId);
}

async function refreshGitHubSubview(repoId) {
  if (!repoId) return;
  ghTabState.loading = true;
  ghTabState.error = '';
  renderGitHubTab();
  const base = `/api/repos/${encodeURIComponent(repoId)}/github`;

  if (ghTabState.subview === 'pulls') {
    const r = await apiFetch(`${base}/pulls?state=${encodeURIComponent(ghTabState.prFilter)}`);
    if (!r) { ghTabState.loading = false; renderGitHubTab(); return; }
    if (r.status === 400 || r.status === 412) {
      ghTabState.unconfiguredReason = await readApiErr(r, 'GitHub integration is not configured.');
    } else if (!r.ok) {
      ghTabState.error = await readApiErr(r, `Failed to load pull requests (HTTP ${r.status})`);
    } else {
      const data = await r.json();
      ghTabState.pulls = Array.isArray(data.pulls) ? data.pulls : [];
      if (ghTabState.selectedPrNumber && !ghTabState.pulls.some(p => p.number === ghTabState.selectedPrNumber)) {
        ghTabState.selectedPrNumber = null;
        ghTabState.selectedPrDetail = null;
      }
      if (!ghTabState.selectedPrNumber && ghTabState.pulls.length) {
        ghTabState.selectedPrNumber = ghTabState.pulls[0].number;
      }
    }
    ghTabState.loading = false;
    updateGitHubTabBadge();
    renderGitHubTab();
    if (ghTabState.selectedPrNumber && typeof loadGitHubPrDetail === 'function') {
      await loadGitHubPrDetail(repoId, ghTabState.selectedPrNumber);
    }
    return;
  }

  if (ghTabState.subview === 'issues') {
    const r = await apiFetch(`${base}/issues?state=${encodeURIComponent(ghTabState.issueFilter)}`);
    if (!r) { ghTabState.loading = false; renderGitHubTab(); return; }
    if (r.status === 400 || r.status === 412) {
      ghTabState.unconfiguredReason = await readApiErr(r, 'GitHub integration is not configured.');
    } else if (!r.ok) {
      ghTabState.error = await readApiErr(r, `Failed to load issues (HTTP ${r.status})`);
    } else {
      const data = await r.json();
      ghTabState.issues = Array.isArray(data.issues) ? data.issues : [];
      ghTabState.issueLinks = Array.isArray(data.links) ? data.links : [];
      if (ghTabState.selectedIssueNumber && !ghTabState.issues.some(i => i.number === ghTabState.selectedIssueNumber)) {
        ghTabState.selectedIssueNumber = null;
        ghTabState.selectedIssueDetail = null;
      }
      if (!ghTabState.selectedIssueNumber && ghTabState.issues.length) {
        ghTabState.selectedIssueNumber = ghTabState.issues[0].number;
      }
    }
    ghTabState.loading = false;
    renderGitHubTab();
    if (ghTabState.selectedIssueNumber && typeof loadGitHubIssueDetail === 'function') {
      await loadGitHubIssueDetail(repoId, ghTabState.selectedIssueNumber);
    }
    return;
  }

  const r = await apiFetch(`${base}/actions/runs`);
  if (!r) { ghTabState.loading = false; renderGitHubTab(); return; }
  if (r.status === 400 || r.status === 412) {
    ghTabState.unconfiguredReason = await readApiErr(r, 'GitHub integration is not configured.');
  } else if (!r.ok) {
    ghTabState.error = await readApiErr(r, `Failed to load workflow runs (HTTP ${r.status})`);
  } else {
    const data = await r.json();
    ghTabState.actionRuns = Array.isArray(data.runs) ? data.runs : [];
  }
  ghTabState.loading = false;
  renderGitHubTab();
}

async function toggleGitHubPrPerSwarm() {
  if (!selectedRepoId || !ghTabState.repoConfig || !ghTabState.repoConfig.github || ghTabState.busyAction) return;
  const repoId = selectedRepoId;
  const url = `/api/repos/${encodeURIComponent(repoId)}/integrations`;
  const desired = !Boolean(ghTabState.repoConfig.github.pr_per_swarm);
  ghTabState.busyAction = true;
  renderGitHubTab();
  try {
    const curResp = await apiFetch(url);
    if (!curResp || !curResp.ok) {
      if (curResp) toast(await readApiErr(curResp, 'Failed to load integration config'), 'err');
      return;
    }
    const fresh = await curResp.json();
    const gh = fresh.github || ghTabState.repoConfig.github;
    const next = { ...fresh, github: { ...gh, pr_per_swarm: desired, auto_detected: false } };
    const r = await apiFetch(url, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(next)
    });
    if (r && r.ok) {
      const saved = await r.json();
      if (selectedRepoId === repoId) ghTabState.repoConfig = saved;
      toast(`PR-per-swarm ${saved.github && saved.github.pr_per_swarm ? 'enabled' : 'disabled'}`);
    } else if (r) {
      toast(await readApiErr(r, 'Failed to update pr_per_swarm'), 'err');
    }
  } finally {
    ghTabState.busyAction = false;
    renderGitHubTab();
  }
}

async function submitCreateGitHubIssue(form) {
  if (!selectedRepoId) return;
  const title = (form.querySelector('[name="title"]').value || '').trim();
  const bodyRaw = (form.querySelector('[name="body"]').value || '').trim();
  const labelsRaw = (form.querySelector('[name="labels"]').value || '').trim();
  const labels = labelsRaw ? labelsRaw.split(',').map(s => s.trim()).filter(Boolean) : [];
  if (!title) { toast('Issue title is required', 'err'); return; }
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/issues`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ title, body: bodyRaw || null, labels })
  });
  if (r && r.ok) {
    const data = await r.json();
    ghTabState.openComposer = null;
    ghTabState.subview = 'issues';
    ghTabState.selectedIssueNumber = data.issue && data.issue.number ? data.issue.number : null;
    toast(`Opened issue #${ghTabState.selectedIssueNumber || ''}`);
    await refreshGitHubSubview(selectedRepoId);
  } else if (r) {
    toast(await readApiErr(r, 'Failed to create issue'), 'err');
  }
}

async function submitCreateGitHubPr(form) {
  if (!selectedRepoId) return;
  const title = (form.querySelector('[name="title"]').value || '').trim();
  const head = (form.querySelector('[name="head"]').value || '').trim();
  const base = (form.querySelector('[name="base"]').value || '').trim() || 'main';
  const bodyRaw = (form.querySelector('[name="body"]').value || '').trim();
  const draft = form.dataset.draft === 'true';
  if (!title || !head) { toast('PR title and head branch are required', 'err'); return; }
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/pulls`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ title, head, base, body: bodyRaw || null, draft })
  });
  if (r && r.ok) {
    const data = await r.json();
    ghTabState.openComposer = null;
    ghTabState.subview = 'pulls';
    ghTabState.selectedPrNumber = data.pull && data.pull.number ? data.pull.number : null;
    toast(`Opened PR #${ghTabState.selectedPrNumber || ''}`);
    await refreshGitHubSubview(selectedRepoId);
  } else if (r) {
    toast(await readApiErr(r, 'Failed to open pull request'), 'err');
  }
}

async function submitPushAndOpenPr(form) {
  if (!selectedRepoId) return;
  const title = (form.querySelector('[name="title"]').value || '').trim();
  const branch = (form.querySelector('[name="branch"]').value || '').trim();
  const base = (form.querySelector('[name="base"]').value || '').trim();
  const bodyRaw = (form.querySelector('[name="body"]').value || '').trim();
  const draft = form.dataset.draft === 'true';
  if (!title) { toast('PR title is required', 'err'); return; }
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/push-pr`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ title, branch: branch || null, base: base || null, body: bodyRaw || null, draft })
  });
  if (r && r.ok) {
    const data = await r.json();
    ghTabState.openComposer = null;
    ghTabState.subview = 'pulls';
    ghTabState.selectedPrNumber = data.pr_number || null;
    toast(`Pushed ${data.branch || 'branch'} and opened PR #${data.pr_number || ''}`);
    await refreshGitHubSubview(selectedRepoId);
  } else if (r) {
    toast(await readApiErr(r, 'Failed to push branch and open PR'), 'err');
  }
}

async function rerunGitHubWorkflow(runId) {
  if (!selectedRepoId || !runId) return;
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/actions/runs/${encodeURIComponent(runId)}/rerun`, {
    method: 'POST'
  });
  if (r && r.ok) {
    toast(`Re-run triggered for workflow #${runId}`);
    await refreshGitHubSubview(selectedRepoId);
  } else if (r) {
    toast(await readApiErr(r, 'Failed to re-run workflow'), 'err');
  }
}

function renderGitHubComposer(binding) {
  const baseBranch = (binding && binding.base_branch) || 'main';
  const draftDef = binding ? Boolean(binding.draft_pr_default) : true;
  if (ghTabState.openComposer === 'new-issue') {
    return `<form class="gh-form-card" id="gh-new-issue-form">
      <div class="gh-row-top"><strong>New GitHub Issue</strong><button type="button" class="btn sm ghost" data-gh-close-composer>Cancel</button></div>
      <input class="input" name="title" placeholder="Issue title…" required>
      <textarea class="textarea" name="body" rows="3" placeholder="Markdown description (optional)…"></textarea>
      <input class="input mono" name="labels" placeholder="Labels comma-separated (e.g. bug, ui)">
      <div class="gh-header-right"><button type="submit" class="btn primary sm">Create Issue</button></div>
    </form>`;
  }
  if (ghTabState.openComposer === 'new-pr' || ghTabState.openComposer === 'push-pr') {
    const isPush = ghTabState.openComposer === 'push-pr';
    return `<form class="gh-form-card" id="${isPush ? 'gh-push-pr-form' : 'gh-new-pr-form'}" data-draft="${draftDef ? 'true' : 'false'}">
      <div class="gh-row-top"><strong>${isPush ? 'Push Local Branch & Open PR' : 'Open Pull Request'}</strong><button type="button" class="btn sm ghost" data-gh-close-composer>Cancel</button></div>
      <input class="input" name="title" placeholder="Pull request title…" required>
      <div class="gh-form-grid">
        <input class="input mono" name="${isPush ? 'branch' : 'head'}" placeholder="${isPush ? 'Branch (blank = current HEAD)' : 'Head branch (e.g. swarm/feat)'}" ${isPush ? '' : 'required'}>
        <input class="input mono" name="base" value="${esc(baseBranch)}" placeholder="Base branch">
      </div>
      <textarea class="textarea" name="body" rows="3" placeholder="Pull request description (Markdown, optional)…"></textarea>
      <div class="gh-row-top">
        <button type="button" role="switch" aria-checked="${draftDef ? 'true' : 'false'}" class="gh-pr-switch ${draftDef ? 'on' : ''}" data-gh-toggle-form-draft>
          <span class="gh-switch-track"><span class="gh-switch-thumb"></span></span><span>Draft PR</span>
        </button>
        <button type="submit" class="btn primary sm">${isPush ? 'Push & Open PR' : 'Open PR'}</button>
      </div>
    </form>`;
  }
  return '';
}

function renderGitHubTab() {
  const root = $('github-content');
  if (!root) return;
  if (!selectedRepoId) {
    root.innerHTML = '<div class="gh-empty-card"><strong>Select a repository</strong><span style="color:var(--mut)">Pick a repo from the sidebar to browse its GitHub Pull Requests, Issues, and Actions.</span></div>';
    return;
  }
  if (ghTabState.unconfiguredReason) {
    root.innerHTML = `<div class="gh-empty-card">
      <strong>Connect GitHub for this repository</strong>
      <span style="color:var(--mut);max-width:440px">${esc(ghTabState.unconfiguredReason)} Configure your GitHub token and owner/repo binding in Setup &amp; Settings.</span>
      <button type="button" class="btn primary" data-gh-open-settings>Connect GitHub in Settings</button>
    </div>`;
    return;
  }
  const binding = ghTabState.repoConfig && ghTabState.repoConfig.github;
  const slug = binding ? `${binding.owner}/${binding.repo}` : 'GitHub';
  const prPerSwarm = Boolean(binding && binding.pr_per_swarm);
  const sub = ghTabState.subview;
  const filterVal = sub === 'pulls' ? ghTabState.prFilter : ghTabState.issueFilter;

  const headerHtml = `<div class="gh-header-strip">
    <div class="gh-header-left">
      <span class="gh-slug">${esc(slug)}</span>
      ${binding && binding.base_branch ? `<span class="pill mut">base: ${esc(binding.base_branch)}</span>` : ''}
      <button type="button" role="switch" aria-checked="${prPerSwarm ? 'true' : 'false'}" class="gh-pr-switch ${prPerSwarm ? 'on' : ''}" data-gh-toggle-pr-per-swarm ${ghTabState.busyAction ? 'disabled' : ''}>
        <span class="gh-switch-track"><span class="gh-switch-thumb"></span></span>
        <span>PR-per-swarm</span>
      </button>
    </div>
    <div class="gh-header-right">
      <button type="button" class="btn sm" data-gh-refresh ${ghTabState.loading ? 'disabled' : ''}>${ghTabState.loading ? 'Refreshing…' : 'Refresh'}</button>
      <button type="button" class="btn sm" data-gh-composer="new-issue">+ New Issue</button>
      <button type="button" class="btn sm" data-gh-composer="new-pr">+ Open PR</button>
      <button type="button" class="btn sm primary" data-gh-composer="push-pr">Push &amp; PR</button>
    </div>
  </div>`;

  const subnavHtml = `<div class="gh-subnav-row">
    <div class="gh-seg" role="tablist">
      <button type="button" class="gh-seg-btn ${sub === 'pulls' ? 'active' : ''}" data-gh-subview="pulls">Pull Requests</button>
      <button type="button" class="gh-seg-btn ${sub === 'issues' ? 'active' : ''}" data-gh-subview="issues">Issues</button>
      <button type="button" class="gh-seg-btn ${sub === 'actions' ? 'active' : ''}" data-gh-subview="actions">Actions</button>
    </div>
    ${sub !== 'actions' ? `<div class="gh-filter-group">
      ${['open', 'closed', 'all'].map(st => `<button type="button" class="btn sm ${filterVal === st ? 'primary' : 'ghost'}" data-gh-filter="${st}">${st}</button>`).join('')}
    </div>` : ''}
  </div>`;

  let bodyHtml = '';
  if (ghTabState.error) {
    bodyHtml += `<div class="gh-error-banner">${esc(ghTabState.error)}</div>`;
  }
  if (ghTabState.loading && !ghTabState.pulls.length && !ghTabState.issues.length && !ghTabState.actionRuns.length) {
    bodyHtml += '<div class="gh-empty-card"><span style="color:var(--mut)">Loading GitHub data…</span></div>';
  } else if (sub === 'pulls') {
    bodyHtml += typeof renderGitHubPullsView === 'function' ? renderGitHubPullsView() : '';
  } else if (sub === 'issues') {
    bodyHtml += typeof renderGitHubIssuesView === 'function' ? renderGitHubIssuesView() : '';
  } else {
    bodyHtml += renderGitHubActionsView();
  }

  root.innerHTML = headerHtml + subnavHtml + renderGitHubComposer(binding) + bodyHtml;
}

function renderGitHubActionsView() {
  if (!ghTabState.actionRuns.length) {
    return '<div class="gh-empty-card"><strong>No workflow runs</strong><span style="color:var(--mut)">GitHub Actions runs for this repository will appear here.</span></div>';
  }
  return `<div class="gh-list">${ghTabState.actionRuns.map(run => {
    const concl = run.conclusion || run.status || 'queued';
    const pillCls = concl === 'success' ? 'ok' : (concl === 'failure' || concl === 'timed_out' || concl === 'cancelled') ? 'bad' : 'warn';
    return `<div class="gh-action-row">
      <div>
        <div class="gh-row-title">${esc(run.name || `Run #${run.id}`)}</div>
        <div class="gh-row-meta">
          <span class="pill ${pillCls}">${esc(concl)}</span>
          <span class="mono">${esc(run.head_branch || '')}</span>
          <span>#${esc(run.id)}</span>
          <span>${esc(run.created_at || '')}</span>
        </div>
      </div>
      <div class="gh-header-right">
        ${safeExternalLink(run.html_url, 'View')}
        <button type="button" class="btn sm" data-gh-rerun="${esc(run.id)}">Re-run</button>
      </div>
    </div>`;
  }).join('')}</div>`;
}

function bindGitHubTabEvents() {
  const tabsBar = document.querySelector('.tabs-bar');
  if (tabsBar) {
    tabsBar.addEventListener('click', e => {
      const btn = e.target.closest('[data-tab="github"]');
      if (btn && selectedRepoId && !(ghTabState.repoId === selectedRepoId && isGitHubTabInputActive())) {
        loadGitHubTab(selectedRepoId);
      }
    });
  }
  const root = $('github-content');
  if (!root) return;
  root.addEventListener('click', async e => {
    if (e.target.closest('[data-gh-open-settings]')) { openSettingsModal('integrations'); return; }
    if (e.target.closest('[data-gh-refresh]')) { await loadGitHubTab(selectedRepoId); return; }
    if (e.target.closest('[data-gh-toggle-pr-per-swarm]')) { await toggleGitHubPrPerSwarm(); return; }
    if (e.target.closest('[data-gh-close-composer]')) { ghTabState.openComposer = null; renderGitHubTab(); return; }
    const compBtn = e.target.closest('[data-gh-composer]');
    if (compBtn) { ghTabState.openComposer = compBtn.dataset.ghComposer; renderGitHubTab(); return; }
    const draftSw = e.target.closest('[data-gh-toggle-form-draft]');
    if (draftSw) {
      const form = draftSw.closest('form');
      const next = form.dataset.draft !== 'true';
      form.dataset.draft = next ? 'true' : 'false';
      draftSw.setAttribute('aria-checked', next ? 'true' : 'false');
      draftSw.classList.toggle('on', next);
      return;
    }
    const subBtn = e.target.closest('[data-gh-subview]');
    if (subBtn) {
      ghTabState.subview = subBtn.dataset.ghSubview;
      await refreshGitHubSubview(selectedRepoId);
      return;
    }
    const filBtn = e.target.closest('[data-gh-filter]');
    if (filBtn) {
      if (ghTabState.subview === 'pulls') ghTabState.prFilter = filBtn.dataset.ghFilter;
      else ghTabState.issueFilter = filBtn.dataset.ghFilter;
      await refreshGitHubSubview(selectedRepoId);
      return;
    }
    const rerunBtn = e.target.closest('[data-gh-rerun]');
    if (rerunBtn) { await rerunGitHubWorkflow(Number(rerunBtn.dataset.ghRerun)); return; }
    if (typeof handleGitHubDetailClick === 'function') await handleGitHubDetailClick(e);
  });

  root.addEventListener('change', e => {
    if (e.target.id === 'gh-merge-method') ghTabState.mergeMethod = e.target.value;
  });

  root.addEventListener('submit', async e => {
    if (e.target.id === 'gh-new-issue-form') { e.preventDefault(); await submitCreateGitHubIssue(e.target); return; }
    if (e.target.id === 'gh-new-pr-form') { e.preventDefault(); await submitCreateGitHubPr(e.target); return; }
    if (e.target.id === 'gh-push-pr-form') { e.preventDefault(); await submitPushAndOpenPr(e.target); return; }
    if (typeof handleGitHubDetailSubmit === 'function') await handleGitHubDetailSubmit(e);
  });
}

bindGitHubTabEvents();
