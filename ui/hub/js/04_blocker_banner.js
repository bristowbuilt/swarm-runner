const INACTIVE_RUN_STATUSES = new Set(['completed', 'stopped', 'failed', 'interrupted', 'paused']);

function parseVersionedSpecId(specId) {
  if (typeof specId !== 'string') return null;
  const match = /^(.+)-v(\d+)$/.exec(specId);
  if (!match) return null;
  return { prefix: match[1], version: Number(match[2]) };
}

function isPendingPddSpec(s, allSpecs) {
  if (!s || s.locked_commit || s.sign_off || s.superseded_by || s.superseded) {
    return false;
  }
  if (Array.isArray(allSpecs)) {
    const parsed = parseVersionedSpecId(s.spec_id);
    if (parsed) {
      for (const other of allSpecs) {
        if (!other) continue;
        const otherParsed = parseVersionedSpecId(other.spec_id);
        if (otherParsed && otherParsed.prefix === parsed.prefix && otherParsed.version > parsed.version) {
          return false;
        }
      }
    }
  }
  return true;
}

function filterPendingPddSpecs(rawSpecs) {
  if (!Array.isArray(rawSpecs) || !rawSpecs.length) return [];
  const maxVersionByPrefix = new Map();
  for (const spec of rawSpecs) {
    if (!spec) continue;
    const parsed = parseVersionedSpecId(spec.spec_id);
    if (!parsed) continue;
    const prev = maxVersionByPrefix.get(parsed.prefix);
    if (prev === undefined || parsed.version > prev) {
      maxVersionByPrefix.set(parsed.prefix, parsed.version);
    }
  }
  return rawSpecs.filter(s => {
    if (!isPendingPddSpec(s)) return false;
    const parsed = parseVersionedSpecId(s.spec_id);
    if (!parsed) return true;
    return parsed.version >= maxVersionByPrefix.get(parsed.prefix);
  });
}

function isSelectedRunActiveForPdd(snap, runId) {
  if (!runId || !snap) return false;
  const att = snap.attention;
  if (!att || att.active_run_id !== runId) return false;
  const runs = Array.isArray(snap.runs) ? snap.runs : [];
  const run = runs.find(r => r && r.run_id === runId);
  if (!run) return true;
  const status = String(run.status || '').trim().toLowerCase();
  if (!status) return true;
  return status === 'running' && !INACTIVE_RUN_STATUSES.has(status);
}

function renderSpecInvariantsList(raw) {
  const items = Array.isArray(raw)
    ? raw.map(x => String(x || '').trim()).filter(Boolean)
    : (String(raw || '').trim() ? [String(raw).trim()] : []);
  if (!items.length) {
    return '<ul class="blocker-spec-invariants"><li>Invariants submitted — awaiting details</li></ul>';
  }
  return `<ul class="blocker-spec-invariants">${items.map(item => `<li>${esc(item)}</li>`).join('')}</ul>`;
}

function renderSpecLockedPaths(rawPaths) {
  const paths = Array.isArray(rawPaths) ? rawPaths.map(x => String(x || '').trim()).filter(Boolean) : [];
  if (!paths.length) return '';
  return `<div class="blocker-spec-paths">${paths.map(p => `<code class="pill mut">${esc(p)}</code>`).join('')}</div>`;
}

