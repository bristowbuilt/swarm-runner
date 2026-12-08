// =========================================================
// OLED SETUP & SETTINGS MODAL (PROVIDERS, ROUTING, DIAGNOSTICS)
// =========================================================
const PROVIDER_HINTS = {
  omp: 'bun install -g @oh-my-pi/omp && omp login',
  claude: 'claude auth login  (or save an Anthropic API key on the Accounts tab)',
  antigravity: 'swarm-runner auth antigravity',
  codex: 'npm install -g @openai/codex && codex login',
  pi: 'npm install -g @mariozechner/pi-coding-agent',
  opencode: 'brew install opencode && opencode auth'
};

const OAUTH_LOGIN_PROVIDERS = new Set(['omp', 'antigravity', 'claude', 'codex']);

const STANDARD_SECRET_KEYS = [
  'ANTHROPIC_API_KEY',
  'OPENAI_API_KEY',
  'GEMINI_API_KEY',
  'OPENROUTER_API_KEY',
  'DEEPSEEK_API_KEY'
];

const SECRET_KEY_LABELS = {
  ANTHROPIC_API_KEY: 'Claude Code, Pi & OpenCode',
  OPENAI_API_KEY: 'OpenAI Codex, Pi & OpenCode',
  GEMINI_API_KEY: 'Gemini API (Pi / third-party ACP)',
  OPENROUTER_API_KEY: 'OpenRouter (OpenCode / Pi / ACP)',
  DEEPSEEK_API_KEY: 'DeepSeek (OpenCode / Pi / ACP)'
};

const ROUTING_TABS = new Set(['roles', 'accounts', 'tools']);

// The roles the Roles tab can set, in the order it lists them. Titles come from ROLE_PLAIN_INFO.
const ROUTING_ROLE_KEYS = [
  'advisor', 'coordinator', 'spec-author', 'spec-challenger', 'builder', 'tester', 'reviewer',
  'seam-reviewer', 'challenger', 'qa', 'visual-critic', 'mechanic', 'helper', 'scout'
];

// An unset role follows this role when it is set, else Default (`ModelsConfig::resolve`).
const ROLE_FOLLOWS = { advisor: 'coordinator', 'seam-reviewer': 'reviewer', qa: 'reviewer', mechanic: 'builder' };

// Effort used when a role leaves it on Auto (`default_reasoning_effort_for_role`).
const REASONING_EFFORT_DEFAULTS = {
  advisor: 'medium', coordinator: 'low', mechanic: 'low', helper: 'low',
  scout: 'medium', 'visual-critic': 'medium', qa: 'medium', tester: 'medium',
  'spec-challenger': 'medium', challenger: 'medium',
  'spec-author': 'high', reviewer: 'high', 'seam-reviewer': 'high', builder: 'high'
};

let providerCatalog = null;
let modelsSettings = null;
let modelsSettingsError = null;
let secretSummaries = null;
let remoteSettings = null;
let latestPairingGrant = null;
let remoteBusy = false;
let diagnosticsReport = null;
let updateCheck = null;
let selfUpdateState = {
  running: false,
  restarting: false,
  phase: '',
  lines: [],
  error: null,
  pollTimer: null,
  expectedOldSha: null
};
let settingsTab = 'roles';
let setupAutoOpened = false;
let routingDraft = null;
let routingDirty = false;
let smokeResults = {};
let providerLoginStates = {};
let secretBusyKeys = new Set();
// Half-typed API key fields on the Accounts tab, so a re-render keeps them.
let secretDrafts = {};

function isSafeAuthUrl(raw) {
  if (!raw || typeof raw !== 'string') return false;
  try {
    const parsed = new URL(raw);
    return parsed.protocol === 'https:' || parsed.protocol === 'http:';
  } catch (_) {
    return false;
  }
}

function cloneTarget(t) {
  const out = {
    driver: (t && t.driver) || 'acp',
    provider: (t && t.provider) || '',
    model: (t && t.model) || '',
    command: Array.isArray(t && t.command) ? t.command.slice() : []
  };
  const effort = (t && (t.reasoning_effort || t.effort)) || '';
  if (effort) out.reasoning_effort = effort;
  if (t && t.billing) out.billing = t.billing;
  if (t && Array.isArray(t.fallbacks) && t.fallbacks.length) out.fallbacks = t.fallbacks.map(cloneTarget);
  return out;
}

function initRoutingDraft(cfg) {
  if (!cfg) return;
  const roles = {};
  for (const [k, v] of Object.entries(cfg.roles || {})) roles[k] = cloneTarget(v);
  const tools = {};
  for (const [k, v] of Object.entries(cfg.tools || {})) {
    tools[k] = { models: Array.isArray(v && v.models) ? v.models.slice() : [] };
  }
  routingDraft = {
    defaults: cloneTarget(cfg.defaults),
    roles,
    failover: { chain: Array.isArray(cfg.failover && cfg.failover.chain) ? cfg.failover.chain.slice() : [] },
    tools
  };
  routingDirty = false;
  updateSettingsFootMeta();
}

