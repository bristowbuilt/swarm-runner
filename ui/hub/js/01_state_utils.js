const $ = id => document.getElementById(id);
const MAX_ATT = 4;
const MAX_ATT_BYTES = 25 * 1024 * 1024;
const AUTO_COMPRESS_BYTES = 4 * 1024 * 1024;
const MAX_COMPRESS_DIM = 2048;
const ALLOWED_MIME = new Set(['image/png', 'image/jpeg', 'image/webp', 'image/gif']);

let repos = [];
let boardCards = [];
let boardFilterRepo = 'all';
const MAX_CAMPAIGN_TICKETS = 16;
let selectedCampaignRepoId = null;
let selectedCampaignRepoName = '';
let selectedCampaignBriefIds = new Set();
// Brief id -> the brief in the same Batch it starts after (one each).
let batchStartsAfter = new Map();
let batchStagingMode = false;
let campaignLaunchInFlight = false;
let viewMode = localStorage.getItem('swarm_hub_mode') || 'board'; // 'board' | 'repo'
let selectedRepoId = localStorage.getItem('swarm_hub_repo') || null;
let selectedRunId = null;
let activeTab = 'advisor';
let repoSnap = null;
let runBoard = null;
let runPlan = null;
let diffSnap = null;
let runWs = null;
let runWsKey = null;
let memScope = 'repo';
let manageWorkers = false;
let autoScrollAdvisor = true;

let liveStream = { text: '', steps: [] };
let pendingAttachments = [];
let interviewDrafts = {};
let briefDrafts = {};
let planDrawer = {
  open: false,
  kind: null,
  repoId: null,
  repoName: '',
  id: null,
  brief: null,
  interview: null,
  mode: 'preview',
  saving: false,
  launching: false,
  dismissing: false,
  revising: false,
  reviseStatus: '',
  reviseFeedback: ''
};
let blueprintDrawer = {
  open: false,
  repoId: null,
  repoName: '',
  id: null,
  blueprint: null,
  tab: 'spec',
  editing: false,
  draftSpec: null,
  saving: false,
  challenging: false,
  addressing: false,
  locking: false,
  materializing: false,
  dismissing: false,
  forceLock: false,
  applyToDisk: true,
  commitBootstrap: false,
  error: ''
};

const DESKTOP_REPO_TABS = new Set(['advisor', 'overview', 'diff', 'activity', 'github', 'linear']);
let pendingDesktopNav = null;
let desktopNavSeq = 0;
let desktopNavInFlight = 0;
let desktopEventSubscribed = false;

function isDesktopApp() {
  return Boolean(window.__TAURI__ && window.__TAURI__.core && typeof window.__TAURI__.core.invoke === 'function');
}

function isWindowsClient() {
  const plat = String((typeof navigator !== 'undefined' && (navigator.platform || navigator.userAgent)) || '');
  return /Win/i.test(plat);
}

function isWindowsPath(p) {
  const s = String(p || '').trim();
  return /^[a-zA-Z]:[\\/]/.test(s) || /^\\\\[^\\]/.test(s) || /\.exe$/i.test(s);
}

function isWindowsDiagnostics(d) {
  const home = String((d && d.hub_home) || '').trim();
  const bin = String((d && d.binary_path) || '').trim();
  if (home || bin) {
    return isWindowsPath(home) || isWindowsPath(bin);
  }
  return isWindowsClient();
}

function syncDesktopUi() {
  const desktop = isDesktopApp();
  const win = typeof diagnosticsReport !== 'undefined' && diagnosticsReport
    ? isWindowsDiagnostics(diagnosticsReport)
    : isWindowsClient();
  const browseBtn = $('browse-repo-btn');
  const submitBtn = $('submit-add-repo');
  const pathInput = $('add-repo-path');
  const diagTabBtn = document.querySelector('.settings-tabs [data-stab="diagnostics"]');
  if (browseBtn) browseBtn.style.display = desktop ? 'inline-flex' : 'none';
  if (submitBtn) submitBtn.className = desktop ? 'btn sm' : 'btn primary sm';
  if (pathInput) {
    pathInput.placeholder = win ? 'C:\\Users\\you\\project or ~/project' : '/path/to/repo or ~/project';
  }
  if (diagTabBtn) {
    diagTabBtn.textContent = win ? 'Diagnostics' : 'Diagnostics & Daemon';
  }
}

