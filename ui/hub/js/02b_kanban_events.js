// =========================================================
// KANBAN BOARD EVENTS
// =========================================================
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
  if (col === 'plan' && kind === 'blueprint' && cardId && typeof openBlueprintDrawer === 'function') {
    await openBlueprintDrawer(repoId, cardId, 'spec');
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