function renderBlockerBanner() {
  const el = $('blocker-banner');
  if (!selectedRepoId) {
    el.className = 'blocker-banner';
    el.innerHTML = '';
    el.dataset.repoId = '';
    el.dataset.runId = '';
    return;
  }
  const activeEl = document.activeElement;
  if (
    activeEl
    && el.contains(activeEl)
    && (activeEl.tagName === 'INPUT' || activeEl.tagName === 'TEXTAREA')
    && el.dataset.repoId === selectedRepoId
    && el.dataset.runId === (selectedRunId || '')
  ) {
    return;
  }
  el.dataset.repoId = selectedRepoId || '';
  el.dataset.runId = selectedRunId || '';

  const att = repoSnap && repoSnap.attention;
  if (att && !att.active_run_id && att.interrupted_run_id) {
    const run = (repoSnap.runs || []).find(r => r.run_id === att.interrupted_run_id);
    const label = (run && run.title) || att.interrupted_run_id;
    const isPaused = att.stage === 'paused' || Boolean(run && run.status === 'paused');
    if (isPaused) {
      const summary = String((run && run.summary) || '');
      const runEsc = (repoSnap.escalations || []).find(
        e => e && e.run_id === att.interrupted_run_id && e.user_title && e.user_title.startsWith("Paused — can't start ")
      );
      const progMatch = /\(program:\s*([^)]+)\)/.exec(summary);
      const rawProg = progMatch ? progMatch[1].trim() : '';
      const toolName = rawProg ? (rawProg.split(/[\\/]/).pop() || rawProg) : 'this tool';
      const heading = (runEsc && runEsc.user_title) || `Paused — can't start ${toolName}`;
      const failMatch = /Paused after (\d+) consecutive spawn failures for ([^\s(]+)/i.exec(summary);
      const subText = failMatch
        ? `Couldn't start ${failMatch[2]} ${Number(failMatch[1]) === 1 ? '1 time' : `${failMatch[1]} times in a row`}. Fix the tool in Settings → Tools, then resume.`
        : `${label} · Fix the tool in Settings → Tools, then resume.`;
      el.className = 'blocker-banner show';
      el.innerHTML = `
      <div>
        <strong>${esc(heading)}</strong>
        <div class="blocker-sub" style="margin-top:2px">${esc(subText)}</div>
      </div>
      <button class="btn primary sm" data-resume-run="${esc(att.interrupted_run_id)}">Resume Swarm</button>`;
      return;
    }
    el.className = 'blocker-banner show';
    el.innerHTML = `
      <div>
        <strong>Swarm interrupted: ${esc(label)}</strong>
        <div class="blocker-sub" style="margin-top:2px">Persisted board, PDD locks, and git worktrees are intact.</div>
      </div>
      <button class="btn primary sm" data-resume-run="${esc(att.interrupted_run_id)}">Resume Swarm</button>`;
    return;
  }

  const runIsActive = isSelectedRunActiveForPdd(repoSnap, selectedRunId);
  const pendingSpecs = (runIsActive && runBoard && Array.isArray(runBoard.pdd_specs))
    ? filterPendingPddSpecs(runBoard.pdd_specs)
    : [];
  const needsHumanSignoff = Boolean(runIsActive && att && att.pending_pdd_approvals > 0 && pendingSpecs.length > 0);
  const allEscalations = Array.isArray(repoSnap && repoSnap.escalations) ? repoSnap.escalations : [];
  // The run view shows the open run's own decisions on its Overview tab; not twice.
  const inRunView = e => activeTab === 'overview' && e.run_id === selectedRunId;
  const allAwaiting = allEscalations.filter(e => e && e.status === 'awaiting_user');
  const awaitingEscalations = allAwaiting.filter(e => !inRunView(e));
  const triagingEscalations = allEscalations.filter(e => e && e.status === 'pending_advisor');
  const pendingEscCount = Math.max(
    (Number(att && att.pending_escalations) || 0) - (allAwaiting.length - awaitingEscalations.length),
    awaitingEscalations.length
  );
  const triagingEscCount = Math.max(Number(att && att.triaging_escalations) || 0, triagingEscalations.length);
  const urgentSections = [];

  if (needsHumanSignoff) {
    const approveAllBtn = pendingSpecs.length >= 2
      ? `<button type="button" class="btn ok sm" id="approve-all-specs-btn" data-approve-all-specs="1">Approve All Ready (${pendingSpecs.length})</button>`
      : '';
    const specRows = pendingSpecs.map(spec => {
      const tierLabel = spec.tier ? (typeof getPddGuide === 'function' ? getPddGuide(spec.tier).short : spec.tier) : '';
      const tierBadge = tierLabel ? `<span class="pill mut">${esc(tierLabel)}</span>` : '';
      const authorBadge = spec.author ? `<span class="pill mut">@${esc(spec.author)}</span>` : '';
      const pathsHtml = renderSpecLockedPaths(spec.locked_paths);
      const invariantsHtml = renderSpecInvariantsList(spec.invariants_summary);
      const authorTarget = spec.author || 'spec-author';
      return `<div class="blocker-spec-row">
        <div class="blocker-spec-top">
          <div class="blocker-spec-title">
            <code>${esc(spec.spec_id)}</code>
            ${tierBadge}
            ${authorBadge}
          </div>
          <button type="button" class="btn ok sm" data-approve-spec="${esc(spec.spec_id)}">Approve &amp; Lock</button>
        </div>
        ${pathsHtml}
        ${invariantsHtml}
        <form class="blocker-spec-changes" data-request-changes-form="${esc(spec.spec_id)}" data-spec-author="${esc(authorTarget)}">
          <input class="input" type="text" data-request-changes-input="1" placeholder="Request changes for @${esc(authorTarget)} (posts as @owner to #main)…" required>
          <button type="submit" class="btn sm" data-request-changes-btn="1">Request Changes</button>
        </form>
      </div>`;
    }).join('');
    urgentSections.push(`
      <div class="blocker-head">
        <strong>Waiting for PDD Sign-Off (${pendingSpecs.length} spec${pendingSpecs.length === 1 ? '' : 's'})</strong>
        ${approveAllBtn}
      </div>
      <div class="blocker-spec-list">${specRows}</div>`);
  }

  if (pendingEscCount > 0) {
    const cardsHtml = awaitingEscalations.length
      ? awaitingEscalations.map(escItem => renderDecisionCard(escItem, { repoId: selectedRepoId })).join('')
      : `<div class="dc-card">
          <div class="dc-title">Decision Needed</div>
          <div class="dc-summary">A swarm decision is waiting for your input. Refreshing details…</div>
        </div>`;
    const triagingPill = triagingEscCount > 0
      ? `<span class="pill acc">${triagingEscCount} Advisor triaging</span>`
      : '';
    urgentSections.push(`
      <div class="blocker-head">
        <strong>Decision Needed (${pendingEscCount})</strong>
        ${triagingPill}
      </div>
      <div class="dc-list">${cardsHtml}</div>`);
  }

  if (urgentSections.length > 0) {
    el.className = 'blocker-banner show multi';
    el.innerHTML = urgentSections.join('<div class="blocker-divider"></div>');
    return;
  }

  const calmSections = [];
  if (triagingEscCount > 0 && pendingEscCount === 0) {
    calmSections.push(renderTriagingBannerCard(triagingEscCount, triagingEscalations));
  }

  if (pendingSpecs.length > 0) {
    const calmRows = pendingSpecs.map(spec => {
      const tierLabel = spec.tier ? (typeof getPddGuide === 'function' ? getPddGuide(spec.tier).short : spec.tier) : '';
      const tierBadge = tierLabel ? `<span class="pill mut">${esc(tierLabel)}</span>` : '';
      const authorBadge = spec.author ? `<span class="pill mut">@${esc(spec.author)}</span>` : '';
      const pathsHtml = renderSpecLockedPaths(spec.locked_paths);
      const invariantsHtml = renderSpecInvariantsList(spec.invariants_summary);
      return `<div class="blocker-spec-row">
        <div class="blocker-spec-top">
          <div class="blocker-spec-title">
            <code>${esc(spec.spec_id)}</code>
            ${tierBadge}
            ${authorBadge}
          </div>
          <span class="pill acc">Autonomous Phase 1</span>
        </div>
        ${pathsHtml}
        ${invariantsHtml}
      </div>`;
    }).join('');
    calmSections.push(`
      <div class="blocker-head">
        <strong>Autonomous review in progress…</strong>
        <span class="pill mut">${pendingSpecs.length} spec${pendingSpecs.length === 1 ? '' : 's'} in Phase 1</span>
      </div>
      <div class="blocker-spec-list">${calmRows}</div>`);
  }

  if (calmSections.length > 0) {
    el.className = 'blocker-banner show multi calm';
    el.innerHTML = calmSections.join('<div class="blocker-divider"></div>');
    return;
  }

  el.className = 'blocker-banner';
  el.innerHTML = '';
}