function esc(s) {
  return String(s == null ? '' : s)
    .replace(/&/g, '&amp;').replace(/</g, '&lt;')
    .replace(/>/g, '&gt;').replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

function toast(msg, kind = 'ok') {
  const el = $('toast');
  el.textContent = msg;
  el.className = `toast show ${kind}`;
  clearTimeout(el._t);
  el._t = setTimeout(() => { el.className = 'toast'; }, 4200);
}

let pairingRequired = false;

function openPairingOverlay(errMsg = '') {
  pairingRequired = true;
  $('offline-banner').className = 'offline-banner';
  const overlay = $('pair-overlay');
  if (overlay && !overlay.classList.contains('open')) {
    overlay.classList.add('open');
    const inp = $('pair-token-input');
    if (inp) setTimeout(() => inp.focus(), 50);
  }
  const errEl = $('pair-error');
  if (errEl) {
    errEl.textContent = errMsg;
    errEl.classList.toggle('show', Boolean(errMsg));
  }
}

function closePairingOverlay() {
  pairingRequired = false;
  const overlay = $('pair-overlay');
  if (overlay) overlay.classList.remove('open');
  const errEl = $('pair-error');
  if (errEl) {
    errEl.textContent = '';
    errEl.classList.remove('show');
  }
  const inp = $('pair-token-input');
  if (inp) inp.value = '';
}

function openMobileDrawer() {
  const side = $('sidebar');
  const bd = $('mobile-drawer-backdrop');
  if (side) side.classList.add('mobile-open');
  if (bd) bd.classList.add('open');
}

function closeMobileDrawer() {
  const side = $('sidebar');
  const bd = $('mobile-drawer-backdrop');
  if (side) side.classList.remove('mobile-open');
  if (bd) bd.classList.remove('open');
}

function syncMobileNav() {
  const titleEl = $('mobile-topbar-title');
  if (titleEl) {
    titleEl.textContent = viewMode === 'repo' && repoSnap && repoSnap.repo
      ? repoSnap.repo.name
      : 'All Work';
  }
  document.querySelectorAll('#mobile-bottom-nav [data-mnav]').forEach(btn => {
    const key = btn.dataset.mnav;
    let isActive = false;
    if (key === 'board') isActive = viewMode === 'board';
    else if (key === 'advisor') isActive = viewMode === 'repo' && activeTab === 'advisor';
    else if (key === 'overview') isActive = viewMode === 'repo' && activeTab === 'overview';
    btn.classList.toggle('active', isActive);
  });
}

async function apiFetch(url, opts) {
  try {
    const resp = await fetch(url, { credentials: 'same-origin', ...(opts || {}) });
    if (resp.status === 401 && url !== '/api/pair') {
      openPairingOverlay();
    }
    return resp;
  } catch (_) {
    if (!pairingRequired) {
      $('offline-banner').className = 'offline-banner active';
      toast('Cannot reach swarm-runner ui — run `swarm-runner ui` in your terminal.', 'err');
    }
    return null;
  }
}

function applyTheme(theme) {
  document.documentElement.setAttribute('data-theme', theme);
  localStorage.setItem('swarm_theme', theme);
}
const savedTheme = localStorage.getItem('swarm_theme');
applyTheme(savedTheme || 'dark');
$('theme-btn').onclick = () => {
  const cur = document.documentElement.getAttribute('data-theme') || 'dark';
  applyTheme(cur === 'dark' ? 'light' : 'dark');
};

function setViewMode(mode) {
  viewMode = mode;
  localStorage.setItem('swarm_hub_mode', mode);
  $('board-view').classList.toggle('active', mode === 'board');
  $('repo-view').classList.toggle('active', mode === 'repo');
  $('nav-board-btn').classList.toggle('active', mode === 'board');
  closeMobileDrawer();
  syncMobileNav();
  renderRepos();
  if (mode !== 'repo' && typeof stopRunProgress === 'function') stopRunProgress();
  if (mode === 'board') loadBoardCards();
}

function setTab(tab) {
  if (!tab) return;
  activeTab = tab;
  document.querySelectorAll('.tabs-bar .tab-btn').forEach(b => b.classList.toggle('active', b.dataset.tab === tab));
  document.querySelectorAll('.tab-panel').forEach(p => p.classList.toggle('active', p.id === 'panel-' + tab));
  syncMobileNav();
  if (tab === 'diff' && selectedRepoId) loadDiff(selectedRepoId);
  if ((tab === 'overview' || tab === 'activity') && selectedRepoId && selectedRunId) loadRunBoard(selectedRepoId, selectedRunId);
  else if (typeof renderBlockerBanner === 'function') renderBlockerBanner();
}
document.querySelectorAll('.tabs-bar .tab-btn').forEach(b => { b.onclick = () => setTab(b.dataset.tab); });
$('nav-board-btn').onclick = () => setViewMode('board');
$('back-to-board').onclick = () => setViewMode('board');
$('mobile-drawer-btn').onclick = () => {
  if ($('sidebar').classList.contains('mobile-open')) closeMobileDrawer();
  else openMobileDrawer();
};
$('mobile-drawer-backdrop').onclick = closeMobileDrawer;
$('mobile-settings-btn').onclick = () => {
  closeMobileDrawer();
  openSettingsModal('roles');
};
$('mobile-bottom-nav').addEventListener('click', async e => {
  const btn = e.target.closest('[data-mnav]');
  if (!btn) return;
  const target = btn.dataset.mnav;
  if (target === 'repos') {
    openMobileDrawer();
    return;
  }
  if (target === 'board') {
    setViewMode('board');
    return;
  }
  const repoId = selectedRepoId || (repos[0] && repos[0].id);
  if (!repoId) {
    openMobileDrawer();
    toast('Select or add a repository first.');
    return;
  }
  setViewMode('repo');
  await loadRepoState(repoId, { forceTab: target });
});

