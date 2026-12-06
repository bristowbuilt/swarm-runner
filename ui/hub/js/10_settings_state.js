// =========================================================
// OLED SETUP & SETTINGS MODAL (PROVIDERS, ROUTING, DIAGNOSTICS)
// =========================================================
const PROVIDER_HINTS = {
  omp: 'bun install -g @oh-my-pi/omp && omp login',
  claude: 'claude auth login  (or save ANTHROPIC_API_KEY below)',
  antigravity: 'swarm-runner auth antigravity',
  codex: 'codex login  (or save OPENAI_API_KEY below)',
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

const ROUTING_ROLES = [
  { key: 'advisor', title: 'Advisor', subtitle: 'Read-only codebase planner, interviewer & brief drafter (roles.advisor)' },
  { key: 'coordinator', title: 'Coordinator', subtitle: 'Fast swarm orchestrator & router (roles.coordinator)' },
  { key: 'defaults', title: 'Builders (Defaults)', subtitle: 'Default implementation & vertical-slice builder harness (defaults)' },
  { key: 'spec-author', title: 'Spec Author', subtitle: 'Full-Scope PDD invariants & proof author (roles.spec-author)' },
  { key: 'reviewer', title: 'Reviewers & QA', subtitle: 'Independent verification & audit harness (roles.reviewer)' },
  { key: 'visual-critic', title: 'Visual Critic', subtitle: 'Real-browser visual QA loop harness (roles.visual-critic)' },
  { key: 'scout', title: 'Scouts', subtitle: 'Read-only code mappers; they need file listing and search tools (roles.scout)' },
  { key: 'mechanic', title: 'Mechanic', subtitle: 'Surgical quick-tweak worktree runner (roles.mechanic)' }
];

const REASONING_EFFORT_DEFAULTS = {
  advisor: 'medium',
  coordinator: 'low',
  defaults: 'high',
  'spec-author': 'high',
  reviewer: 'high',
  'visual-critic': 'medium',
  scout: 'medium',
  mechanic: 'low'
};

let providerCatalog = null;
let modelsSettings = null;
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
let settingsTab = 'providers';
let setupAutoOpened = false;
let routingDraft = null;
let roleSearch = { advisor: '', defaults: '', reviewer: '' };
let smokeResults = {};
let providerLoginStates = {};
let secretBusyKeys = new Set();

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
  // Not editable on this screen yet, but kept so a save never erases them.
  if (t && t.billing) out.billing = t.billing;
  if (t && Array.isArray(t.fallbacks) && t.fallbacks.length) out.fallbacks = t.fallbacks.map(cloneTarget);
  return out;
}

function initRoutingDraft(cfg) {
  if (!cfg) return;
  const roles = cfg.roles || {};
  const defaults = cloneTarget(cfg.defaults);
  const advisor = cloneTarget(roles.advisor || roles.coordinator || defaults);
  const reviewer = cloneTarget(roles.reviewer || roles['visual-critic'] || defaults);
  const extraRoles = {};
  for (const [k, v] of Object.entries(roles)) {
    if (k !== 'advisor' && k !== 'reviewer' && k !== 'visual-critic') {
      extraRoles[k] = cloneTarget(v);
    }
  }
  routingDraft = {
    defaults,
    roles: {
      ...extraRoles,
      advisor,
      reviewer,
      'visual-critic': cloneTarget(roles['visual-critic'] || reviewer)
    },
    failover: {
      chain: Array.isArray(cfg.failover && cfg.failover.chain) ? cfg.failover.chain.slice() : []
    },
    tools: cfg.tools || {}
  };
}

function getDraftRoleTarget(roleKey) {
  if (!routingDraft) {
    initRoutingDraft((modelsSettings && (modelsSettings.global_config || modelsSettings.effective_config)) || (providerCatalog && providerCatalog.recommended_config));
  }
  if (!routingDraft) return cloneTarget(null);
  if (roleKey === 'defaults') return routingDraft.defaults;
  return routingDraft.roles[roleKey] || routingDraft.defaults;
}

function setDraftRoleTarget(roleKey, target) {
  if (!routingDraft) initRoutingDraft(providerCatalog && providerCatalog.recommended_config);
  if (!routingDraft) return;
  const clean = cloneTarget(target);
  if (roleKey === 'defaults') {
    routingDraft.defaults = clean;
  } else if (roleKey === 'reviewer') {
    routingDraft.roles.reviewer = clean;
    routingDraft.roles['visual-critic'] = cloneTarget(clean);
  } else {
    routingDraft.roles[roleKey] = clean;
  }
}