// What Save would overwrite: the global file, or, with none, what projects without their own
// file run on. The open project's own file is never it. Null until the saved settings load.
function savedRoutingConfig() {
  if (!modelsSettings) return null;
  if (modelsSettings.global_config) return modelsSettings.global_config;
  if (modelsSettings.source === 'repo') return providerCatalog ? providerCatalog.recommended_config : null;
  return modelsSettings.effective_config;
}

function ensureRoutingDraft() {
  if (!routingDraft) initRoutingDraft(savedRoutingConfig());
  return routingDraft;
}

// The draft target a role key edits: 'defaults' or a set role.
function getDraftRoleTarget(roleKey) {
  if (!ensureRoutingDraft()) return cloneTarget(null);
  if (roleKey === 'defaults') return routingDraft.defaults;
  return routingDraft.roles[roleKey] || routingDraft.defaults;
}

// What a role runs on when nothing is edited: its own target, the role it follows, or Default.
function effectiveRoleTarget(roleKey) {
  if (!ensureRoutingDraft()) return cloneTarget(null);
  if (roleKey === 'defaults') return routingDraft.defaults;
  const follows = ROLE_FOLLOWS[roleKey];
  return routingDraft.roles[roleKey] || (follows && routingDraft.roles[follows]) || routingDraft.defaults;
}

function markRoutingDirty() {
  routingDirty = true;
  updateSettingsFootMeta();
}

function updateSettingsFootMeta() {
  const meta = $('settings-foot-meta');
  if (!meta) return;
  meta.textContent = routingDirty ? 'You have unsaved changes' : '';
  const save = $('settings-save-global');
  if (save) save.disabled = !modelsSettings || !routingDraft;
}

function updateSettingsReadinessIndicators() {
  const dot = $('settings-dot');
  const pill = $('settings-ready-pill');
  if (!providerCatalog) return;
  const readyCount = (providerCatalog.providers || []).filter(p => p.ready).length;
  const totalCount = (providerCatalog.providers || []).length;
  if (providerCatalog.any_ready) {
    dot.className = 'dot ok';
    pill.className = 'pill ok';
    pill.textContent = `${readyCount} of ${totalCount} tools ready`;
  } else {
    dot.className = 'dot warn';
    pill.className = 'pill warn';
    pill.textContent = 'setup needed';
  }
}

function setSettingsTab(tab) {
  settingsTab = tab;
  document.querySelectorAll('.settings-tabs [data-stab]').forEach(b => {
    b.classList.toggle('active', b.dataset.stab === tab);
  });
  document.querySelectorAll('.settings-pane').forEach(p => {
    p.classList.toggle('active', p.id === 'spane-' + tab);
  });
  const actions = $('settings-routing-actions');
  if (actions) actions.hidden = !ROUTING_TABS.has(tab);
  if (ROUTING_TABS.has(tab)) renderRoutingTabs();
  if (tab === 'integrations' && typeof loadIntegrationsSettings === 'function') {
    loadIntegrationsSettings();
  }
  if (tab === 'remote') {
    if (!remoteSettings) loadRemoteSettings();
    else renderRemoteTab();
  }
  if (tab === 'diagnostics') {
    if (!diagnosticsReport) loadDiagnostics();
    else renderDiagnosticsTab();
  }
}

function openSettingsModal(tab = 'roles') {
  $('settings-modal').classList.add('open');
  updateSettingsFootMeta();
  setSettingsTab(tab);
  if (!providerCatalog) loadProviders({ autoOpenIfNoneReady: false });
  if (!secretSummaries) loadSecrets();
  loadModelsSettings();
  if (!updateCheck) loadUpdateCheck();
  if (!remoteSettings) loadRemoteSettings();
  if (tab === 'diagnostics') loadDiagnostics();
}

function safeReleaseUrl(raw) {
  if (typeof raw !== 'string') return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol === 'https:') return parsed.href;
  } catch (_) {}
  return null;
}

function formatVersionTag(ver) {
  const s = String(ver || '').trim();
  if (!s) return '';
  return /^[vV]/.test(s) ? s : `v${s}`;
}

function renderUpdatePillHtml(u) {
  if (!u || !u.update_available || !u.latest_version) return '';
  const label = `Update available (${formatVersionTag(u.latest_version)})`;
  const safeUrl = safeReleaseUrl(u.release_url);
  if (safeUrl) {
    return `<a class="pill acc update-pill" href="${esc(safeUrl)}" target="_blank" rel="noopener noreferrer">${esc(label)}</a>`;
  }
  return `<span class="pill acc">${esc(label)}</span>`;
}

