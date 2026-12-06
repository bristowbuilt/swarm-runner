// =========================================================
// KANBAN BOARD ("ALL WORK") + MULTI-TICKET BATCH LAUNCH
// =========================================================
function isSelectableBriefCard(card) {
  return Boolean(card && card.column === 'plan' && (card.kind === 'brief' || card.kind === 'brief_ready'));
}

function getBatchOrderMap() {
  const map = new Map();
  let idx = 1;
  for (const id of selectedCampaignBriefIds) {
    map.set(id, idx++);
  }
  return map;
}

// The brief `id` starts after, if that one is still in the Batch.
function batchAfter(id) {
  const after = batchStartsAfter.get(id);
  return after && selectedCampaignBriefIds.has(after) ? after : '';
}

// Whether starting `id` after `after` would make a loop (`after` already waits on `id`).
function batchOrderLoops(id, after) {
  for (let cur = after, n = 0; cur && n <= MAX_CAMPAIGN_TICKETS; cur = batchAfter(cur), n++) {
    if (cur === id) return true;
  }
  return false;
}

// Forgets the order of, and any order pointing at, a brief that has left the Batch, so putting
// the brief back cannot bring back a choice that now makes a loop.
function pruneBatchOrder() {
  for (const [id, after] of batchStartsAfter) {
    if (!selectedCampaignBriefIds.has(id) || !selectedCampaignBriefIds.has(after)) batchStartsAfter.delete(id);
  }
}

function setBatchStagingMode(active, { rerender = true } = {}) {
  batchStagingMode = Boolean(active);
  if (rerender) {
    renderKanbanBoard();
    renderCampaignBar();
  }
}

function clearCampaignSelection({ rerender = true, exitStaging = true } = {}) {
  selectedCampaignRepoId = null;
  selectedCampaignRepoName = '';
  selectedCampaignBriefIds = new Set();
  batchStartsAfter = new Map();
  if (exitStaging) batchStagingMode = false;
  if (rerender) {
    renderKanbanBoard();
    renderCampaignBar();
  }
}

function pruneCampaignSelection() {
  if (!selectedCampaignBriefIds.size) return;
  const validIds = new Set(
    boardCards
      .filter(c => isSelectableBriefCard(c) && (!selectedCampaignRepoId || c.repo_id === selectedCampaignRepoId))
      .map(c => c.id)
  );
  for (const id of Array.from(selectedCampaignBriefIds)) {
    if (!validIds.has(id)) selectedCampaignBriefIds.delete(id);
  }
  if (!selectedCampaignBriefIds.size) {
    selectedCampaignRepoId = null;
    selectedCampaignRepoName = '';
  } else if (selectedCampaignRepoId) {
    const repo = repos.find(r => r.id === selectedCampaignRepoId);
    if (repo) selectedCampaignRepoName = repo.name;
  }
}

function toggleCampaignBrief(briefId, repoId, repoName, addToBatch, { activateStaging = false } = {}) {
  if (!briefId || !repoId) return;
  if (addToBatch) {
    if (selectedCampaignRepoId && selectedCampaignRepoId !== repoId && selectedCampaignBriefIds.size > 0) {
      selectedCampaignBriefIds = new Set([briefId]);
      selectedCampaignRepoId = repoId;
      selectedCampaignRepoName = repoName || repoId;
      if (activateStaging) batchStagingMode = true;
      toast(`Switched Batch to ${selectedCampaignRepoName} (1 repo per Batch)`);
    } else {
      if (selectedCampaignBriefIds.size >= MAX_CAMPAIGN_TICKETS && !selectedCampaignBriefIds.has(briefId)) {
        toast(`Max ${MAX_CAMPAIGN_TICKETS} briefs per Batch`, 'err');
        renderKanbanBoard();
        renderCampaignBar();
        return;
      }
      selectedCampaignRepoId = repoId;
      selectedCampaignRepoName = repoName || selectedCampaignRepoName || repoId;
      selectedCampaignBriefIds.add(briefId);
      if (activateStaging) batchStagingMode = true;
    }
  } else {
    selectedCampaignBriefIds.delete(briefId);
    if (!selectedCampaignBriefIds.size) {
      selectedCampaignRepoId = null;
      selectedCampaignRepoName = '';
    }
  }
  renderKanbanBoard();
  renderCampaignBar();
}

