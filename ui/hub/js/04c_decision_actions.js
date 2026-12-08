// =========================================================
// DECISION CARD ACTIONS & EVENT WIRING
// =========================================================
async function refreshHubAfterEscalation(repoId) {
  if (typeof loadBoardCards === 'function') await loadBoardCards();
  if (typeof apiFetch === 'function') {
    const r = await apiFetch('/api/repos');
    if (r && r.ok) {
      const data = await r.json();
      if (Array.isArray(data.repos)) {
        repos = data.repos;
        if (typeof renderRepos === 'function') renderRepos();
      }
    }
  }
  if (repoId && selectedRepoId === repoId && typeof loadRepoState === 'function') {
    await loadRepoState(repoId);
  } else if (typeof renderBlockerBanner === 'function') {
    renderBlockerBanner();
  }
}

async function resolveEscalation(repoId, escId, payload = {}, opts = {}) {
  if (!repoId || !escId) return false;
  if (decisionActionsInFlight.has(escId)) return false;

  const selectedOption = String(payload.selected_option || '').trim();
  const reply = String(payload.reply || '').trim();
  const useRecommended = Boolean(payload.use_recommended);
  let resolution = String(payload.resolution || '').trim();
  if (!resolution) {
    if (selectedOption && reply) resolution = `${selectedOption} — ${reply}`;
    else resolution = reply || selectedOption;
  }
  if (!useRecommended && !resolution) {
    toast('Select an option or enter a decision first', 'err');
    return false;
  }

  const body = { use_recommended: useRecommended };
  if (resolution) body.resolution = resolution;
  if (selectedOption) body.selected_option = selectedOption;
  if (reply) body.reply = reply;

  // Read before the await: a live re-render may replace the card while the request runs.
  const cardEl = document.querySelector(`[data-decision-card="${CSS.escape(escId)}"]`);
  const member = cardEl && cardEl.dataset.dcMember;
  const toAdvisor = Boolean(cardEl && cardEl.dataset.dcAdvisorRaised);
  decisionActionsInFlight.add(escId);
  try {
    const r = await apiFetch(
      `/api/repos/${encodeURIComponent(repoId)}/escalations/${encodeURIComponent(escId)}/resolve`,
      {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body)
      }
    );
    if (r && r.ok) {
      clearDecisionDraft(escId);
      toast(member
        ? `${selectedOption === 'approve' ? 'Approval' : 'Notes'} sent to ${member}`
        : toAdvisor ? 'Decision sent to the Advisor' : 'Decision sent to swarm coordinator');
      if (typeof opts.onUpdated === 'function') await opts.onUpdated(repoId, escId);
      else await refreshHubAfterEscalation(repoId);
      return true;
    }
    if (r) {
      toast((await r.text()).trim() || `Could not send decision (HTTP ${r.status})`, 'err');
      if (r.status === 400 || r.status === 409) {
        await refreshHubAfterEscalation(repoId);
      }
    }
    return false;
  } finally {
    decisionActionsInFlight.delete(escId);
  }
}

async function dismissEscalation(repoId, escId, opts = {}) {
  if (!repoId || !escId) return false;
  if (decisionActionsInFlight.has(escId)) return false;

  const cardEl = document.querySelector(`[data-decision-card="${CSS.escape(escId)}"]`);
  const member = cardEl && cardEl.dataset.dcMember;
  decisionActionsInFlight.add(escId);
  try {
    const r = await apiFetch(
      `/api/repos/${encodeURIComponent(repoId)}/escalations/${encodeURIComponent(escId)}/dismiss`,
      {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({})
      }
    );
    if (r && r.ok) {
      clearDecisionDraft(escId);
      toast(member ? `Design check closed; ${member} will not wait for you` : 'Swarm notified to proceed autonomously');
      if (typeof opts.onUpdated === 'function') await opts.onUpdated(repoId, escId);
      else await refreshHubAfterEscalation(repoId);
      return true;
    }
    if (r) {
      toast((await r.text()).trim() || `Could not dismiss decision (HTTP ${r.status})`, 'err');
      if (r.status === 400 || r.status === 409) {
        await refreshHubAfterEscalation(repoId);
      }
    }
    return false;
  } finally {
    decisionActionsInFlight.delete(escId);
  }
}

function setDecisionCardBusy(cardEl, busy, triggerBtn, busyLabel) {
  if (!cardEl) return;
  cardEl.querySelectorAll('button, input').forEach(node => {
    node.disabled = Boolean(busy);
  });
  if (triggerBtn) {
    if (busy) {
      triggerBtn.dataset.prevLabel = triggerBtn.textContent;
      if (busyLabel) triggerBtn.textContent = busyLabel;
    } else if (triggerBtn.dataset.prevLabel) {
      triggerBtn.textContent = triggerBtn.dataset.prevLabel;
      delete triggerBtn.dataset.prevLabel;
    }
  }
}

