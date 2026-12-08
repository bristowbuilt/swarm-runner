// =========================================================
// NATIVE DESKTOP BRIDGE (TAURI V2 DEEP-LINK + FOLDER PICKER)
// =========================================================
function parseDesktopHash(rawHash) {
  const hash = String(rawHash == null ? location.hash : rawHash || '');
  if (!hash.startsWith('#desktop?')) return null;
  const params = new URLSearchParams(hash.slice('#desktop?'.length));
  const repoId = (params.get('repo') || params.get('repo_id') || '').trim();
  const tab = (params.get('tab') || '').trim().toLowerCase();
  const runId = (params.get('run') || params.get('run_id') || '').trim() || null;
  if (!repoId && !tab) return null;
  return { repo_id: repoId, tab, run_id: runId };
}

window.__swarmDesktopNavigate = async function(rawPayload) {
  let payload = rawPayload;
  if (typeof payload === 'string') {
    const trimmed = payload.trim();
    if (trimmed.startsWith('#desktop?')) {
      payload = parseDesktopHash(trimmed);
    } else if (trimmed.startsWith('{')) {
      try { payload = JSON.parse(trimmed); } catch (_) { payload = null; }
    } else {
      payload = null;
    }
  }

  $('lightbox').classList.remove('open');
  closePlanDrawer();
  $('memory-drawer').classList.remove('open');
  closeSettingsModal();

  const seq = ++desktopNavSeq;
  desktopNavInFlight++;
  try {
    const obj = payload && typeof payload === 'object' ? payload : {};
    const rawTab = typeof obj.tab === 'string' ? obj.tab.trim().toLowerCase() : '';
    const repoId = String(obj.repo_id != null ? obj.repo_id : (obj.repo != null ? obj.repo : '')).trim();
    const runId = String(obj.run_id != null ? obj.run_id : (obj.run != null ? obj.run : '')).trim() || null;

    if (rawTab === 'board' || !repoId) {
      pendingDesktopNav = null;
      setViewMode('board');
      return { ok: true, view: 'board', tab: 'board' };
    }

    const targetTab = DESKTOP_REPO_TABS.has(rawTab) ? rawTab : 'overview';

    if (!repos.some(x => x.id === repoId)) {
      const r = await apiFetch('/api/repos');
      if (seq !== desktopNavSeq) return { ok: false, stale: true };
      if (!r) return { ok: false, reason: 'offline' };
      if (r.ok) {
        const data = await r.json();
        repos = data.repos || [];
        renderRepos();
      }
    }

    if (seq !== desktopNavSeq) return { ok: false, stale: true };

    if (!repos.some(x => x.id === repoId)) {
      pendingDesktopNav = null;
      setViewMode('board');
      toast(`Repository not found: ${repoId}`, 'err');
      return { ok: false, reason: 'repo_not_found' };
    }

    pendingDesktopNav = null;
    setViewMode('repo');
    await loadRepoState(repoId, { forceRunId: runId, forceTab: targetTab });
    if (seq !== desktopNavSeq) return { ok: false, stale: true };

    if (targetTab === 'advisor') {
      autoScrollAdvisor = true;
      scrollAdvisorToBottom();
    }
    return {
      ok: true,
      view: 'repo',
      repo_id: repoId,
      tab: activeTab,
      run_id: selectedRunId
    };
  } finally {
    desktopNavInFlight = Math.max(0, desktopNavInFlight - 1);
  }
};
window.__swarmNavigate = window.__swarmDesktopNavigate;

function initDesktopBridge() {
  syncDesktopUi();
  if (desktopEventSubscribed) return;
  const listen = window.__TAURI__ && window.__TAURI__.event && window.__TAURI__.event.listen;
  if (typeof listen === 'function') {
    desktopEventSubscribed = true;
    try {
      const maybePromise = listen('swarm:navigate', ev => {
        const payload = ev && typeof ev === 'object' && 'payload' in ev ? ev.payload : ev;
        window.__swarmDesktopNavigate(payload);
      });
      if (maybePromise && typeof maybePromise.catch === 'function') {
        maybePromise.catch(() => { desktopEventSubscribed = false; });
      }
    } catch (_) {
      desktopEventSubscribed = false;
    }
  }
}

initDesktopBridge();
const initialDesktopNav = parseDesktopHash(location.hash);
if (initialDesktopNav) {
  pendingDesktopNav = initialDesktopNav;
  window.__swarmDesktopNavigate(initialDesktopNav);
}
window.addEventListener('hashchange', () => {
  const nav = parseDesktopHash(location.hash);
  if (nav) {
    pendingDesktopNav = null;
    window.__swarmDesktopNavigate(nav);
  }
});

connectWs();
loadProviders({ autoOpenIfNoneReady: true });
loadUpdateCheck();
loadDiagnostics({ silent: true });
function wakeReconnect() {
  if (!hubWs || hubWs.readyState !== WebSocket.OPEN) {
    hubWsBackoffMs = 1000;
    connectWs();
  }
  if (selectedRepoId && selectedRunId && (!runWs || runWs.readyState !== WebSocket.OPEN)) {
    runWsBackoffMs = 1000;
    connectRunWs(selectedRepoId, selectedRunId);
  }
}
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'visible') wakeReconnect();
});
window.addEventListener('online', wakeReconnect);