function parseCommandInput(raw) {
  const trimmed = String(raw || '').trim();
  if (!trimmed) return [];
  if (trimmed.startsWith('[')) {
    try {
      const parsed = JSON.parse(trimmed);
      if (Array.isArray(parsed)) return parsed.map(x => String(x).trim()).filter(Boolean);
    } catch (_) {}
  }
  return trimmed.split(/\s+/).filter(Boolean);
}

function allDiscoveredModels() {
  if (!providerCatalog || !Array.isArray(providerCatalog.providers)) return [];
  const out = [];
  for (const p of providerCatalog.providers) {
    for (const m of (p.models || [])) {
      out.push({
        id: m.id,
        label: m.label || m.id,
        provider: m.provider || p.id,
        driver: m.driver || p.driver,
        command: Array.isArray(m.command) ? m.command : [],
        context_window: m.context_window,
        note: m.note,
        providerLabel: p.label,
        providerReady: !!p.ready,
        providerInstalled: !!p.installed
      });
    }
  }
  return out;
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
    pill.textContent = `${readyCount} / ${totalCount} ready`;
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
  if (tab === 'providers') renderProvidersTab();
  if (tab === 'routing') {
    if (!modelsSettings) loadModelsSettings();
    else renderRoutingTab();
  }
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

function openSettingsModal(tab = 'providers') {
  $('settings-modal').classList.add('open');
  setSettingsTab(tab);
  if (!providerCatalog) loadProviders({ autoOpenIfNoneReady: false });
  if (!secretSummaries) loadSecrets();
  if (!modelsSettings) loadModelsSettings();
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
  const how = /Mac/i.test(String(platform || ''))
    ? 'On the release page, download the <code>.dmg</code> for your Mac, open it, and drag Swarm Runner into Applications to replace this copy. Installed with Homebrew? Run <code>brew upgrade --cask swarm-runner</code> instead.'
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
  if ($('settings-modal').classList.contains('open') && settingsTab === 'providers') {
    renderProvidersTab();
  }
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
  renderProvidersTab();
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
    if ($('settings-modal').classList.contains('open') && settingsTab === 'providers') {
      renderProvidersTab();
    }
  }
}

async function deleteSecretKey(key) {
  const trimmedKey = String(key || '').trim();
  if (!trimmedKey) return;
  secretBusyKeys.add(trimmedKey);
  renderProvidersTab();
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
    if ($('settings-modal').classList.contains('open') && settingsTab === 'providers') {
      renderProvidersTab();
    }
  }
}

async function triggerProviderLogin(providerId) {
  const id = String(providerId || '').trim().toLowerCase();
  if (!id) return;
  providerLoginStates[id] = { loading: true, status: 'starting', instructions: `Starting ${id} sign-in…`, output: '', auth_url: null, ready: false };
  renderProvidersTab();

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
  if ($('settings-modal').classList.contains('open') && settingsTab === 'providers') {
    renderProvidersTab();
  }
}

async function loadProviders({ autoOpenIfNoneReady = false } = {}) {
  const pane = $('spane-providers');
  if (!providerCatalog && $('settings-modal').classList.contains('open')) {
    pane.innerHTML = '<div class="empty-state"><p>Probing installed harnesses…</p></div>';
  }
  const r = await apiFetch('/api/providers');
  if (!r || !r.ok) return;
  providerCatalog = await r.json();
  updateSettingsReadinessIndicators();
  if (!routingDraft && providerCatalog.recommended_config) {
    initRoutingDraft(providerCatalog.recommended_config);
  }
  if (autoOpenIfNoneReady && !setupAutoOpened && !providerCatalog.any_ready) {
    setupAutoOpened = true;
    openSettingsModal('providers');
  }
  if ($('settings-modal').classList.contains('open')) {
    renderProvidersTab();
    if (settingsTab === 'routing') renderRoutingTab();
  }
}

async function loadModelsSettings() {
  const qs = selectedRepoId ? `?repo_id=${encodeURIComponent(selectedRepoId)}` : '';
  const r = await apiFetch(`/api/settings/models${qs}`);
  if (!r || !r.ok) return;
  modelsSettings = await r.json();
  initRoutingDraft(modelsSettings.global_config || modelsSettings.effective_config);
  $('settings-foot-meta').textContent = `source: ${modelsSettings.source} · ${modelsSettings.global_path}`;
  if ($('settings-modal').classList.contains('open') && settingsTab === 'routing') {
    renderRoutingTab();
  }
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
    pane.innerHTML = '<div class="empty-state"><p>Collecting toolchain &amp; daemon diagnostics…</p></div>';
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
  if ($('settings-modal').classList.contains('open') && settingsTab === 'diagnostics') {
    renderDiagnosticsTab();
  }
}

