// =========================================================
// INTERACTIONS
// =========================================================
async function registerRepoPath(rawPath) {
  const path = String(rawPath || '').trim();
  if (!path) return false;
  const r = await apiFetch('/api/repos', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ path })
  });
  if (!r) return false;
  if (r.ok) {
    const repo = await r.json();
    $('add-repo-path').value = '';
    $('add-repo-form').classList.remove('open');
    selectedRepoId = repo.id;
    toast(`Added ${repo.name}`);
    setViewMode('repo');
    await loadRepos();
    return true;
  }
  toast(await r.text(), 'err');
  return false;
}

async function pickRepoFolderNative() {
  if (!isDesktopApp()) return false;
  const btn = $('browse-repo-btn');
  if (btn) {
    btn.disabled = true;
    btn.textContent = 'Opening…';
  }
  try {
    const picked = await window.__TAURI__.core.invoke('pick_repo_folder');
    if (typeof picked !== 'string' || !picked.trim()) return false;
    const ok = await registerRepoPath(picked);
    if (!ok) $('add-repo-path').value = picked.trim();
    return ok;
  } catch (err) {
    const msg = err && typeof err === 'object' && err.message ? err.message : String(err || 'Failed to open folder picker');
    toast(msg, 'err');
    return false;
  } finally {
    if (btn) {
      btn.disabled = false;
      btn.textContent = 'Browse…';
    }
  }
}

$('toggle-add-repo').onclick = () => {
  syncDesktopUi();
  if ($('new-project-form')) $('new-project-form').classList.remove('open');
  $('add-repo-form').classList.toggle('open');
  if ($('add-repo-form').classList.contains('open')) {
    if (isDesktopApp() && $('browse-repo-btn')) $('browse-repo-btn').focus();
    else $('add-repo-path').focus();
  }
};
$('browse-repo-btn').onclick = () => { pickRepoFolderNative(); };
$('cancel-add-repo').onclick = () => $('add-repo-form').classList.remove('open');

$('add-repo-form').onsubmit = async e => {
  e.preventDefault();
  await registerRepoPath($('add-repo-path').value);
};

function formatNewProjectError(raw) {
  const cleaned = String(raw || '').replace(/^(?:invalid path|invalid configuration):\s*/gi, '').trim();
  if (/invalid project name/i.test(cleaned)) {
    return 'Project names can only use letters, numbers, - and _ (no leading dots or slashes).';
  }
  if (/already contains a git repository/i.test(cleaned)) {
    return 'That folder already contains a git repository.';
  }
  return cleaned || 'Failed to create project.';
}

function setNewProjectError(msg) {
  const errEl = $('new-project-error');
  if (!errEl) return;
  const text = String(msg || '').trim();
  errEl.textContent = text;
  errEl.classList.toggle('show', Boolean(text));
}

function resolveNewProjectTargetPath(parentPath, projectName) {
  const cleanParent = String(parentPath || '').trim().replace(/[\\/]+$/, '');
  const cleanName = String(projectName || '').trim();
  if (!cleanParent) return cleanName;
  if (!cleanName) return cleanParent;
  const sep = cleanParent.includes('\\') && !cleanParent.includes('/') ? '\\' : '/';
  const lowerParent = cleanParent.toLowerCase();
  const suffix = (sep + cleanName).toLowerCase();
  return lowerParent.endsWith(suffix) ? cleanParent : `${cleanParent}${sep}${cleanName}`;
}

