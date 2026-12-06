// =========================================================
// SHARED PLAIN-ENGLISH DECISION CARDS (ESCALATIONS)
// Used by 04_blocker_banner.js and 05_advisor_chat.js
// =========================================================
var decisionCardDrafts = {};
var decisionActionsInFlight = new Set();

function formatEscalationCategory(category) {
  const key = String(category || '').trim().toLowerCase();
  if (key === 'product_ambiguity') return { label: 'Product Decision', pill: 'acc' };
  if (key === 'external_action_required') return { label: 'Action Required', pill: 'warn' };
  if (key === 'unrecoverable_failure') return { label: 'Blocker', pill: 'bad' };
  if (key === 'interactive_sign_off') return { label: 'Sign-Off', pill: 'acc' };
  const pretty = key
    ? key.split('_').filter(Boolean).map(w => w.charAt(0).toUpperCase() + w.slice(1)).join(' ')
    : 'Decision';
  return { label: pretty, pill: 'mut' };
}

function getDecisionDraft(escalation) {
  const id = escalation && escalation.id ? String(escalation.id) : '';
  if (!id) return { selected_option: '', reply: '' };
  if (!decisionCardDrafts[id]) {
    const opts = Array.isArray(escalation.options) ? escalation.options : [];
    const rec = opts.find(o => o && o.recommended && o.label);
    decisionCardDrafts[id] = {
      selected_option: rec ? String(rec.label) : '',
      reply: ''
    };
  }
  return decisionCardDrafts[id];
}

function clearDecisionDraft(escId) {
  if (escId && decisionCardDrafts[escId]) {
    delete decisionCardDrafts[escId];
  }
}

// Cards the Advisor raised itself (raise_decision) have no swarm behind them.
function isAdvisorRaised(escalation) {
  return Boolean(escalation) && escalation.run_id === 'advisor';
}