// The way to install a newer release: a button to its page and what to do there. The app
// cannot replace itself, so this says how to. `platform` is empty outside the desktop app,
// where the Mac app's steps would not apply.
function renderUpdateDownloadHtml(u, platform) {
  if (!u || !u.update_available || !u.latest_version) return '';
  const url = safeReleaseUrl(u.release_url);
  if (!url) return '';
  const plat = String(platform || '');
  const how = /Mac/i.test(plat)
    ? 'On the release page, download the <code>.dmg</code> for your Mac, open it, and drag Swarm Runner into Applications to replace this copy. Installed with Homebrew? Run <code>brew upgrade --cask swarm-runner</code> instead.'
    : /Win/i.test(plat)
      ? 'On the release page, download and run the Windows <code>.msi</code> or <code>.exe</code> installer to replace this copy.'
      : 'On the release page, download the app or installer for your system.';
  return `<div class="update-download">
      <a class="btn primary sm" href="${esc(url)}" target="_blank" rel="noopener noreferrer">Download ${esc(formatVersionTag(u.latest_version))} ↗</a>
      <span class="update-download-help">${how} Then quit Swarm Runner and open it again.</span>
    </div>`;
}

function renderSettingsUpdateSlot() {
  const slot = $('settings-update-slot');
  if (!slot) return;
  const pillHtml = renderUpdatePillHtml(updateCheck);
  if (pillHtml) {
    slot.innerHTML = pillHtml;
    slot.style.display = 'inline-flex';
  } else {
    slot.innerHTML = '';
    slot.style.display = 'none';
  }
}

async function loadUpdateCheck({ refresh = false } = {}) {
  try {
    const endpoint = refresh ? '/api/update-check?refresh=1' : '/api/update-check';
    const r = await apiFetch(endpoint);
    if (!r || !r.ok) return;
    updateCheck = await r.json();
    renderSettingsUpdateSlot();
    if ($('settings-modal').classList.contains('open') && settingsTab === 'diagnostics') {
      renderDiagnosticsTab();
    }
  } catch (_) {}
}

function closeSettingsModal() {
  $('settings-modal').classList.remove('open');
}

async function loadSecrets() {
  const r = await apiFetch('/api/settings/secrets');
  if (!r || !r.ok) return;
  const data = await r.json();
  secretSummaries = Array.isArray(data && data.secrets) ? data.secrets : [];
  renderRoutingTabs();
}

async function saveSecretKey(key, value) {
  const trimmedKey = String(key || '').trim();
  const rawVal = String(value || '');
  if (!trimmedKey) {
    toast('Secret key name is required.', 'err');
    return false;
  }
  if (!rawVal.trim()) {
    toast(`Paste a value for ${trimmedKey} before saving.`, 'err');
    return false;
  }
  secretBusyKeys.add(trimmedKey);
  renderRoutingTabs();
  try {
    const r = await apiFetch('/api/settings/secrets', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ key: trimmedKey, value: rawVal })
    });
    if (!r) return false;
    if (r.ok) {
      const saved = await r.json();
      const hint = saved && saved.summary && saved.summary.masked_hint ? ` (${saved.summary.masked_hint})` : '';
      toast(`Saved ${trimmedKey}${hint} to local 0o600 vault`);
      await Promise.all([
        loadSecrets(),
        loadProviders({ autoOpenIfNoneReady: false }),
        typeof loadIntegrationsSettings === 'function' ? loadIntegrationsSettings() : Promise.resolve()
      ]);
      return true;
    } else {
      const errText = (await r.text()).trim();
      toast(errText || `Failed to save ${trimmedKey} (HTTP ${r.status})`, 'err');
      return false;
    }
  } finally {
    secretBusyKeys.delete(trimmedKey);
    renderRoutingTabs();
  }
}

async function deleteSecretKey(key) {
  const trimmedKey = String(key || '').trim();
  if (!trimmedKey) return;
  secretBusyKeys.add(trimmedKey);
  renderRoutingTabs();
  try {
    const r = await apiFetch(`/api/settings/secrets/${encodeURIComponent(trimmedKey)}`, {
      method: 'DELETE'
    });
    if (!r) return;
    if (r.ok) {
      toast(`Removed ${trimmedKey} from local vault`);
      await Promise.all([
        loadSecrets(),
        loadProviders({ autoOpenIfNoneReady: false }),
        typeof loadIntegrationsSettings === 'function' ? loadIntegrationsSettings() : Promise.resolve()
      ]);
    } else {
      const errText = (await r.text()).trim();
      toast(errText || `Failed to remove ${trimmedKey} (HTTP ${r.status})`, 'err');
    }
  } finally {
    secretBusyKeys.delete(trimmedKey);
    renderRoutingTabs();
  }
}

