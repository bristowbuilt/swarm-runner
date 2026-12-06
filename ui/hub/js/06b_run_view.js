// =========================================================
// RUN VIEW: PROGRESS PER TICKET, DECISIONS, CONFIRM DIALOGS
// =========================================================
var runProgress = null;
var runProgressKey = '';
var runProgressTimer = null;
var runProgressTimerKey = '';
var historyTicket = '';
var rvClosedStalls = new Set();
var rvMoreOpen = false;
var runProgressBusy = '';
var runProgressAgain = false;
var runProgressStale = false;
var runProgressFailed = '';
var confirmOpen = false;

// The run's progress is on the Overview and Activity tabs only.
function runPageOpen() {
  return viewMode === 'repo' && (activeTab === 'overview' || activeTab === 'activity');
}

// Asks the Hub for the run's progress; at most one request every 2 s while posts stream in, and
// one at a time per run: an update that comes in meanwhile asks again once it is answered. A newly
// selected run asks at once, whatever another run had waiting or under way. Nothing is asked
// while the owner is on another tab; what was missed is asked for at once when they come back.
function loadRunProgress(repoId, runId) {
  const key = `${repoId}/${runId}`;
  if (!runPageOpen()) { runProgressStale = true; return; }
  if (runProgressBusy === key) { runProgressAgain = true; return; }
  if (runProgressTimer) {
    if (runProgressTimerKey === key) return;
    clearTimeout(runProgressTimer);
  }
  runProgressTimerKey = key;
  runProgressTimer = setTimeout(async () => {
    runProgressTimer = null;
    if (!runPageOpen()) { runProgressStale = true; return; }
    runProgressBusy = key;
    runProgressAgain = false;
    runProgressStale = false;
    let data = null;
    try {
      const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/runs/${encodeURIComponent(runId)}/progress`);
      if (r && r.ok) data = await r.json();
    } catch (_) {}
    if (runProgressBusy === key) runProgressBusy = '';
    if (selectedRepoId === repoId && selectedRunId === runId) {
      if (data) { runProgress = data; runProgressKey = key; runProgressFailed = ''; }
      else runProgressFailed = key;
      renderOverview();
      renderActivity();
    }
    if (runProgressAgain && selectedRepoId && selectedRunId) {
      runProgressAgain = false;
      loadRunProgress(selectedRepoId, selectedRunId);
    }
  }, runProgressKey === key && !runProgressStale ? 2000 : 0);
}

// Leaving the run page: nothing more is asked for until it is opened again.
function stopRunProgress() {
  if (runProgressTimer) clearTimeout(runProgressTimer);
  runProgressTimer = null;
  runProgressAgain = false;
  runProgressStale = true;
}

function currentRunProgress() {
  return runProgressKey === `${selectedRepoId}/${selectedRunId}` ? runProgress : null;
}

function ticketNumber(id) {
  return /^t\d+$/.test(String(id)) ? String(id).slice(1) : String(id);
}

function rvTime(ts) {
  const d = new Date(ts);
  return isNaN(d) ? '' : d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hour12: false });
}

function rvClip(text, max) {
  const t = String(text || '').replace(/\s+/g, ' ').trim();
  return t.length > max ? `${t.slice(0, max - 1)}…` : t;
}

const RV_STATUS = {
  working: { cls: 'acc', label: () => 'Working' },
  waiting: { cls: 'mut', label: () => 'Waiting' },
  needs_you: { cls: 'bad', label: () => 'Needs you' },
  stalled: { cls: 'warn', label: t => `Stalled ${plainDuration(t.quiet_secs)}` },
  not_merged: { cls: 'warn', label: () => 'Not added' },
  stopped: { cls: 'mut', label: () => 'Not finished' },
  done: { cls: 'ok', label: () => '✓ Done' }
};

function renderTicketRow(t, members, live) {
  const st = RV_STATUS[t.status] || RV_STATUS.working;
  const done = t.status === 'done';
  const idx = RUN_STAGES.findIndex(s => s.key === t.stage);
  const steps = RUN_STAGES.slice(0, 5).map((_, i) => `<i class="${i <= idx ? 'on' : ''}"></i>`).join('');
  const who = (t.who || []).map(n => plainMemberName(n, members)).join(', ') || '—';
  const sub = t.status === 'stalled' ? `No new posts for ${plainDuration(t.quiet_secs)}` : (t.reason || '');
  const row = `<span class="rv-num">${esc(ticketNumber(t.id))}</span>
    <div class="rv-ticket"><div class="rv-title" title="${esc(t.title)}">${esc(t.title)}</div>${sub ? `<div class="rv-sub">${esc(sub)}</div>` : ''}</div>
    <div class="rv-stage"><span>${esc((RUN_STAGES[idx] || RUN_STAGES[0]).label)}</span><div class="rv-steps${done ? ' done' : ''}">${steps}</div></div>
    <span class="rv-who">${esc(who)}</span>
    <span class="rv-time">${done ? '—' : esc(plainDuration(t.stage_secs))}<small>${done ? `took ${esc(plainDuration(t.ticket_secs))}` : `${esc(plainDuration(t.ticket_secs))} on ticket`}</small></span>
    <span class="rv-status"><span class="pill ${st.cls}"><span class="dot ${st.cls}"></span>${esc(st.label(t))}</span></span>`;
  if (t.status !== 'stalled') {
    return `<div class="rv-row st-${esc(t.status)}">${row}</div>`;
  }
  const posts = (t.last_posts || []).map(p => `<div class="rv-post"><b>${esc(plainMemberName(p.sender, members))}</b><span class="rv-post-t">${esc(rvTime(p.timestamp_utc))}</span><span>${esc(rvClip(p.text, 280))}</span></div>`).join('');
  return `<details class="rv-stall" data-rv-stall="${esc(t.id)}"${rvClosedStalls.has(t.id) ? '' : ' open'}>
    <summary class="rv-row st-stalled">${row}</summary>
    <div class="rv-expand"><div class="rv-expand-inner">
      <div class="rv-label">Last ${(t.last_posts || []).length} posts</div>
      ${posts || '<div class="rv-sub">No posts on this ticket yet.</div>'}
      <div class="rv-actions">
        <span class="rv-hint">Nobody has posted for ${esc(plainDuration(t.quiet_secs))}.</span>
        ${live ? `<button type="button" class="btn sm" data-rv-nudge="${esc(t.id)}">Ask the team lead to check</button>` : ''}
        <button type="button" class="btn sm" data-rv-history="${esc(t.id)}">All posts for this ticket</button>
      </div>
    </div></div>
  </details>`;
}

function renderRunDecisions(p) {
  const escs = (repoSnap && repoSnap.escalations) || [];
  const cards = (p.decisions || []).map(d => {
    // Answered a moment ago: the next progress tick drops it; until then it is not shown.
    const e = escs.find(x => x.id === d.id && x.status === 'awaiting_user');
    if (!e) return '';
    const t = d.ticket && (p.tickets || []).find(x => x.id === d.ticket);
    return `<div class="rv-decision">
      <div class="rv-decision-top">
        <span class="pill bad">Waiting on you for ${esc(plainDuration(d.waiting_secs))}</span>
        ${t ? `<span class="rv-from">From ticket ${esc(ticketNumber(t.id))} · ${esc(rvClip(t.title, 120))}</span>` : ''}
      </div>
      ${renderDecisionCard(e, { repoId: selectedRepoId })}
    </div>`;
  }).filter(Boolean);
  if (!cards.length) return '';
  return `<section><div class="rv-label">Needs you · ${cards.length} decision${cards.length === 1 ? '' : 's'}</div>${cards.join('')}</section>`;
}

// The run's header: what it is, how far along, and Stop.
function renderRunHead(p) {
  if (!p && runProgressFailed === `${selectedRepoId}/${selectedRunId}`) {
    return '<div class="section-card"><div class="rv-sub">This run’s progress could not be loaded.</div><button type="button" class="btn sm" data-rv-retry="1">Try again</button></div>';
  }
  if (!p) return '<div class="section-card"><div class="rv-sub">Loading this run’s progress…</div></div>';
  const c = p.counts || {};
  const total = c.total || 0;
  const done = c.done || 0;
  const working = (c.working || 0) + (c.waiting || 0);
  const kicker = p.live ? 'Run in progress'
    : ({ completed: 'Run finished', stopped: 'Run stopped', interrupted: 'Run interrupted', failed: 'Run failed' })[p.status] || 'Run not running';
  const pill = (n, cls, text) => n ? `<span class="pill ${cls}"><span class="dot ${cls}"></span>${esc(text)}</span>` : '';
  return `<header class="rv-head">
      <div class="rv-head-main">
        <div class="rv-kicker">${esc(kicker)}</div>
        <div class="rv-run-title">${esc(p.title)}</div>
        <div class="rv-stats">
          ${p.live || p.elapsed_secs > 0 ? `<span class="rv-run-time">${p.live ? 'Running for' : 'Ran for'} ${esc(plainDuration(p.elapsed_secs))}</span>` : ''}
          <span class="pill ok"><span class="dot ok"></span>${done} of ${total} done</span>
          ${pill(working, 'acc', `${working} working`)}
          ${pill(c.needs_you, 'bad', `${c.needs_you} needs you`)}
          ${pill(c.stalled, 'warn', `${c.stalled} stalled`)}
          ${pill(c.not_merged, 'warn', `${c.not_merged} not added`)}
          ${pill(c.stopped, 'mut', `${c.stopped} not finished`)}
        </div>
        <div class="rv-bar"><span style="width:${total ? Math.round(done * 100 / total) : 0}%"></span></div>
      </div>
      <div class="rv-head-actions">
        <button type="button" class="btn sm" data-rv-history="">Full post history</button>
        ${p.live ? '<button type="button" class="btn danger sm" data-rv-stop="1">■ Stop run</button>' : ''}
      </div>
    </header>`;
}

function renderRunTickets(p) {
  if (!p) return '';
  const members = (runBoard && runBoard.members) || [];
  const tickets = p.tickets || [];
  return `<section>
      <div class="rv-label">Tickets · ${tickets.length}</div>
      <div class="rv-list">
        <div class="rv-row rv-list-head"><span>#</span><span>Ticket</span><span>Stage</span><span>Who</span><span>Time in stage</span><span>Status</span></div>
        ${tickets.map(t => renderTicketRow(t, members, p.live)).join('')}
      </div>
      <div class="rv-foot">Stages: reading the code → writing checks → building → in review → adding to project → done. Tickets that need you or have stalled are listed first.</div>
    </section>`;
}

// Fills the decisions box, except while the owner is typing in a decision that still waits for
// them: replacing it would take the text box away mid-word.
function renderRunDecisionsInto(box, p) {
  const key = `${selectedRepoId}/${selectedRunId}`;
  const a = document.activeElement;
  if (a && box.contains(a) && (a.tagName === 'INPUT' || a.tagName === 'TEXTAREA') && box.dataset.run === key) {
    const card = a.closest('[data-decision-card]');
    const escs = (repoSnap && repoSnap.escalations) || [];
    if (!card || escs.some(x => x.id === card.dataset.decisionCard && x.status === 'awaiting_user')) return;
  }
  box.dataset.run = key;
  box.innerHTML = p ? renderRunDecisions(p) : '';
}

// Whether a post belongs to ticket `id` in the post history filter: on its channel, or by or to
// someone on it.
function postOnTicket(p, id) {
  const t = (currentRunProgress() && currentRunProgress().tickets || []).find(x => x.id === id);
  if (!t) return true;
  const on = t.members || [];
  const mentions = (p.signals && p.signals.member_mentions) || [];
  return String(p.channel || '').startsWith(`${id}-`)
    || on.includes(p.sender)
    || mentions.some(m => on.includes(m));
}

function openHistory(ticketId) {
  historyTicket = ticketId || '';
  setTab('activity');
  renderActivity();
}

$('overview-content').addEventListener('toggle', e => {
  const d = e.target.closest && e.target.closest('[data-rv-stall]');
  if (d) {
    if (d.open) rvClosedStalls.delete(d.dataset.rvStall);
    else rvClosedStalls.add(d.dataset.rvStall);
  }
  if (e.target.classList && e.target.classList.contains('rv-more')) rvMoreOpen = e.target.open;
}, true);

$('overview-content').addEventListener('click', async e => {
  const hist = e.target.closest('[data-rv-history]');
  if (hist) { openHistory(hist.dataset.rvHistory); return; }
  if (e.target.closest('[data-rv-stop]')) { await confirmStopRun(); return; }
  if (e.target.closest('[data-rv-retry]')) {
    runProgressFailed = '';
    renderOverview();
    loadRunProgress(selectedRepoId, selectedRunId);
    return;
  }
  const nudge = e.target.closest('[data-rv-nudge]');
  if (nudge) {
    const t = (currentRunProgress().tickets || []).find(x => x.id === nudge.dataset.rvNudge);
    if (!t) return;
    nudge.disabled = true;
    const text = `@coordinator The owner asks: ticket ${ticketNumber(t.id)} ("${rvClip(t.title, 80)}") has had no posts for ${plainDuration(t.quiet_secs)}. Please check on it and say what is happening.`;
    const r = await apiFetch(`/runs/${encodeURIComponent(selectedRepoId)}/${encodeURIComponent(selectedRunId)}/api/human/post`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ channel: 'main', text })
    });
    nudge.disabled = false;
    if (r && r.ok) toast('Asked the team lead to check');
    else if (r) toast((await r.text()).trim() || 'Could not send', 'err');
  }
});
wireDecisionCardActions($('overview-content'), { getRepoId: () => selectedRepoId });

// The opener's selector, to find it again if it is redrawn while the dialog is open.
function openerSelector(el) {
  if (!el || typeof el.getAttributeNames !== 'function') return '';
  const name = el.id ? 'id' : el.getAttributeNames().find(n => n.startsWith('data-'));
  return name ? `[${name}="${String(el.getAttribute(name)).replace(/["\\]/g, '\\$&')}"]` : '';
}

// A dialog in the Hub's own style. Resolves true only when the owner picks `actLabel`; Cancel
// has the focus, Tab stays inside, Escape (wherever the focus is) or a click outside cancels, and
// the focus goes back where it was. Escape and Tab reach nothing behind it. One at a time: asked
// for while one is open, it resolves false at once.
function confirmDialog({ title, body, keepLabel, actLabel }) {
  if (confirmOpen) return Promise.resolve(false);
  confirmOpen = true;
  const overlay = $('confirm-overlay');
  const back = document.activeElement;
  const backSel = openerSelector(back);
  const buttons = [$('confirm-cancel'), $('confirm-ok')];
  $('confirm-title').textContent = title;
  $('confirm-body').innerHTML = body;
  buttons[0].textContent = keepLabel;
  buttons[1].textContent = actLabel;
  overlay.classList.add('open');
  buttons[0].focus();
  return new Promise(resolve => {
    const onKey = e => {
      if (e.key !== 'Escape' && e.key !== 'Tab') return;
      e.preventDefault();
      e.stopImmediatePropagation();
      if (e.key === 'Escape') { done(false); return; }
      const i = buttons.indexOf(document.activeElement);
      const next = i < 0 ? 0 : (i + (e.shiftKey ? buttons.length - 1 : 1)) % buttons.length;
      buttons[next].focus();
    };
    const done = ok => {
      overlay.classList.remove('open');
      overlay.onclick = null;
      document.removeEventListener('keydown', onKey, true);
      buttons.forEach(b => { b.onclick = null; });
      confirmOpen = false;
      let to = back && back.isConnected ? back : (backSel && document.querySelector(backSel));
      if (!to) {
        to = document.querySelector('main');
        if (to) to.setAttribute('tabindex', '-1');
      }
      if (to && typeof to.focus === 'function') to.focus();
      resolve(ok);
    };
    buttons[0].onclick = () => done(false);
    buttons[1].onclick = () => done(true);
    overlay.onclick = e => { if (e.target === overlay) done(false); };
    document.addEventListener('keydown', onKey, true);
  });
}

// What Stop does to this run, true for where its builders work: in their own worktrees (saved to
// the side), directly in the project folder, or in a folder that is not a git repository.
// `p`: the running run's progress, or null when it could not be read.
function stopRunBody(p) {
  const c = (p && p.counts) || {};
  const left = p ? (c.total || 0) - (c.done || 0) : 0;
  const s = n => n === 1 ? '' : 's';
  const stops = !p ? 'The whole team stops now.'
    : left ? `The whole team stops now and stops working on the ${left} unfinished ticket${s(left)}.`
      : 'The whole team stops now.';
  const first = `<p>${esc(stops)} A stopped run cannot be picked up again; to carry on later you start a new run.</p>`;
  const finished = c.done ? ` (${c.done} finished ticket${s(c.done)})` : '';
  if (!p) {
    return `${first}<p><strong>Kept:</strong> everything already added to your project, and the run’s posts.</p>
      <p><strong>Not done:</strong> design checks waiting for you are closed.</p>`;
  }
  if (!p.is_git) {
    return `${first}<p><strong>Kept:</strong> everything the team changed, finished or not. This project has no version history, so the team works directly in your project folder and its changes are already there; they stay there. The run’s posts are kept too.</p>
      <p><strong>Not done:</strong> nothing is undone or tidied up, and design checks waiting for you are closed.</p>`;
  }
  if (p.builders_in_project) {
    return `${first}<p><strong>Kept:</strong> everything already added to your project${finished}, and the run’s posts. Unfinished changes made directly in your project folder are already there and stay there. Any other unfinished work is saved to the side.</p>
      <p><strong>Not done:</strong> work saved to the side is not added to your project, and design checks waiting for you are closed.</p>`;
  }
  return `${first}<p><strong>Kept:</strong> everything already added to your project${finished}, and the run’s posts. Unfinished work is saved to the side.</p>
      <p><strong>Not done:</strong> unfinished work is not added to your project, and design checks waiting for you are closed.</p>`;
}

// Says what Stop really does, for the repo's running run (which the header's Stop stops, even
// while another run is open).
async function confirmStopRun() {
  if (!selectedRepoId) return;
  let p = currentRunProgress();
  const active = repoSnap && repoSnap.attention && repoSnap.attention.active_run_id;
  if ((!p || !p.live) && active) {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/runs/${encodeURIComponent(active)}/progress`);
    p = r && r.ok ? await r.json() : null;
  }
  const ok = await confirmDialog({
    title: 'Stop this run?',
    body: stopRunBody(p && p.live ? p : null),
    keepLabel: 'Keep running',
    actLabel: 'Stop the run'
  });
  if (!ok) return;
  const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/swarm/stop`, { method: 'POST' });
  if (r && r.ok) toast('Stopping the run…');
  else if (r) toast(await r.text(), 'err');
}

// Says what Remove really does: the Hub forgets the project; nothing on disk is touched.
async function confirmRemoveRepo(repoId) {
  const repo = (repos || []).find(x => x.id === repoId);
  const label = repo ? repo.name : 'this project';
  return confirmDialog({
    title: `Remove “${label}” from the Hub?`,
    body: `<p>It disappears from the list in the Hub. That is all.</p>
      <p><strong>Kept:</strong> nothing on your computer is deleted. The project’s files, its runs and its Advisor chat stay in its folder, and adding the folder again brings them back.</p>
      <p><strong>Not allowed:</strong> a project cannot be removed while a run is working on it.</p>`,
    keepLabel: 'Keep it',
    actLabel: 'Remove from Hub'
  });
}