function selectAllBatchForRepo(repoId, repoName) {
  if (!repoId) return;
  const visible = boardFilterRepo === 'all'
    ? boardCards
    : boardCards.filter(c => c.repo_id === boardFilterRepo);
  const eligible = visible.filter(c => isSelectableBriefCard(c) && c.repo_id === repoId);
  if (!eligible.length) return;
  if (selectedCampaignRepoId && selectedCampaignRepoId !== repoId) {
    selectedCampaignBriefIds = new Set();
  }
  selectedCampaignRepoId = repoId;
  selectedCampaignRepoName = repoName || (eligible[0] && eligible[0].repo_name) || repoId;
  batchStagingMode = true;
  for (const card of eligible) {
    if (selectedCampaignBriefIds.size >= MAX_CAMPAIGN_TICKETS) break;
    selectedCampaignBriefIds.add(card.id);
  }
  if (eligible.length > MAX_CAMPAIGN_TICKETS) {
    toast(`Max ${MAX_CAMPAIGN_TICKETS} briefs per Batch — added first ${MAX_CAMPAIGN_TICKETS}`);
  }
  renderKanbanBoard();
  renderCampaignBar();
}

function renderCampaignBar() {
  const bar = $('campaign-bar');
  const scrollEl = $('board-scroll');
  if (!bar) return;
  const count = selectedCampaignBriefIds.size;
  const shouldShow = batchStagingMode || (count > 0 && Boolean(selectedCampaignRepoId));
  if (!shouldShow) {
    bar.classList.remove('show');
    if (scrollEl) scrollEl.classList.remove('has-selection');
    return;
  }
  bar.classList.add('show');
  if (scrollEl) scrollEl.classList.add('has-selection');
  const repoEl = $('campaign-bar-repo');
  const filterRepoObj = boardFilterRepo !== 'all' ? repos.find(r => r.id === boardFilterRepo) : null;
  const displayRepo = selectedCampaignRepoName || selectedCampaignRepoId || (filterRepoObj && filterRepoObj.name) || '';
  if (repoEl) {
    repoEl.textContent = displayRepo || 'Any 1 repo';
    repoEl.style.display = 'inline-flex';
  }
  $('campaign-bar-count').textContent = `${count} ticket${count === 1 ? '' : 's'} in Batch`;
  const launchBtn = $('campaign-launch-btn');
  const clearBtn = $('campaign-clear-btn');
  const hint = $('campaign-bar-hint');
  if (campaignLaunchInFlight) {
    launchBtn.disabled = true;
    clearBtn.disabled = true;
    launchBtn.textContent = 'Launching Batch…';
    launchBtn.title = 'Launching multi-ticket Batch';
    hint.textContent = 'Seeding channels & Batch tracks…';
  } else if (count === 0) {
    launchBtn.disabled = true;
    clearBtn.disabled = false;
    launchBtn.textContent = 'Launch Batch';
    launchBtn.title = 'Add at least 2 briefs from the same repository to launch a Batch';
    hint.textContent = `Click any Plan card to stage 2–${MAX_CAMPAIGN_TICKETS} briefs from 1 repo`;
  } else if (count < 2) {
    launchBtn.disabled = true;
    clearBtn.disabled = false;
    launchBtn.textContent = 'Launch Batch';
    launchBtn.title = 'Add at least 2 briefs from the same repository to launch a Batch';
    hint.textContent = 'Add 1 more brief from this repo to launch Batch';
  } else {
    launchBtn.disabled = false;
    clearBtn.disabled = false;
    launchBtn.textContent = 'Launch Batch';
    launchBtn.title = `Launch ${count} staged briefs as 1 coordinated Batch`;
    hint.textContent = `Parallel worktrees · 1 coordinator · max ${MAX_CAMPAIGN_TICKETS} tickets`;
  }
}