function renderDecisionTechnicalDetails(escalation) {
  const channel = String((escalation && escalation.channel) || 'main').replace(/^#/, '');
  const coordSummary = String((escalation && escalation.coordinator_summary) || '').trim();
  const coordDetails = String((escalation && escalation.coordinator_details) || '').trim();
  const escId = escalation && escalation.id ? String(escalation.id) : '';
  const fromSwarm = !isAdvisorRaised(escalation);
  return `<details class="dc-tech-details">
    <summary>Technical details</summary>
    <div class="dc-tech-body">
      <div class="dc-tech-meta">
        ${fromSwarm ? `<span class="pill mut">#${esc(channel)}</span>` : ''}
        ${escId ? `<span class="pill mut">${esc(escId)}</span>` : ''}
      </div>
      ${fromSwarm && coordSummary ? `<div class="dc-tech-row">
        <div class="dc-tech-label">Coordinator summary</div>
        <div class="dc-tech-text">${esc(coordSummary)}</div>
      </div>` : ''}
      ${coordDetails ? `<div class="dc-tech-row">
        <div class="dc-tech-label">Details</div>
        <div class="dc-tech-text">${esc(coordDetails)}</div>
      </div>` : ''}
    </div>
  </details>`;
}

function renderTriagingBannerCard(triagingCount, triagingEscalations) {
  const list = Array.isArray(triagingEscalations) ? triagingEscalations : [];
  const count = Math.max(Number(triagingCount) || 0, list.length, 1);
  const headline = count === 1
    ? 'Advisor is triaging a question from the swarm…'
    : `Advisor is triaging ${count} questions from the swarm…`;
  const rows = list.map(item => {
    const cat = formatEscalationCategory(item && item.category);
    const ch = String((item && item.channel) || 'main').replace(/^#/, '');
    return `<div class="dc-triage-item">
      <span class="pill ${cat.pill}">${esc(cat.label)}</span>
      <span class="pill mut">#${esc(ch)}</span>
      <span class="dc-triage-item-note">Checking repo context before deciding whether to ask you</span>
    </div>`;
  }).join('');
  return `
    <div class="blocker-head">
      <div class="dc-triage-head">
        <span class="dc-triage-dot" aria-hidden="true"></span>
        <strong>${esc(headline)}</strong>
      </div>
      <span class="pill acc">Advisor triaging</span>
    </div>
    <div class="dc-triage-card">
      <div class="dc-triage-sub">The Advisor is reviewing the swarm’s question first and will only interrupt you if a product decision or external action is genuinely needed.</div>
      ${rows ? `<div class="dc-triage-items">${rows}</div>` : ''}
    </div>`;
}

// `desktop-light 1440x900 light` -> "Desktop, light"; anything else is shown as it is.
function plainShotCaption(cap) {
  const raw = String(cap || '');
  const device = (raw.match(/\b(desktop|mobile|tablet)\b/i) || [])[1];
  const scheme = (raw.match(/\b(light|dark)\b/i) || [])[1];
  if (!device || !scheme) return raw;
  return `${device[0].toUpperCase()}${device.slice(1).toLowerCase()}, ${scheme.toLowerCase()}`;
}

// A worker's design check: its screenshots, then the owner's notes or approval go straight back.
function renderDesignCheckCard(escalation, opts) {
  const dc = escalation.design_check;
  const id = String(escalation.id || '');
  const member = String(dc.target_member || 'the worker');
  const repoId = opts.repoId || selectedRepoId || '';
  const busy = decisionActionsInFlight.has(id);
  const disAttr = busy ? ' disabled' : '';
  const draft = getDecisionDraft(escalation);
  const title = String(escalation.user_title || escalation.coordinator_summary || '').trim() || 'Does this look right?';
  const summary = String(escalation.user_summary || '').trim();
  const base = `/runs/${encodeURIComponent(repoId)}/${encodeURIComponent(escalation.run_id || '')}/api/screenshot/${encodeURIComponent(dc.post_seq)}/`;
  const shots = (Array.isArray(dc.captions) ? dc.captions : []).map((cap, idx) => {
    const plain = plainShotCaption(cap);
    return `<a class="shot-card" href="${esc(base + idx)}" target="_blank" rel="noopener" title="${esc(cap)}"><img src="${esc(base + idx)}" alt="${esc(plain)}" loading="lazy"><div class="shot-cap">${esc(plain)}</div></a>`;
  }).join('');
  return `<div class="dc-card${opts.advisor ? ' advisor-decision-card' : ''}" data-decision-card="${esc(id)}" data-dc-repo="${esc(repoId)}" data-dc-member="${esc(member)}">
    <div class="dc-badges">
      <span class="pill acc">Design check</span>
      <span class="pill warn">your eye needed</span>
      <span class="pill mut">Round ${esc(dc.round)}</span>
    </div>
    <div class="dc-title">${esc(title)}</div>
    ${summary ? `<div class="dc-summary"><strong>From ${esc(member)}:</strong> ${esc(summary)}</div>` : ''}
    ${shots ? `<div class="dc-shots">${shots}</div>` : ''}
    <form class="dc-reply-form" data-dc-form="${esc(id)}">
      <input class="input dc-reply-input" type="text" data-dc-reply="${esc(id)}" value="${esc(draft.reply || '')}" placeholder="What should change? Your notes go straight to ${esc(member)}…"${disAttr}>
      <button type="submit" class="btn primary sm" data-dc-submit="${esc(id)}"${disAttr}>Send notes</button>
      <button type="button" class="btn ok sm" data-dc-approve="${esc(id)}"${disAttr}>Approve this look</button>
      <button type="button" class="btn sm ghost" data-dc-dismiss="${esc(id)}"${disAttr}>Close without answering</button>
    </form>
    <div class="dc-foot">${esc(member)} is waiting for you</div>
  </div>`;
}

function renderDecisionCard(escalation, opts = {}) {
  if (!escalation) return '';
  const id = String(escalation.id || '');
  const status = String(escalation.status || 'awaiting_user');
  if (escalation.design_check && status === 'awaiting_user') {
    return renderDesignCheckCard(escalation, opts);
  }
  const cat = formatEscalationCategory(escalation.category);
  const title = String(escalation.user_title || '').trim()
    || String(escalation.coordinator_summary || '').trim()
    || 'Decision Needed';
  const summary = String(escalation.user_summary || '').trim()
    || String(escalation.coordinator_summary || '').trim();
  const variantCls = opts.advisor ? ' advisor-decision-card' : '';
  const advisorRaised = isAdvisorRaised(escalation);
  const repoAttr = (opts.repoId ? ` data-dc-repo="${esc(opts.repoId)}"` : '')
    + (advisorRaised ? ' data-dc-advisor-raised="1"' : '');
  const techHtml = renderDecisionTechnicalDetails(escalation);

  if (status === 'pending_advisor') {
    return `<div class="dc-card is-triaging${variantCls}" data-decision-card="${esc(id)}"${repoAttr}>
      <div class="dc-head">
        <div class="dc-title-group">
          <div class="dc-badges">
            <span class="pill ${cat.pill}">${esc(cat.label)}</span>
            <span class="pill acc">Advisor triaging</span>
          </div>
          <div class="dc-title">Advisor is triaging a question from the swarm…</div>
        </div>
      </div>
      <div class="dc-summary">Reviewing context silently. You will only be asked if your input is required.</div>
      ${techHtml}
    </div>`;
  }

  if (status === 'resolved_by_user' || status === 'resolved_by_advisor') {
    const resolvedLabel = status === 'resolved_by_advisor' ? 'resolved by advisor' : 'resolved';
    const resolutionText = String(escalation.resolution || '').trim();
    return `<div class="dc-card is-resolved${variantCls}" data-decision-card="${esc(id)}"${repoAttr}>
      <div class="dc-head">
        <div class="dc-title-group">
          <div class="dc-badges">
            <span class="pill ${cat.pill}">${esc(cat.label)}</span>
            <span class="pill ok">${esc(resolvedLabel)}</span>
          </div>
          <div class="dc-title">${esc(title)}</div>
        </div>
      </div>
      ${resolutionText ? `<div class="dc-resolution"><strong>Decision:</strong> ${esc(resolutionText)}</div>` : ''}
      ${techHtml}
    </div>`;
  }

  if (status === 'dismissed') {
    return `<div class="dc-card is-dismissed${variantCls}" data-decision-card="${esc(id)}"${repoAttr}>
      <div class="dc-head">
        <div class="dc-title-group">
          <div class="dc-badges">
            <span class="pill ${cat.pill}">${esc(cat.label)}</span>
            <span class="pill mut">swarm deciding</span>
          </div>
          <div class="dc-title">${esc(title)}</div>
        </div>
      </div>
      ${techHtml}
    </div>`;
  }

  const options = Array.isArray(escalation.options)
    ? escalation.options.filter(o => o && String(o.label || '').trim())
    : [];
  const draft = getDecisionDraft(escalation);
  const recOpt = options.find(o => o.recommended) || options[0] || null;
  const busy = decisionActionsInFlight.has(id);
  const disAttr = busy ? ' disabled' : '';

  const optionsHtml = options.length
    ? `<div class="dc-options" role="group" aria-label="Decision options">${options.map(o => {
        const label = String(o.label);
        const sel = draft.selected_option === label;
        const recCls = o.recommended ? ' is-recommended' : '';
        return `<button type="button" class="opt-chip dc-opt-chip${sel ? ' selected' : ''}${recCls}"
          data-dc-opt="${esc(id)}" data-dc-label="${esc(label)}" aria-pressed="${sel ? 'true' : 'false'}"${disAttr}>
          <span>${esc(label)}</span>${o.recommended ? '<span class="opt-rec">Recommended</span>' : ''}
        </button>`;
      }).join('')}</div>`
    : '';

  const useRecBtn = recOpt
    ? `<button type="button" class="btn primary sm" data-dc-use-recommended="${esc(id)}" data-dc-rec-label="${esc(recOpt.label)}"${disAttr}>Use Recommended</button>`
    : '';
  const submitCls = recOpt ? 'btn sm' : 'btn primary sm';
  const placeholder = options.length
    ? 'Add a note or custom direction (optional if an option is selected)…'
    : advisorRaised ? 'Type your decision…' : 'Type your decision or instructions for the swarm…';

  return `<div class="dc-card${variantCls}" data-decision-card="${esc(id)}"${repoAttr}>
    <div class="dc-head">
      <div class="dc-title-group">
        <div class="dc-badges">
          <span class="pill ${cat.pill}">${esc(cat.label)}</span>
          <span class="pill warn">decision needed</span>
        </div>
        <div class="dc-title">${esc(title)}</div>
      </div>
    </div>
    ${summary ? `<div class="dc-summary">${esc(summary)}</div>` : ''}
    ${optionsHtml}
    <form class="dc-reply-form" data-dc-form="${esc(id)}">
      <input class="input dc-reply-input" type="text" data-dc-reply="${esc(id)}" value="${esc(draft.reply || '')}" placeholder="${esc(placeholder)}"${disAttr}>
      <button type="submit" class="${submitCls}" data-dc-submit="${esc(id)}"${disAttr}>Send Decision</button>
    </form>
    <div class="dc-actions">
      <div class="dc-actions-primary">
        ${useRecBtn}
        ${advisorRaised ? '' : `<button type="button" class="btn sm ghost" data-dc-dismiss="${esc(id)}"${disAttr}>Let Swarm Decide</button>`}
      </div>
    </div>
    ${techHtml}
  </div>`;
}

function renderAdvisorDecisionCard(escalation, opts = {}) {
  return renderDecisionCard(escalation, { ...opts, advisor: true });
}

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
