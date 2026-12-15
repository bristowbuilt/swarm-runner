// =========================================================
// SIDEBAR: 4-STATE GROUPED REPOS
// =========================================================
function stageLabel(att) {
  const s = (att && att.stage) || 'idle';
  if (s === 'interrupted') return 'Interrupted · click Resume';
  if (s === 'paused') return 'Paused · click Resume';
  if (s === 'needs_signoff') return 'Approve PDD spec';
  if (s === 'needs_human') return 'Waiting on @human';
  if (s === 'needs_interview') return 'Answer interview';
  if (s === 'brief_ready') return 'Brief ready to launch';
  if (s === 'blueprint_draft') return 'Blueprint draft';
  if (s === 'planning') return 'Sizing swarm…';
  if (s === 'spec') return 'Spec & review…';
  if (s === 'building') return 'Building…';
  if (s === 'reviewing') return 'Opus reviewing…';
  if (s === 'ready') return 'Ready · latest run done';
  if (att && (att.pending_blueprints || 0) > 0) return 'Blueprint workshop';
  if (att && att.advisor_busy) return 'Advisor thinking…';
  return 'Idle';
}

function bucketFor(att) {
  const s = (att && att.stage) || 'idle';
  if (s === 'interrupted' || s === 'paused' || s === 'needs_signoff' || s === 'needs_human' || s === 'needs_interview' || s === 'brief_ready' || s === 'blueprint_draft') return 'need';
  if (att && att.active_run_id) return 'run';
  return 'idle';
}

function renderRepos() {
  const list = $('repo-list');
  if (!repos.length) {
    list.innerHTML = '<div style="padding:14px 8px;color:var(--mut);font-size:12px">No repositories yet. Click <strong>+ Add</strong> above.</div>';
    return;
  }
  const groups = { need: [], run: [], idle: [] };
  for (const r of repos) groups[bucketFor(r.attention)].push(r);

  const renderGroup = (title, items) => {
    if (!items.length) return '';
    return `<div>
      <div class="repo-group-label">${title}</div>
      <div class="repo-group-items">${items.map(r => {
        const att = r.attention || {};
        const b = bucketFor(att);
        const dot = b === 'need' ? 'warn' : b === 'run' ? 'acc' : att.stage === 'ready' ? 'ok' : '';
        const isActive = viewMode === 'repo' && r.id === selectedRepoId;
        return `<div class="repo-item ${isActive ? 'active' : ''}" data-repo="${esc(r.id)}">
          <div class="repo-item-main">
            <div class="repo-item-title">
              <span class="dot ${dot}"></span>
              <span class="repo-item-name">${esc(r.name)}</span>
            </div>
            <div class="repo-item-sub">${esc(stageLabel(att))}</div>
          </div>
          <button class="repo-del" data-del-repo="${esc(r.id)}" title="Remove repository">×</button>
        </div>`;
      }).join('')}</div>
    </div>`;
  };

  list.innerHTML =
    renderGroup('Needs Attention', groups.need) +
    renderGroup('Running', groups.run) +
    renderGroup('Ready & Idle', groups.idle);
}

async function loadRepos() {
  const r = await apiFetch('/api/repos');
  if (!r || !r.ok) return;
  const data = await r.json();
  repos = data.repos || [];
  renderRepos();
  await loadBoardCards();
  if (desktopNavInFlight > 0) return;
  if (pendingDesktopNav) {
    const nav = pendingDesktopNav;
    pendingDesktopNav = null;
    await window.__swarmDesktopNavigate(nav);
    return;
  }
  if (repos.length && !repos.some(x => x.id === selectedRepoId)) {
    selectedRepoId = repos[0].id;
  }
  if (viewMode === 'repo' && selectedRepoId && repos.some(x => x.id === selectedRepoId)) {
    await loadRepoState(selectedRepoId, { autoPickTab: !repoSnap });
  } else {
    setViewMode('board');
  }
}

