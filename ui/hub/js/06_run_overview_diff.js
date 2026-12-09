// =========================================================
// RUN BOARD + OVERVIEW + DIFF + ACTIVITY
// =========================================================
let runWsRetryTimer = null;
let runWsBackoffMs = 1000;

function closeRunWs() {
  if (runWsRetryTimer) { clearTimeout(runWsRetryTimer); runWsRetryTimer = null; }
  if (runWs) {
    const old = runWs;
    runWs = null;
    runWsKey = null;
    old.onclose = null;
    try { old.close(); } catch (_) {}
  }
}

function connectRunWs(repoId, runId) {
  const key = `${repoId}/${runId}`;
  if (runWsKey === key && runWs && runWs.readyState <= 1) return;
  closeRunWs();
  runWsKey = key;
  const proto = location.protocol === 'https:' ? 'wss://' : 'ws://';
  const sock = new WebSocket(`${proto}${location.host}/runs/${encodeURIComponent(repoId)}/${encodeURIComponent(runId)}/ws`);
  runWs = sock;
  sock.onopen = () => {
    if (runWs !== sock) return;
    runWsBackoffMs = 1000;
    loadRunBoard(repoId, runId);
  };
  sock.onclose = () => {
    if (runWs !== sock || runWsKey !== key) return;
    runWs = null;
    const delay = runWsBackoffMs;
    runWsBackoffMs = Math.min(runWsBackoffMs * 2, 10000);
    runWsRetryTimer = setTimeout(() => {
      runWsRetryTimer = null;
      if (selectedRepoId === repoId && selectedRunId === runId) {
        connectRunWs(repoId, runId);
      }
    }, delay);
  };
  sock.onmessage = async m => {
    let ev;
    try { ev = JSON.parse(m.data); } catch (_) { return; }
    if (ev.type === 'worker_activity' && runBoard) {
      if (!runBoard.activity) runBoard.activity = {};
      const list = runBoard.activity[ev.member] || (runBoard.activity[ev.member] = []);
      list.push({ kind: ev.kind, summary: ev.summary, timestamp_utc: new Date().toISOString() });
      while (list.length > 50) list.shift();
      // Only the team list shows activity; the tickets wait for the next progress tick.
      if (activeTab === 'overview') renderOverview(true);
      if (activeTab === 'activity') renderActivity();
      return;
    }
    if (ev.type === 'plan_updated') {
      runPlan = ev.plan;
      if (activeTab === 'overview') renderOverview();
      return;
    }
    await loadRunBoard(repoId, runId);
  };
}

async function loadRunBoard(repoId, runId) {
  const [bResp, pResp] = await Promise.all([
    apiFetch(`/runs/${encodeURIComponent(repoId)}/${encodeURIComponent(runId)}/board`),
    apiFetch(`/runs/${encodeURIComponent(repoId)}/${encodeURIComponent(runId)}/api/plan`)
  ]);
  const board = bResp && bResp.ok ? await bResp.json() : null;
  const plan = pResp && pResp.ok ? await pResp.json() : null;
  // The owner opened another run meanwhile: this answer is not for the page any more.
  if (selectedRepoId !== repoId || selectedRunId !== runId) return;
  if (board) runBoard = board;
  if (plan) runPlan = plan;
  loadRunProgress(repoId, runId);
  renderBlockerBanner();
  renderOverview();
  renderActivity();
}