async function triggerProviderLogin(providerId) {
  const id = String(providerId || '').trim().toLowerCase();
  if (!id) return;
  providerLoginStates[id] = { loading: true, status: 'starting', instructions: `Starting ${id} sign-in…`, output: '', auth_url: null, ready: false };
  renderRoutingTabs();

  const r = await apiFetch(`/api/providers/${encodeURIComponent(id)}/login`, {
    method: 'POST'
  });
  if (!r) {
    providerLoginStates[id] = {
      loading: false,
      status: 'failed',
      auth_url: null,
      instructions: 'Hub unreachable while starting sign-in.',
      output: '',
      ready: false
    };
  } else if (r.ok) {
    const data = await r.json();
    providerLoginStates[id] = { loading: false, ...data };
    if (data.status === 'completed' && data.ready) {
      toast(`${id} signed in and ready`);
    } else if (data.status === 'awaiting_browser') {
      toast(`Continue ${id} sign-in in your browser`);
    } else if (data.status === 'not_installed') {
      toast(`${id} CLI is not installed yet`, 'err');
    }
    await loadProviders({ autoOpenIfNoneReady: false });
  } else {
    const errText = (await r.text()).trim();
    providerLoginStates[id] = {
      loading: false,
      status: 'failed',
      auth_url: null,
      instructions: errText || `Login request failed (HTTP ${r.status})`,
      output: '',
      ready: false
    };
    toast(errText || `Login failed for ${id}`, 'err');
  }
  renderRoutingTabs();
}

async function loadProviders({ autoOpenIfNoneReady = false } = {}) {
  const r = await apiFetch('/api/providers');
  if (!r || !r.ok) return;
  providerCatalog = await r.json();
  updateSettingsReadinessIndicators();
  if (autoOpenIfNoneReady && !setupAutoOpened && !providerCatalog.any_ready) {
    setupAutoOpened = true;
    openSettingsModal('tools');
  }
  renderRoutingTabs();
}

async function loadModelsSettings() {
  const qs = selectedRepoId ? `?repo_id=${encodeURIComponent(selectedRepoId)}` : '';
  let r = await apiFetch(`/api/settings/models${qs}`);
  // A remembered project that was since removed: the global settings still apply.
  if (qs && r && r.status === 404) r = await apiFetch('/api/settings/models');
  if (r && r.ok) {
    modelsSettings = await r.json();
    modelsSettingsError = null;
  } else {
    // Without the saved settings there is nothing safe to show or save.
    modelsSettings = null;
    modelsSettingsError = r ? ((await r.text()).trim() || `HTTP ${r.status}`) : 'The Hub did not answer.';
  }
  if (!routingDirty) {
    routingDraft = null;
    ensureRoutingDraft();
  } else if (modelsSettingsError) {
    toast(`Could not reload your model settings, so Save is off: ${modelsSettingsError}`, 'err');
  }
  updateSettingsFootMeta();
  renderRoutingTabs();
}

function updateSettingsBehindBadge() {
  const badge = $('settings-behind-badge');
  const su = diagnosticsReport && diagnosticsReport.self_update;
  const behind = Boolean(su && su.rebuild_available);
  if (badge) {
    badge.style.display = behind ? 'inline-block' : 'none';
  }
}

async function loadDiagnostics({ silent = false } = {}) {
  const pane = $('spane-diagnostics');
  if (!silent && !diagnosticsReport && $('settings-modal').classList.contains('open')) {
    pane.innerHTML = '<div class="empty-state"><p>Collecting toolchain &amp; runtime diagnostics…</p></div>';
  }
  const r = await apiFetch('/api/diagnostics');
  if (!r || !r.ok) return;
  diagnosticsReport = await r.json();
  const su = diagnosticsReport && diagnosticsReport.self_update;
  if (su && !su.update_in_progress && (selfUpdateState.running || selfUpdateState.restarting)) {
    const shaChanged = Boolean(
      selfUpdateState.expectedOldSha && su.running_sha && su.running_sha !== selfUpdateState.expectedOldSha
    );
    selfUpdateState.running = false;
    selfUpdateState.restarting = false;
    selfUpdateState.phase = shaChanged ? 'done' : '';
    if (shaChanged) {
      selfUpdateState.lines = [];
      selfUpdateState.error = null;
      selfUpdateState.expectedOldSha = su.running_sha;
    }
  }
  updateSettingsBehindBadge();
  syncDesktopUi();
  if ($('settings-modal').classList.contains('open') && settingsTab === 'diagnostics') {
    renderDiagnosticsTab();
  }
}