if ($('toggle-new-project')) {
  $('toggle-new-project').onclick = () => {
    $('add-repo-form').classList.remove('open');
    const form = $('new-project-form');
    if (!form) return;
    form.classList.toggle('open');
    setNewProjectError('');
    if (form.classList.contains('open') && $('new-project-name')) $('new-project-name').focus();
  };
}
if ($('cancel-new-project')) {
  $('cancel-new-project').onclick = () => {
    setNewProjectError('');
    if ($('new-project-form')) $('new-project-form').classList.remove('open');
  };
}
if ($('new-project-form')) {
  $('new-project-form').onsubmit = async e => {
    e.preventDefault();
    const rawName = $('new-project-name') ? $('new-project-name').value.trim() : '';
    const rawPath = $('new-project-path') ? $('new-project-path').value.trim() : '';
    if (!rawPath) {
      setNewProjectError('Parent folder / path is required.');
      return;
    }
    const targetPath = resolveNewProjectTargetPath(rawPath, rawName);
    setNewProjectError('');
    const submitBtn = $('submit-new-project');
    if (submitBtn) submitBtn.disabled = true;
    try {
      const payload = rawName ? { path: targetPath, name: rawName } : { path: targetPath };
      const r = await apiFetch('/api/repos/create', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(payload)
      });
      if (!r) return;
      if (r.ok) {
        const repo = await r.json();
        if ($('new-project-name')) $('new-project-name').value = '';
        if ($('new-project-path')) $('new-project-path').value = '';
        setNewProjectError('');
        $('new-project-form').classList.remove('open');
        selectedRepoId = repo.id;
        toast(`Created ${repo.name}`);
        const reposResp = await apiFetch('/api/repos');
        if (reposResp && reposResp.ok) {
          repos = (await reposResp.json()).repos || [];
          renderRepos();
        }
        await loadBoardCards();
        setViewMode('repo');
        await loadRepoState(repo.id, { forceTab: 'advisor' });
      } else {
        const rawErr = typeof extractApiErrorMessage === 'function'
          ? extractApiErrorMessage(await r.text(), `Create project failed (HTTP ${r.status})`)
          : ((await r.text()).trim() || `Create project failed (HTTP ${r.status})`);
        const msg = formatNewProjectError(rawErr);
        setNewProjectError(msg);
        toast(msg, 'err');
      }
    } finally {
      if (submitBtn) submitBtn.disabled = false;
    }
  };
}

$('repo-list').addEventListener('click', async e => {
  const del = e.target.closest('[data-del-repo]');
  if (del) {
    e.stopPropagation();
    const id = del.dataset.delRepo;
    if (!(await confirmRemoveRepo(id))) return;
    const r = await apiFetch(`/api/repos/${encodeURIComponent(id)}`, { method: 'DELETE' });
    if (!r) return;
    if (r.ok) {
      toast('Removed repository');
      if (selectedRepoId === id) { selectedRepoId = null; selectedRunId = null; setViewMode('board'); }
      await loadRepos();
    } else toast(await r.text(), 'err');
    return;
  }
  const item = e.target.closest('[data-repo]');
  if (item) {
    const repoId = item.dataset.repo;
    closeMobileDrawer();
    setViewMode('repo');
    await loadRepoState(repoId, { autoPickTab: true });
    if (activeTab === 'linear' && typeof loadLinearTab === 'function') {
      loadLinearTab(repoId, true);
    }
  }
});

document.querySelectorAll('.tabs-bar .tab-btn[data-tab="linear"]').forEach(btn => {
  btn.addEventListener('click', () => {
    if (selectedRepoId && typeof loadLinearTab === 'function') {
      loadLinearTab(selectedRepoId, false);
    }
  });
});

$('run-picker').onchange = async () => {
  selectedRunId = $('run-picker').value;
  renderHeader();
  if (selectedRepoId && selectedRunId) {
    connectRunWs(selectedRepoId, selectedRunId);
    await loadRunBoard(selectedRepoId, selectedRunId);
  }
};

$('advisor-input').addEventListener('keydown', e => {
  if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); $('advisor-form').requestSubmit(); }
});

$('advisor-form').onsubmit = async e => {
  e.preventDefault();
  if (!selectedRepoId) return;
  const text = $('advisor-input').value.trim();
  if (!text && !pendingAttachments.length) return;
  $('advisor-send').disabled = true;
  const payload = { text };
  if (pendingAttachments.length) {
    payload.attachments = pendingAttachments.map(a => ({
      filename: a.filename, mime_type: a.mime_type, data_base64: a.data_base64
    }));
  }
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/advisor/message`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(payload)
  });
  if (!r) { $('advisor-send').disabled = false; return; }
  if (r.ok) {
    $('advisor-input').value = '';
    pendingAttachments = [];
    renderPendingAttachments();
    liveStream = { text: '', steps: [] };
    autoScrollAdvisor = true;
    await loadRepoState(selectedRepoId);
  } else {
    $('advisor-send').disabled = false;
    toast(await r.text(), 'err');
  }
};

$('steer-form').onsubmit = async e => {
  e.preventDefault();
  if (!selectedRepoId) return;
  const message = $('steer-input').value.trim();
  if (!message) return;
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/swarm/steer`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ message })
  });
  if (r && r.ok) {
    $('steer-input').value = '';
    toast('Steer posted to #main');
    if (selectedRunId) await loadRunBoard(selectedRepoId, selectedRunId);
  } else if (r) toast(await r.text(), 'err');
};