// `teamOnly`: redraw only the team, checks and screenshots, leaving the run's progress as it is.
function renderOverview(teamOnly) {
  const el = $('overview-content');
  if (!selectedRunId || !runBoard) {
    el.innerHTML = `<div class="empty-state">
      <h3>No swarm run yet</h3>
      <p>Use the <strong>Advisor</strong> tab to plan a task. When you click <strong>Launch Swarm</strong> on a Brief Preview card, its progress checklist and agents appear here.</p>
    </div>`;
    return;
  }
  const runMeta = (repoSnap && repoSnap.runs || []).find(r => r.run_id === selectedRunId);
  const members = runBoard.members || [];
  const posts = runBoard.posts || [];
  const actMap = runBoard.activity || {};
  const isDone = (runMeta && runMeta.status === 'completed') || posts.some(p => p.sender === 'coordinator' && p.signals && p.signals.done);

  const working = members.filter(m => m.state === 'working');
  const parked = members.filter(m => m.state !== 'working');

  const workingRows = working.length
    ? working.map(m => {
        const recent = (actMap[m.name] || []).slice(-1)[0];
        const roleInfo = typeof getRolePlainInfo === 'function' ? getRolePlainInfo(m.role) : { title: m.role };
        const liveLine = typeof translateActivityLine === 'function'
          ? translateActivityLine(m, recent)
          : (recent ? `${recent.kind}: ${recent.summary}` : 'working…');
        const ctrls = manageWorkers && m.name !== 'coordinator'
          ? `<button class="btn danger sm" data-kill-worker="${esc(m.name)}">Kill</button>`
          : '';
        return `<div class="agent-row">
          <div class="agent-left">
            <span class="dot acc"></span>
            <strong>${esc(roleInfo.title)}</strong>
            <span class="pill mut">@${esc(m.name)}</span>
            <span class="pill mut">${esc(m.model)}</span>
            <span class="agent-act">${esc(liveLine)}</span>
          </div>
          ${ctrls}
        </div>`;
      }).join('')
    : '<div style="font-size:12.5px;color:var(--mut)">All agents are paused ($0 token cost) waiting for the next handoff.</div>';

  const parkedHtml = parked.length
    ? `<div class="parked-row"><span>Standing by ($0):</span>${parked.map(m => {
        const cls = m.state === 'killed' ? 'mut' : 'ok';
        const roleInfo = typeof getRolePlainInfo === 'function' ? getRolePlainInfo(m.role) : { title: m.role };
        const killBtn = manageWorkers && m.name !== 'coordinator' && m.state !== 'killed'
          ? ` <button class="btn sm" data-kill-worker="${esc(m.name)}" style="padding:2px 6px">×</button>`
          : '';
        return `<span class="pill ${cls}" title="@${esc(m.name)} (${esc(m.state)})">${esc(roleInfo.title)} · ${esc(m.state)}</span>${killBtn}`;
      }).join('')}</div>`
    : '';

  const shots = [];
  for (const p of posts) {
    ((p.signals && p.signals.screenshots) || []).forEach((s, idx) => {
      const url = `/runs/${encodeURIComponent(selectedRepoId)}/${encodeURIComponent(selectedRunId)}/api/screenshot/${encodeURIComponent(p.seq)}/${idx}`;
      shots.push(`<div class="shot-card"><img src="${url}" alt="${esc(s.caption)}" data-open-lightbox="${url}" data-att-name="${esc(s.caption)}" style="cursor:pointer"><div class="shot-cap">#${esc(p.seq)} @${esc(p.sender)}: ${esc(s.caption)}</div></div>`);
    });
  }
  const shotsSection = shots.length
    ? `<div class="section-card"><div class="section-head"><span class="section-title">Screenshots</span><span class="pill mut">${shots.length}</span></div><div class="shots-grid">${shots.join('')}</div></div>`
    : '';

  const gatesHtml = typeof renderQualityGateCard === 'function'
    ? renderQualityGateCard(runBoard, isDone)
    : '';

  // The decisions sit in their own box so a refresh never takes away a text box being typed in.
  if (!el.querySelector('[data-rv-decisions]')) {
    el.innerHTML = '<div data-rv-head></div><div data-rv-decisions></div><div data-rv-tickets></div><div data-rv-verification></div><div data-rv-team></div>';
    teamOnly = false;
  }
  if (!teamOnly) {
    const p = currentRunProgress();
    el.querySelector('[data-rv-head]').innerHTML = renderRunHead(p);
    renderRunDecisionsInto(el.querySelector('[data-rv-decisions]'), p);
    el.querySelector('[data-rv-tickets]').innerHTML = renderRunTickets(p);
    const vfBox = el.querySelector('[data-rv-verification]');
    if (vfBox) {
      vfBox.innerHTML = typeof renderVerificationSection === 'function'
        ? renderVerificationSection(runBoard)
        : '';
    }
  }
  el.querySelector('[data-rv-team]').innerHTML = `
    <details class="rv-more"${rvMoreOpen ? ' open' : ''}>
      <summary>Team, checks and screenshots</summary>
      ${gatesHtml}
      <div class="section-card">
        <div class="section-head">
          <span class="section-title">Active Team (${working.length} working · ${parked.length} standing by)</span>
          <button class="btn sm" id="toggle-manage-workers">${manageWorkers ? 'Done' : 'Manage'}</button>
        </div>
        ${workingRows}
        ${parkedHtml}
      </div>
      ${shotsSection}
    </details>
  `;
}

$('overview-content').addEventListener('click', async e => {
  if (e.target.closest('#toggle-manage-workers')) { manageWorkers = !manageWorkers; renderOverview(); return; }
  const kill = e.target.closest('[data-kill-worker]');
  if (kill) {
    const name = kill.dataset.killWorker;
    const r = await apiFetch(`/runs/${encodeURIComponent(selectedRepoId)}/${encodeURIComponent(selectedRunId)}/api/workers/kill`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ name })
    });
    if (r && r.ok) { toast(`Killed @${name}`); await loadRunBoard(selectedRepoId, selectedRunId); }
    else if (r) toast(await r.text(), 'err');
    return;
  }
  const lb = e.target.closest('[data-open-lightbox]');
  if (lb) openLightbox(lb.dataset.openLightbox, lb.dataset.attName);
});