async function launchSelectedCampaign() {
  if (campaignLaunchInFlight || !selectedCampaignRepoId || selectedCampaignBriefIds.size < 2) return;
  const repoId = selectedCampaignRepoId;
  const validBriefIds = new Set(
    boardCards
      .filter(c => isSelectableBriefCard(c) && c.repo_id === repoId)
      .map(c => c.id)
  );
  const briefIds = Array.from(selectedCampaignBriefIds).filter(id => validBriefIds.has(id));
  if (briefIds.length < 2) {
    toast('Select at least 2 pending briefs from the same repository for a Batch.', 'err');
    pruneCampaignSelection();
    renderKanbanBoard();
    renderCampaignBar();
    return;
  }
  campaignLaunchInFlight = true;
  renderCampaignBar();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/briefs/launch-group`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        brief_ids: briefIds,
        depends_on: Object.fromEntries(briefIds.filter(batchAfter).map(id => [id, [batchAfter(id)]]))
      })
    });
    if (!r) return;
    if (r.ok) {
      const run = await r.json();
      clearCampaignSelection({ rerender: false });
      toast(`Launched Batch ${run.title || run.run_id}`);
      const reposResp = await apiFetch('/api/repos');
      if (reposResp && reposResp.ok) {
        repos = (await reposResp.json()).repos || [];
      }
      await loadBoardCards();
      selectedRepoId = repoId;
      selectedRunId = run.run_id;
      setViewMode('repo');
      await loadRepoState(repoId, { forceRunId: run.run_id, forceTab: 'overview' });
    } else {
      const errText = (await r.text()).trim();
      if (r.status === 409) {
        toast(errText || 'A swarm is already running on this repository.', 'err');
      } else {
        toast(errText || `Failed to launch Batch (HTTP ${r.status})`, 'err');
      }
    }
  } finally {
    campaignLaunchInFlight = false;
    renderCampaignBar();
  }
}

async function loadBoardCards() {
  const r = await apiFetch('/api/board');
  if (!r || !r.ok) return;
  const data = await r.json();
  boardCards = data.cards || [];
  pruneCampaignSelection();
  $('board-count-pill').textContent = String(boardCards.length);
  renderBoardFilters();
  renderKanbanBoard();
  renderCampaignBar();
  syncOpenPlanDrawerFromBoard();
}

function renderBoardFilters() {
  const wrap = $('board-filters');
  const btns = [`<button class="btn sm ghost ${boardFilterRepo === 'all' ? 'active' : ''}" data-bfilter="all">All Repos (${boardCards.length})</button>`];
  for (const r of repos) {
    const cnt = boardCards.filter(c => c.repo_id === r.id).length;
    btns.push(`<button class="btn sm ghost ${boardFilterRepo === r.id ? 'active' : ''}" data-bfilter="${esc(r.id)}">${esc(r.name)} (${cnt})</button>`);
  }
  wrap.innerHTML = btns.join('');
}

function resolveBatchSelectAllTarget(selectablePlanCards) {
  if (!selectablePlanCards.length) return null;
  let targetRepoId = selectedCampaignRepoId || (boardFilterRepo !== 'all' ? boardFilterRepo : null);
  if (!targetRepoId) {
    const countsByRepo = new Map();
    for (const c of selectablePlanCards) {
      countsByRepo.set(c.repo_id, (countsByRepo.get(c.repo_id) || 0) + 1);
    }
    for (const [rid, cnt] of countsByRepo.entries()) {
      if (cnt >= 2) {
        targetRepoId = rid;
        break;
      }
    }
  }
  if (!targetRepoId) return null;
  const cards = selectablePlanCards.filter(c => c.repo_id === targetRepoId);
  if (cards.length < 2) return null;
  return {
    repoId: targetRepoId,
    repoName: (cards[0] && cards[0].repo_name) || selectedCampaignRepoName || targetRepoId,
    cards
  };
}

function renderKanbanBoard() {
  const cols = [
    { key: 'plan', label: 'Plan', sub: 'Ideas & ready briefs', cls: '' },
    { key: 'in_progress', label: 'In Progress', sub: 'AI team actively working', cls: 'progress' },
    { key: 'needs_you', label: 'Needs You', sub: 'Quick input or visual check', cls: 'need' },
    { key: 'done', label: 'Done', sub: 'Verified & finished', cls: '' }
  ];
  const filtered = boardFilterRepo === 'all'
    ? boardCards
    : boardCards.filter(c => c.repo_id === boardFilterRepo);
  const orderMap = getBatchOrderMap();
  pruneBatchOrder();

  $('kanban-grid').innerHTML = cols.map(col => {
    const items = filtered.filter(c => c.column === col.key);
    const isPlanCol = col.key === 'plan';
    const selectablePlanCards = isPlanCol ? items.filter(isSelectableBriefCard) : [];
    const colStaging = isPlanCol && batchStagingMode;

    let planHeaderBtn = '';
    if (isPlanCol) {
      if (batchStagingMode) {
        const exitLabel = selectedCampaignBriefIds.size > 0 ? 'Done Staging' : 'Cancel Batch';
        planHeaderBtn = `<button type="button" class="k-col-batch-btn active" data-batch-mode="exit">${exitLabel}</button>`;
      } else if (selectablePlanCards.length >= 2) {
        planHeaderBtn = `<button type="button" class="k-col-batch-btn" data-batch-mode="enter">New Batch</button>`;
      }
    }

    let stagingBanner = '';
    if (colStaging) {
      const target = resolveBatchSelectAllTarget(selectablePlanCards);
      let selectAllBtn = '';
      if (target) {
        const capCount = Math.min(target.cards.length, MAX_CAMPAIGN_TICKETS);
        const selectedForTarget = selectedCampaignRepoId === target.repoId
          ? target.cards.filter(c => selectedCampaignBriefIds.has(c.id)).length
          : 0;
        const allAdded = selectedForTarget >= capCount;
        selectAllBtn = `<button type="button" class="k-batch-select-all" data-batch-select-all="${esc(target.repoId)}" data-batch-select-all-name="${esc(target.repoName)}" title="Add up to ${MAX_CAMPAIGN_TICKETS} briefs from ${esc(target.repoName)}" ${allAdded ? 'disabled' : ''}>${allAdded ? 'All Selected' : `Select All (${capCount})`}</button>`;
      }
      stagingBanner = `<div class="k-batch-staging-bar" role="status">
        <span class="k-batch-staging-hint">Click any Plan card to add or remove from Batch · max ${MAX_CAMPAIGN_TICKETS} tickets · 1 repo</span>
        ${selectAllBtn}
      </div>`;
    }

    const body = items.length
      ? items.map(c => {
          const pillCls = col.key === 'needs_you' ? 'warn' : col.key === 'in_progress' ? 'acc' : col.key === 'done' ? 'ok' : 'mut';
          const bar = col.key === 'in_progress' ? '<div class="spectrum-line"></div>' : '';
          const selectable = isSelectableBriefCard(c);
          const isSelected = selectable && selectedCampaignRepoId === c.repo_id && selectedCampaignBriefIds.has(c.id);
          const orderNum = isSelected ? (orderMap.get(c.id) || 0) : 0;
          const isOtherRepo = selectable && Boolean(selectedCampaignRepoId) && selectedCampaignBriefIds.size > 0 && c.repo_id !== selectedCampaignRepoId;
          const cardTitleAttr = isOtherRepo
            ? ` title="Different repo — clicking switches the Batch to ${esc(c.repo_name)}"`
            : (selectable && batchStagingMode
              ? ` title="${isSelected ? `Remove from Batch (#${orderNum})` : 'Click to add to Batch'}"`
              : '');
          const footBadge = isSelected
            ? `<span class="pill k-batch-order">Batch #${orderNum}</span>`
            : `<span class="pill ${pillCls}">${esc(c.badge)}</span>`;
          // Order within the Batch: the other briefs in it that do not already wait on this one.
          const afterOptions = isSelected
            ? items.filter(o => o.id !== c.id && o.repo_id === c.repo_id && selectedCampaignBriefIds.has(o.id) && !batchOrderLoops(c.id, o.id))
            : [];
          const afterPicker = afterOptions.length
            ? `<label class="k-batch-after" title="This brief's work is added to your project only after the one you pick">Starts after
                <select data-batch-after="${esc(c.id)}">
                  <option value="">nothing (right away)</option>
                  ${afterOptions.map(o => `<option value="${esc(o.id)}"${batchAfter(c.id) === o.id ? ' selected' : ''}>#${orderMap.get(o.id) || 0} ${esc(o.title)}</option>`).join('')}
                </select>
              </label>`
            : '';
          const batchActionRow = selectable
            ? `<div class="k-card-batch-row">
                <button type="button" class="k-batch-btn ${isSelected ? 'in-batch' : ''}" data-batch-toggle="${esc(c.id)}" data-batch-repo="${esc(c.repo_id)}" data-batch-repo-name="${esc(c.repo_name)}" aria-pressed="${isSelected ? 'true' : 'false'}"${isOtherRepo ? ` title="Switches Batch to ${esc(c.repo_name)}"` : ''}>${isSelected ? `✓ In Batch #${orderNum}` : '+ Add to Batch'}</button>
                ${afterPicker}
              </div>`
            : '';
          let metaRow = '';
          if (col.key === 'plan' && c.kind === 'brief' && c.brief) {
            const tier = c.brief.proof_tier || 'stateful';
            const mode = c.brief.workflow_mode || 'standard';
            const tierShort = typeof getPddGuide === 'function' ? getPddGuide(tier).short : tier;
            const modeShort = typeof getWorkflowGuide === 'function' ? getWorkflowGuide(mode).short : mode;
            const decCount = Array.isArray(c.brief.locked_decisions) ? c.brief.locked_decisions.length : 0;
            metaRow = `<div class="k-card-meta"><span class="pill acc">${esc(modeShort)} · ${esc(tierShort)}</span><span class="pill mut">${decCount} locked</span></div>`;
          }
          const cardClasses = [
            'k-card',
            col.cls,
            isSelected ? 'selected' : '',
            selectable && batchStagingMode ? 'staging-card' : '',
            isOtherRepo ? 'k-card-other-repo' : ''
          ].filter(Boolean).join(' ');
          return `<div class="${cardClasses}" data-bcard-id="${esc(c.id)}" data-bcard-col="${esc(c.column)}" data-bcard-kind="${esc(c.kind)}" data-bcard-repo="${esc(c.repo_id)}" data-bcard-repo-name="${esc(c.repo_name)}" data-bcard-brief="${esc(c.id)}" data-bcard-selectable="${selectable ? '1' : '0'}" data-bcard-tab="${esc(c.target_tab)}" data-bcard-run="${esc(c.run_id || '')}"${cardTitleAttr}>
            ${bar}
            <div class="k-card-head">
              <div class="k-card-title">${esc(c.title)}</div>
            </div>
            <div class="k-card-sub">${esc(c.subtitle)}</div>
            ${metaRow}
            <div class="k-card-foot">
              <span>${esc(c.repo_name)}</span>
              ${footBadge}
            </div>
            ${batchActionRow}
          </div>`;
        }).join('')
      : `<div class="k-empty">Nothing in ${col.label}</div>`;
    return `<div class="k-col ${colStaging ? 'staging-active' : ''}">
      <div class="k-col-head">
        <div class="k-col-head-left"><div><span>${col.label}</span><span class="k-col-sub">${esc(col.sub)}</span></div><span class="k-col-count">${items.length}</span></div>
        ${planHeaderBtn}
      </div>
      ${stagingBanner}
      ${body}
    </div>`;
  }).join('');
}

$('board-filters').addEventListener('click', e => {
  const btn = e.target.closest('[data-bfilter]');
  if (!btn) return;
  boardFilterRepo = btn.dataset.bfilter;
  if (boardFilterRepo !== 'all' && selectedCampaignRepoId && boardFilterRepo !== selectedCampaignRepoId) {
    clearCampaignSelection({ rerender: false });
  }
  renderBoardFilters();
  renderKanbanBoard();
  renderCampaignBar();
});

$('kanban-grid').addEventListener('change', e => {
  const pick = e.target.closest('[data-batch-after]');
  if (!pick) return;
  if (pick.value) batchStartsAfter.set(pick.dataset.batchAfter, pick.value);
  else batchStartsAfter.delete(pick.dataset.batchAfter);
  renderKanbanBoard();
});

$('kanban-grid').addEventListener('click', async e => {
  // Choosing an order is not a click on the card.
  if (e.target.closest('.k-batch-after')) return;
  const modeBtn = e.target.closest('[data-batch-mode]');
  if (modeBtn) {
    e.stopPropagation();
    setBatchStagingMode(modeBtn.dataset.batchMode === 'enter');
    return;
  }
  const selectAllBtn = e.target.closest('[data-batch-select-all]');
  if (selectAllBtn) {
    e.stopPropagation();
    selectAllBatchForRepo(selectAllBtn.dataset.batchSelectAll, selectAllBtn.dataset.batchSelectAllName);
    return;
  }
  const batchBtn = e.target.closest('[data-batch-toggle]');
  if (batchBtn) {
    e.stopPropagation();
    const briefId = batchBtn.dataset.batchToggle;
    const repoId = batchBtn.dataset.batchRepo;
    const repoName = batchBtn.dataset.batchRepoName;
    const alreadyIn = selectedCampaignRepoId === repoId && selectedCampaignBriefIds.has(briefId);
    toggleCampaignBrief(briefId, repoId, repoName, !alreadyIn, { activateStaging: !alreadyIn });
    return;
  }
  const card = e.target.closest('[data-bcard-repo]');
  if (!card) return;
  if (batchStagingMode && card.dataset.bcardSelectable === '1') {
    const briefId = card.dataset.bcardBrief;
    const repoId = card.dataset.bcardRepo;
    const repoName = card.dataset.bcardRepoName;
    const alreadyIn = selectedCampaignRepoId === repoId && selectedCampaignBriefIds.has(briefId);
    toggleCampaignBrief(briefId, repoId, repoName, !alreadyIn);
    return;
  }
  const repoId = card.dataset.bcardRepo;
  const col = card.dataset.bcardCol || '';
  const kind = card.dataset.bcardKind || '';
  const cardId = card.dataset.bcardId || '';
  if (col === 'plan' && (kind === 'brief' || kind === 'brief_ready') && cardId) {
    await openPlanBriefDrawer(repoId, cardId);
    return;
  }
  if (col === 'plan' && kind === 'interview' && cardId) {
    await openPlanInterviewDrawer(repoId, cardId);
    return;
  }
  const targetTab = card.dataset.bcardTab || 'overview';
  const runId = card.dataset.bcardRun || null;
  setViewMode('repo');
  await loadRepoState(repoId, { forceRunId: runId, forceTab: targetTab });
});

$('campaign-clear-btn').onclick = () => clearCampaignSelection();
$('campaign-launch-btn').onclick = () => { launchSelectedCampaign(); };

$('board-ask-advisor').onclick = async () => {
  const targetRepo = (boardFilterRepo !== 'all' ? boardFilterRepo : selectedRepoId) || (repos[0] && repos[0].id);
  if (!targetRepo) {
    syncDesktopUi();
    $('add-repo-form').classList.add('open');
    if (isDesktopApp() && $('browse-repo-btn')) $('browse-repo-btn').focus();
    else $('add-repo-path').focus();
    toast('Add a repository first to chat with its Advisor.');
    return;
  }
  setViewMode('repo');
  await loadRepoState(targetRepo, { forceTab: 'advisor' });
  $('advisor-input').focus();
};