$('new-session-btn').onclick = async () => {
  if (!selectedRepoId) return;
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/advisor/new-session`, { method: 'POST' });
  if (r && r.ok) { toast('Fresh Advisor session started'); await loadRepoState(selectedRepoId); }
  else if (r) toast(await r.text(), 'err');
};

$('stop-swarm-btn').onclick = () => confirmStopRun();

$('chat-feed').addEventListener('input', e => {
  const note = e.target.closest('[data-int-note]');
  if (note) {
    const cid = note.dataset.intNote, qid = note.dataset.qid;
    if (interviewDrafts[cid] && interviewDrafts[cid][qid]) interviewDrafts[cid][qid].custom_note = note.value;
    return;
  }
  const bf = e.target.closest('[data-brief-field]');
  if (bf && briefDrafts[bf.dataset.briefFor]) briefDrafts[bf.dataset.briefFor][bf.dataset.briefField] = bf.value;
});

$('chat-feed').addEventListener('click', async e => {
  const starter = e.target.closest('[data-starter-prompt]');
  if (starter) {
    const inp = $('advisor-input');
    if (inp && !inp.disabled) {
      inp.value = starter.dataset.starterPrompt || '';
      inp.focus();
    }
    return;
  }
  const revertMech = e.target.closest('[data-revert-mechanic]');
  if (revertMech && selectedRepoId) {
    const mechId = revertMech.dataset.revertMechanic;
    revertMech.disabled = true;
    revertMech.textContent = 'Reverting…';
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/mechanic/${encodeURIComponent(mechId)}/revert`, {
      method: 'POST'
    });
    if (r && r.ok) {
      toast('Mechanic change reverted cleanly');
      await loadRepoState(selectedRepoId);
    } else if (r) {
      revertMech.disabled = false;
      revertMech.textContent = 'Undo / Revert';
      toast((await r.text()).trim() || 'Revert failed', 'err');
    }
    return;
  }
  const lb = e.target.closest('[data-open-lightbox]');
  if (lb) { openLightbox(lb.dataset.openLightbox, lb.dataset.attName); return; }

  const opt = e.target.closest('[data-int-opt]');
  if (opt) {
    const cid = opt.dataset.intOpt, qid = opt.dataset.qid, label = opt.dataset.label, multi = opt.dataset.multi === '1';
    const d = interviewDrafts[cid] && interviewDrafts[cid][qid];
    if (d) {
      d.selected = multi
        ? (d.selected.includes(label) ? d.selected.filter(x => x !== label) : [...d.selected, label])
        : [label];
      renderAdvisorChat();
    }
    return;
  }
  const subInt = e.target.closest('[data-submit-interview]');
  if (subInt) {
    const cid = subInt.dataset.submitInterview;
    const answers = Object.entries(interviewDrafts[cid] || {}).map(([question_id, v]) => ({
      question_id, selected: v.selected || [], custom_note: (v.custom_note || '').trim() || null
    }));
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/interviews/${encodeURIComponent(cid)}/submit`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ answers, use_recommended: false })
    });
    if (r && r.ok) { liveStream = { text: '', steps: [] }; await loadRepoState(selectedRepoId); }
    else if (r) toast(await r.text(), 'err');
    return;
  }
  const recInt = e.target.closest('[data-recommend-interview]');
  if (recInt) {
    const cid = recInt.dataset.recommendInterview;
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/interviews/${encodeURIComponent(cid)}/submit`, {
      method: 'POST', headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ use_recommended: true })
    });
    if (r && r.ok) { liveStream = { text: '', steps: [] }; await loadRepoState(selectedRepoId); }
    else if (r) toast(await r.text(), 'err');
    return;
  }
  const dismissInt = e.target.closest('[data-dismiss-interview]');
  if (dismissInt) {
    const cid = dismissInt.dataset.dismissInterview;
    await dismissInterviewFromAction(selectedRepoId, cid);
    return;
  }
  const bpOpen = e.target.closest('[data-bp-open]');
  if (bpOpen && typeof openBlueprintDrawer === 'function') {
    await openBlueprintDrawer(selectedRepoId, bpOpen.dataset.bpOpen, bpOpen.dataset.bpTab || 'spec');
    return;
  }
  const bpChal = e.target.closest('[data-bp-challenge]');
  if (bpChal && typeof challengeBlueprintFromAction === 'function') {
    await challengeBlueprintFromAction(selectedRepoId, bpChal.dataset.bpChallenge);
    return;
  }
  const bpAddr = e.target.closest('[data-bp-address]');
  if (bpAddr && typeof addressBlueprintFindingsFromAction === 'function') {
    await addressBlueprintFindingsFromAction(selectedRepoId, bpAddr.dataset.bpAddress);
    return;
  }
  const review = e.target.closest('[data-review-brief]');
  if (review) {
    const bid = review.dataset.reviewBrief;
    const briefObj = repoSnap && (repoSnap.briefs || []).find(b => b.id === bid);
    await openPlanBriefDrawer(selectedRepoId, bid, briefObj || null);
    return;
  }
  const launch = e.target.closest('[data-launch-brief]');
  if (launch) {
    const bid = launch.dataset.launchBrief;
    await launchBriefFromAction(selectedRepoId, bid);
    return;
  }
  const dismiss = e.target.closest('[data-dismiss-brief]');
  if (dismiss) {
    const bid = dismiss.dataset.dismissBrief;
    await dismissBriefFromAction(selectedRepoId, bid);
    return;
  }
  const openRun = e.target.closest('[data-open-run]');
  if (openRun && openRun.dataset.openRun) {
    selectedRunId = openRun.dataset.openRun;
    renderHeader();
    connectRunWs(selectedRepoId, selectedRunId);
    await loadRunBoard(selectedRepoId, selectedRunId);
    setTab('overview');
  }
});