async function loadRepoState(repoId, opts = {}) {
  const switchedRepo = selectedRepoId !== repoId;
  selectedRepoId = repoId;
  localStorage.setItem('swarm_hub_repo', repoId);
  if (switchedRepo) {
    selectedRunId = null;
    runBoard = null;
    runPlan = null;
    diffSnap = null;
    liveStream = { text: '', steps: [] };
    pendingAttachments = [];
    renderPendingAttachments();
    if (typeof resetGitHubTabState === 'function') resetGitHubTabState();
  }
  renderRepos();

  const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/state`);
  if (!r || !r.ok) return;
  repoSnap = await r.json();

  const runs = repoSnap.runs || [];
  const activeRunId = repoSnap.attention && repoSnap.attention.active_run_id;
  if (opts.forceRunId && runs.some(x => x.run_id === opts.forceRunId)) {
    selectedRunId = opts.forceRunId;
  } else if (!selectedRunId || !runs.some(x => x.run_id === selectedRunId)) {
    selectedRunId = activeRunId || (runs[0] && runs[0].run_id) || null;
  }

  if (opts.forceTab) {
    setTab(opts.forceTab);
  } else if (opts.autoPickTab) {
    const st = repoSnap.attention && repoSnap.attention.stage;
    if (activeRunId && st !== 'needs_interview' && st !== 'brief_ready') setTab('overview');
    else setTab('advisor');
  }

  renderHeader();
  renderAdvisorChat();
  if (selectedRunId) {
    connectRunWs(repoId, selectedRunId);
    await loadRunBoard(repoId, selectedRunId);
  } else {
    closeRunWs();
    stopRunProgress();
    renderOverview();
    renderActivity();
    renderBlockerBanner();
  }
  if (activeTab === 'diff') await loadDiff(repoId);
  if (activeTab === 'github' && typeof loadGitHubTab === 'function') {
    await loadGitHubTab(repoId, { auto: !switchedRepo });
  }
  if (activeTab === 'linear' && typeof loadLinearTab === 'function' && (switchedRepo || opts.forceTab === 'linear')) {
    await loadLinearTab(repoId, switchedRepo);
  }
}

function renderHeader() {
  if (!repoSnap) return;
  const att = repoSnap.attention || {};
  $('active-repo-name').textContent = repoSnap.repo.name;
  $('active-repo-path').textContent = repoSnap.repo.path;
  syncMobileNav();
  $('memory-btn').disabled = false;
  $('new-session-btn').disabled = false;

  const pill = $('stage-pill');
  pill.style.display = 'inline-flex';
  pill.textContent = stageLabel(att);
  const b = bucketFor(att);
  pill.className = `pill ${b === 'need' ? 'warn' : b === 'run' ? 'acc' : att.stage === 'ready' ? 'ok' : 'mut'}`;

  const busy = !!att.advisor_busy;
  $('advisor-input').disabled = busy;
  $('advisor-send').disabled = busy;
  $('att-btn').disabled = busy;
  const advBadge = $('advisor-tab-badge');
  if (busy) {
    advBadge.style.display = 'inline-flex';
    advBadge.className = 'pill acc';
    advBadge.textContent = 'streaming';
  } else if ((att.pending_interviews || 0) + (att.pending_briefs || 0) + (att.pending_blueprints || 0) > 0) {
    advBadge.style.display = 'inline-flex';
    advBadge.className = 'pill warn';
    advBadge.textContent = att.pending_interviews ? 'interview' : att.pending_briefs ? 'brief' : 'blueprint';
  } else {
    advBadge.style.display = 'none';
  }

  const ovBadge = $('overview-tab-badge');
  if (att.active_run_id) {
    ovBadge.style.display = 'inline-flex';
    ovBadge.className = 'pill acc';
    ovBadge.textContent = 'live';
  } else {
    ovBadge.style.display = 'none';
  }

  $('stop-swarm-btn').style.display = att.active_run_id ? 'inline-flex' : 'none';
  $('steer-wrap').style.display = att.active_run_id ? 'block' : 'none';

  const runs = repoSnap.runs || [];
  const picker = $('run-picker');
  if (runs.length) {
    picker.style.display = 'inline-block';
    picker.innerHTML = runs.map(r =>
      `<option value="${esc(r.run_id)}" ${r.run_id === selectedRunId ? 'selected' : ''}>${r.status === 'running' ? '● ' : ''}${esc(r.title || r.run_id)}</option>`
    ).join('');
    const link = $('open-run-tab');
    link.href = `/runs/${encodeURIComponent(selectedRepoId)}/${encodeURIComponent(selectedRunId)}/`;
    link.style.display = 'inline-flex';
  } else {
    picker.style.display = 'none';
    $('open-run-tab').style.display = 'none';
  }
}