function resolveCardRepoId(cardEl, opts) {
  if (cardEl && cardEl.dataset.dcRepo) return cardEl.dataset.dcRepo;
  if (opts && typeof opts.getRepoId === 'function') return opts.getRepoId();
  return selectedRepoId;
}

function wireDecisionCardActions(container, opts = {}) {
  if (!container || container.dataset.dcWired === '1') return;
  container.dataset.dcWired = '1';

  container.addEventListener('input', e => {
    const inp = e.target.closest('[data-dc-reply]');
    if (!inp) return;
    const escId = inp.dataset.dcReply;
    if (!escId) return;
    if (!decisionCardDrafts[escId]) {
      decisionCardDrafts[escId] = { selected_option: '', reply: '' };
    }
    decisionCardDrafts[escId].reply = inp.value;
  });

  container.addEventListener('click', async e => {
    const optBtn = e.target.closest('[data-dc-opt]');
    if (optBtn) {
      const escId = optBtn.dataset.dcOpt;
      const label = optBtn.dataset.dcLabel || '';
      if (!escId) return;
      if (!decisionCardDrafts[escId]) {
        decisionCardDrafts[escId] = { selected_option: '', reply: '' };
      }
      const next = decisionCardDrafts[escId].selected_option === label ? '' : label;
      decisionCardDrafts[escId].selected_option = next;
      const cardEl = optBtn.closest('[data-decision-card]');
      if (cardEl) {
        cardEl.querySelectorAll('[data-dc-opt]').forEach(btn => {
          const isSel = btn.dataset.dcLabel === next && next !== '';
          btn.classList.toggle('selected', isSel);
          btn.setAttribute('aria-pressed', isSel ? 'true' : 'false');
        });
      }
      return;
    }

    const recBtn = e.target.closest('[data-dc-use-recommended]');
    if (recBtn) {
      const escId = recBtn.dataset.dcUseRecommended;
      const recLabel = recBtn.dataset.dcRecLabel || '';
      const cardEl = recBtn.closest('[data-decision-card]');
      const repoId = resolveCardRepoId(cardEl, opts);
      setDecisionCardBusy(cardEl, true, recBtn, 'Applying…');
      const ok = await resolveEscalation(
        repoId,
        escId,
        { selected_option: recLabel, resolution: recLabel, use_recommended: true },
        opts
      );
      if (!ok) setDecisionCardBusy(cardEl, false, recBtn);
      return;
    }

    const approveBtn = e.target.closest('[data-dc-approve]');
    if (approveBtn) {
      const escId = approveBtn.dataset.dcApprove;
      const cardEl = approveBtn.closest('[data-decision-card]');
      const repoId = resolveCardRepoId(cardEl, opts);
      setDecisionCardBusy(cardEl, true, approveBtn, 'Sending…');
      const ok = await resolveEscalation(repoId, escId, { selected_option: 'approve' }, opts);
      if (!ok) setDecisionCardBusy(cardEl, false, approveBtn);
      return;
    }

    const dismissBtn = e.target.closest('[data-dc-dismiss]');
    if (dismissBtn) {
      const escId = dismissBtn.dataset.dcDismiss;
      const cardEl = dismissBtn.closest('[data-decision-card]');
      const repoId = resolveCardRepoId(cardEl, opts);
      setDecisionCardBusy(cardEl, true, dismissBtn, 'Updating…');
      const ok = await dismissEscalation(repoId, escId, opts);
      if (!ok) setDecisionCardBusy(cardEl, false, dismissBtn);
    }
  });

  container.addEventListener('submit', async e => {
    const form = e.target.closest('[data-dc-form]');
    if (!form) return;
    e.preventDefault();
    const escId = form.dataset.dcForm;
    const cardEl = form.closest('[data-decision-card]');
    const repoId = resolveCardRepoId(cardEl, opts);
    const inp = form.querySelector('[data-dc-reply]');
    const submitBtn = form.querySelector('[data-dc-submit]');
    const draft = decisionCardDrafts[escId] || { selected_option: '', reply: '' };
    const reply = inp ? inp.value.trim() : String(draft.reply || '').trim();
    const selectedOption = String(draft.selected_option || '').trim();
    if (!selectedOption && !reply) {
      toast(cardEl && cardEl.dataset.dcMember ? 'Write your notes first' : 'Select an option or enter a decision first', 'err');
      if (inp) inp.focus();
      return;
    }
    if (inp) inp.blur();
    setDecisionCardBusy(cardEl, true, submitBtn, 'Sending…');
    const ok = await resolveEscalation(
      repoId,
      escId,
      { selected_option: selectedOption || null, reply: reply || null, use_recommended: false },
      opts
    );
    if (!ok) setDecisionCardBusy(cardEl, false, submitBtn);
  });
}