async function loadDiff(repoId) {
  const el = $('diff-content');
  el.innerHTML = '<div class="empty-state"><p>Loading git diff…</p></div>';
  const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/diff`);
  if (!r || !r.ok) { el.innerHTML = '<div class="empty-state"><h3>Diff unavailable</h3></div>'; return; }
  diffSnap = await r.json();
  renderDiff();
}

function renderDiff() {
  const el = $('diff-content');
  if (!diffSnap) return;
  const colored = (diffSnap.diff || '').split('\n').map(line => {
    const e = esc(line);
    if (line.startsWith('+++') || line.startsWith('---') || line.startsWith('@@')) return `<span class="dl-hunk">${e}</span>`;
    if (line.startsWith('+')) return `<span class="dl-add">${e}</span>`;
    if (line.startsWith('-')) return `<span class="dl-del">${e}</span>`;
    return e;
  }).join('\n');

  const fileRows = (diffSnap.files || []).map(f =>
    `<div class="check-row"><span style="font-family:var(--mono);font-size:12px">${esc(f.path)}</span><span><span class="pill ok">+${f.added}</span> <span class="pill bad">−${f.removed}</span></span></div>`
  ).join('') || '<div class="empty-state"><p>No file changes recorded.</p></div>';

  el.innerHTML = `
    <div class="metrics-row">
      <div class="metric-card"><div style="font-size:11px;color:var(--mut)">Branch / HEAD</div><div class="metric-val">${esc(diffSnap.branch)} · ${esc(diffSnap.head_short)}</div></div>
      <div class="metric-card"><div style="font-size:11px;color:var(--mut)">Delta (${esc(diffSnap.source === 'working_tree' ? 'working tree' : 'latest commit')})</div><div class="metric-val" style="color:var(--ok)">+${diffSnap.total_added} <span style="color:var(--bad)">−${diffSnap.total_removed}</span></div></div>
      <div class="metric-card"><div style="font-size:11px;color:var(--mut)">Files Changed</div><div class="metric-val">${(diffSnap.files || []).length}</div></div>
    </div>
    <div class="section-card">
      <div class="section-head"><span class="section-title">Changed Files</span><button class="btn sm" id="refresh-diff-btn">Refresh</button></div>
      <div class="check-list">${fileRows}</div>
    </div>
    ${colored ? `<pre class="diff-pre">${colored}</pre>` : ''}
  `;
}
$('diff-content').addEventListener('click', e => {
  if (e.target.closest('#refresh-diff-btn') && selectedRepoId) loadDiff(selectedRepoId);
});

function renderActivity() {
  const el = $('activity-content');
  if (!runBoard) {
    el.innerHTML = '<div class="empty-state"><h3>No swarm activity yet</h3><p>Board handoffs and worker tool traces will appear here once a swarm starts.</p></div>';
    return;
  }
  const posts = runBoard.posts || [];
  const actMap = runBoard.activity || {};
  const workerFolds = Object.entries(actMap).filter(([, arr]) => arr && arr.length).map(([member, arr]) => `
    <details class="tool-fold">
      <summary>▸ @${esc(member)} live tool trace (${arr.length} events)</summary>
      <div class="tool-fold-list">${arr.slice(-15).map(a => `<div>[${esc((a.timestamp_utc || '').slice(11, 19))}] ${esc(a.kind)}: ${esc(a.summary)}</div>`).join('')}</div>
    </details>`).join('');

  const members = runBoard.members || [];
  const prog = currentRunProgress();
  const tickets = (prog && prog.tickets) || [];
  if (historyTicket && !tickets.some(t => t.id === historyTicket)) historyTicket = '';
  const shown = posts.filter(p => !historyTicket || postOnTicket(p, historyTicket)).reverse();
  const filter = tickets.length > 1
    ? `<div class="rv-history-bar">
        <label for="history-filter">Show posts for</label>
        <select class="select" id="history-filter">
          <option value="">All tickets</option>
          ${tickets.slice().sort((a, b) => Number(ticketNumber(a.id)) - Number(ticketNumber(b.id))).map(t => `<option value="${esc(t.id)}"${t.id === historyTicket ? ' selected' : ''}>Ticket ${esc(ticketNumber(t.id))} · ${esc(rvClip(t.title, 60))}</option>`).join('')}
        </select>
        <span class="rv-sub">Newest first · ${shown.length} post${shown.length === 1 ? '' : 's'}</span>
      </div>`
    : '';
  const postRows = shown.length
    ? shown.map(p => {
        const sigs = [];
        if (p.signals && p.signals.done) sigs.push('<span class="pill ok">done</span>');
        if (p.signals && p.signals.stall) sigs.push('<span class="pill warn">stall</span>');
        if (p.signals && p.signals.quota) sigs.push('<span class="pill bad">quota</span>');
        return `<div class="post-row">
          <div class="post-head">
            <span><strong>${esc(plainMemberName(p.sender, members))}</strong> <span style="color:var(--mut)">${esc(rvTime(p.timestamp_utc))}</span></span>
            <span>${sigs.join(' ')}</span>
          </div>
          <div class="prose">${renderMarkdown(p.text)}</div>
        </div>`;
      }).join('')
    : '<div class="empty-state"><p>No board posts yet.</p></div>';

  el.innerHTML = `${filter}${workerFolds}${postRows}`;
}


$('activity-content').addEventListener('change', e => {
  if (e.target.id !== 'history-filter') return;
  historyTicket = e.target.value;
  renderActivity();
});