$('blocker-banner').addEventListener('submit', async e => {
  const changesForm = e.target.closest('[data-request-changes-form]');
  if (changesForm && selectedRepoId && selectedRunId) {
    e.preventDefault();
    const specId = changesForm.dataset.requestChangesForm || '';
    const author = changesForm.dataset.specAuthor || 'spec-author';
    const input = changesForm.querySelector('[data-request-changes-input]');
    const feedback = input ? input.value.trim() : '';
    if (!feedback) return;
    const submitBtn = changesForm.querySelector('[data-request-changes-btn]');
    if (submitBtn) submitBtn.disabled = true;
    const text = `@${author} [request-changes] ${specId}: ${feedback}`;
    const r = await apiFetch(`/runs/${encodeURIComponent(selectedRepoId)}/${encodeURIComponent(selectedRunId)}/api/human/post`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ channel: 'main', text })
    });
    if (submitBtn) submitBtn.disabled = false;
    if (r && r.ok) {
      if (input) {
        input.value = '';
        input.blur();
      }
      toast(`Requested changes on ${specId}`);
      await loadRunBoard(selectedRepoId, selectedRunId);
      await loadRepos();
      await loadBoardCards();
    } else if (r) {
      toast((await r.text()).trim() || `Request failed (HTTP ${r.status})`, 'err');
    }
  }
});