// Memory drawer
function syncMemoryEditor() {
  if (!repoSnap) return;
  $('tab-mem-repo').className = `btn sm ${memScope === 'repo' ? 'primary' : ''}`;
  $('tab-mem-user').className = `btn sm ${memScope === 'user' ? 'primary' : ''}`;
  $('memory-editor').value = memScope === 'repo' ? (repoSnap.repo_memory || '') : (repoSnap.user_memory || '');
  updateLineCounter();
}
function updateLineCounter() {
  const max = memScope === 'repo' ? 120 : 80;
  const lines = $('memory-editor').value.trim() ? $('memory-editor').value.trim().split('\n').length : 0;
  $('memory-lines').textContent = `${lines} / ${max} lines`;
  $('memory-lines').className = `pill ${lines > max ? 'warn' : 'mut'}`;
}
$('memory-btn').onclick = () => { $('memory-drawer').classList.add('open'); syncMemoryEditor(); };
$('close-memory').onclick = () => $('memory-drawer').classList.remove('open');
$('memory-drawer').onclick = e => { if (e.target === $('memory-drawer')) $('memory-drawer').classList.remove('open'); };
$('tab-mem-repo').onclick = () => { memScope = 'repo'; syncMemoryEditor(); };
$('tab-mem-user').onclick = () => { memScope = 'user'; syncMemoryEditor(); };
$('memory-editor').oninput = updateLineCounter;
$('save-memory').onclick = async () => {
  if (!selectedRepoId) return;
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/memory`, {
    method: 'PUT', headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ scope: memScope, content: $('memory-editor').value })
  });
  if (r && r.ok) {
    const saved = await r.json();
    if (memScope === 'repo') repoSnap.repo_memory = saved.content;
    else repoSnap.user_memory = saved.content;
    toast(`Saved ${memScope} memory`);
  } else if (r) toast(await r.text(), 'err');
};