$('blocker-banner').addEventListener('click', async e => {
  const resumeBtn = e.target.closest('[data-resume-run]');
  if (resumeBtn) {
    const runId = resumeBtn.dataset.resumeRun;
    resumeBtn.disabled = true;
    resumeBtn.textContent = 'Resuming…';
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/runs/${encodeURIComponent(runId)}/resume`, {
      method: 'POST'
    });
    if (r && r.ok) {
      toast(`Resumed swarm ${runId}`);
      await loadRepos();
      await loadBoardCards();
      await loadRepoState(selectedRepoId, { forceRunId: runId, forceTab: 'overview' });
    } else if (r) {
      resumeBtn.disabled = false;
      resumeBtn.textContent = 'Resume Swarm';
      toast(await r.text(), 'err');
    }
    return;
  }
  const appAll = e.target.closest('[data-approve-all-specs]');
  if (appAll) {
    if (!isSelectedRunActiveForPdd(repoSnap, selectedRunId)) return;
    const specs = filterPendingPddSpecs(runBoard && runBoard.pdd_specs);
    if (!specs.length) return;
    appAll.disabled = true;
    appAll.textContent = `Approving ${specs.length}…`;
    let okCount = 0;
    const errs = [];
    for (const spec of specs) {
      const r = await apiFetch(`/runs/${encodeURIComponent(selectedRepoId)}/${encodeURIComponent(selectedRunId)}/api/pdd/approve`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ spec_id: spec.spec_id })
      });
      if (r && r.ok) {
        okCount++;
      } else if (r) {
        errs.push(`${spec.spec_id}: ${(await r.text()).trim() || `HTTP ${r.status}`}`);
      } else {
        errs.push(`${spec.spec_id}: unreachable`);
        break;
      }
    }
    if (okCount > 0 && !errs.length) {
      toast(`Approved ${okCount} PDD spec${okCount === 1 ? '' : 's'}`);
    } else if (okCount > 0) {
      toast(`Approved ${okCount}/${specs.length} specs (${errs[0]})`, 'err');
    } else if (errs.length) {
      toast(errs[0], 'err');
    }
    await loadRunBoard(selectedRepoId, selectedRunId);
    await loadRepos();
    await loadBoardCards();
    return;
  }
  const app = e.target.closest('[data-approve-spec]');
  if (app) {
    const specId = app.dataset.approveSpec;
    app.disabled = true;
    app.textContent = 'Approving…';
    const r = await apiFetch(`/runs/${encodeURIComponent(selectedRepoId)}/${encodeURIComponent(selectedRunId)}/api/pdd/approve`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ spec_id: specId })
    });
    if (r && r.ok) {
      toast(`Approved PDD invariants for ${specId}`);
      await loadRunBoard(selectedRepoId, selectedRunId);
      await loadRepos();
      await loadBoardCards();
    } else if (r) {
      app.disabled = false;
      app.textContent = 'Approve & Lock';
      toast(await r.text(), 'err');
    }
  }
});

wireDecisionCardActions($('blocker-banner'), {
  getRepoId: () => selectedRepoId
});

