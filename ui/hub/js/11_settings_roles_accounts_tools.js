// =========================================================
// SETTINGS: ROLES, ACCOUNTS AND TOOLS
// =========================================================
const TOOL_NAMES = {
  claude: 'Claude Code', codex: 'Codex', antigravity: 'Antigravity', omp: 'omp', pi: 'pi', opencode: 'OpenCode'
};

// How each tool can be paid for. Only `enforced` tools are made to follow the choice; the
// others are given the saved keys and pick for themselves (`Billing` in src/core/providers.rs).
// On Automatic, only a tool's sign-in check can say which it uses; without that, the tool decides.
const TOOL_PAY = {
  claude: { sub: 'Claude subscription', key: true, enforced: true },
  codex: { sub: 'ChatGPT subscription', key: true, enforced: true },
  antigravity: { sub: 'Google account' },
  omp: { sub: "omp's own sign-in", key: true },
  pi: { key: true },
  opencode: { key: true }
};

// The API key a `vendor/model` id runs on, for pi, omp and OpenCode.
const KEY_FOR_VENDOR = {
  anthropic: 'ANTHROPIC_API_KEY', openai: 'OPENAI_API_KEY', google: 'GEMINI_API_KEY', gemini: 'GEMINI_API_KEY',
  openrouter: 'OPENROUTER_API_KEY', deepseek: 'DEEPSEEK_API_KEY'
};
const KEY_NAMES = {
  ANTHROPIC_API_KEY: 'Anthropic', OPENAI_API_KEY: 'OpenAI', GEMINI_API_KEY: 'Google Gemini',
  OPENROUTER_API_KEY: 'OpenRouter', DEEPSEEK_API_KEY: 'DeepSeek'
};

let openFallbacks = new Set();
let addRoleMenuOpen = false;
let openModelPickers = new Set();
let modelFilters = {};

function providerById(id) {
  return ((providerCatalog && providerCatalog.providers) || []).find(p => p.id === id) || null;
}

function isSpawnPreflightFailure(p) {
  return !!(p && p.installed && !p.ready && /spawn preflight failed/i.test(String(p.detail || '')));
}

function parseSpawnPreflightDetail(detail) {
  const raw = String(detail || '').trim();
  const m = /^spawn preflight failed for [^\s(]+\s*\((.+?)\):\s*(.*?)(?:\s*—\s*Fix:\s*(.*))?$/i.exec(raw);
  if (!m) return { path: '', error: raw, fix: '' };
  return { path: (m[1] || '').trim(), error: (m[2] || '').trim(), fix: (m[3] || '').trim() };
}

function spawnPreflightBannerHtml(providers) {
  const failed = (providers || []).filter(isSpawnPreflightFailure);
  if (!failed.length) return '';
  const items = failed.map(p => {
    const info = parseSpawnPreflightDetail(p.detail);
    const pathHtml = info.path ? ` <span class="rt-mono">${esc(info.path)}</span>` : '';
    const errHtml = info.error ? `: ${esc(info.error)}` : '';
    const fixHtml = info.fix ? `<div style="margin-top:2px">Suggested fix: ${esc(info.fix)}</div>` : '';
    return `<div style="margin-top:6px"><b>${esc(toolName(p.id))}</b>${pathHtml}${errHtml}${fixHtml}</div>`;
  }).join('');
  return `<div class="setup-callout provider-login-box bad" role="alert"><strong>Pre-launch spawn check failed.</strong> Runs using these tools will pause until the executable can launch cleanly:${items}</div>`;
}

function toolName(id) {
  return TOOL_NAMES[id] || (providerById(id) || {}).label || id;
}

// Which tool runs a target. Older files may leave `provider` empty, so fall back on the driver
// and command. An ACP command Swarm Runner does not know is named by its program.
function toolOf(t) {
  if (TOOL_PAY[t.provider]) return t.provider;
  if (t.driver === 'claude' || t.driver === 'codex' || t.driver === 'pi') return t.driver;
  const cmd = (t.command || []).join(' ');
  if (/opencode/.test(cmd)) return 'opencode';
  if (/\bomp\b|\/omp /.test(cmd)) return 'omp';
  if (t.provider) return t.provider;
  return t.command && t.command.length ? String(t.command[0]).split(/[\\/]/).pop() : 'antigravity';
}

function roleTitle(key) {
  return key === 'defaults' ? 'Default' : getRolePlainInfo(key).title;
}

function roleDescription(key) {
  if (key === 'defaults') return 'Every role not listed below';
  const doing = getRolePlainInfo(key).doing;
  return doing.charAt(0).toUpperCase() + doing.slice(1);
}

function setRoleKeys() {
  const roles = routingDraft.roles;
  const extra = Object.keys(roles).filter(k => !ROUTING_ROLE_KEYS.includes(k)).sort();
  return ROUTING_ROLE_KEYS.filter(k => roles[k]).concat(extra);
}

// The models a tool offers in the Model menus: the ones ticked on the Tools tab, or all of them.
// The current model always stays, so opening the menu never changes a role.
function menuModels(tool, current) {
  const all = (providerById(tool) || {}).models || [];
  const chosen = ((routingDraft.tools || {})[tool] || {}).models || [];
  const picked = all.filter(m => chosen.includes(m.id));
  // Ticked models this tool no longer lists (say, a removed key) must not empty the menu.
  const list = picked.length ? picked : all.slice();
  if (current && !list.some(m => m.id === current)) {
    list.unshift(all.find(m => m.id === current) || { id: current, label: current });
  }
  return list;
}

function modelLabel(tool, id) {
  const m = ((providerById(tool) || {}).models || []).find(x => x.id === id);
  return (m && m.label) || id || 'no model';
}

function vendorOf(id) {
  const s = String(id || '');
  return s.includes('/') ? s.split('/')[0] : '';
}

function modelOptionsHtml(list, current) {
  const opt = m => `<option value="${esc(m.id)}"${m.id === current ? ' selected' : ''}>${esc(m.label || m.id)}</option>`;
  if (!list.some(m => vendorOf(m.id))) return list.map(opt).join('');
  const groups = {};
  for (const m of list) (groups[vendorOf(m.id) || 'other'] = groups[vendorOf(m.id) || 'other'] || []).push(m);
  return Object.entries(groups).map(([g, ms]) => `<optgroup label="${esc(g)}">${ms.map(opt).join('')}</optgroup>`).join('');
}

function apiKeyFor(tool, model) {
  if (tool === 'claude') return 'ANTHROPIC_API_KEY';
  if (tool === 'codex') return 'OPENAI_API_KEY';
  const vendor = vendorOf(model).toLowerCase();
  if (!vendor) return null;
  return KEY_FOR_VENDOR[vendor] || `${vendor.toUpperCase().replace(/[^A-Z0-9]/g, '_')}_API_KEY`;
}

function keyName(key) {
  return KEY_NAMES[key] || key.replace(/_API_KEY$/, '').toLowerCase().replace(/(^|_)(\w)/g, (_, sep, c) => (sep ? ' ' : '') + c.toUpperCase());
}

function keyLabel(key) {
  return key ? `${keyName(key)} API key` : 'a saved API key';
}

// What the sign-in check found for Claude Code and Codex: { sub: 'Claude Max subscription' } when
// it runs on a subscription, { key: true } when only on an API key, null when it cannot tell.
function probedPay(tool) {
  const p = providerById(tool);
  if (!p || !p.ready || !TOOL_PAY[tool] || !TOOL_PAY[tool].enforced) return null;
  const m = /runs on your (.+?)\s*subscription/i.exec(p.detail || '');
  if (m) return { sub: `${m[1]} subscription` };
  return /billed per use/i.test(p.detail || '') ? { key: true } : null;
}

// Who pays for a target: { id, kind: 'sub' | 'key' | 'auto', label }. Automatic follows what the
// tool's sign-in check found; when it found nothing, kind is 'auto': the tool decides.
function payerOf(t) {
  const tool = toolOf(t);
  const pay = TOOL_PAY[tool] || {};
  const probed = probedPay(tool);
  let kind = t.billing === 'subscription' ? 'sub' : t.billing === 'api_key' ? 'key' : '';
  if (!kind) kind = probed ? (probed.sub ? 'sub' : 'key') : pay.sub && !pay.key ? 'sub' : 'auto';
  if (kind === 'auto') return { id: `auto:${tool}`, kind, label: `however ${toolName(tool)} decides` };
  if (kind === 'sub') {
    const label = (probed && probed.sub) || pay.sub || `${toolName(tool)}'s own sign-in`;
    return { id: `sub:${tool}`, kind, label };
  }
  const key = apiKeyFor(tool, t.model);
  return { id: `key:${key || '?'}`, kind, label: keyLabel(key) };
}

function payOptions(t) {
  const tool = toolOf(t);
  const pay = TOOL_PAY[tool] || {};
  const opts = [['', 'Automatic']];
  if (pay.sub || t.billing === 'subscription') opts.push(['subscription', pay.sub || 'Subscription']);
  if (pay.key || t.billing === 'api_key') opts.push(['api_key', keyLabel(apiKeyFor(tool, t.model))]);
  return opts;
}

function applyTool(entry, toolId) {
  const p = providerById(toolId);
  const first = menuModels(toolId, '')[0];
  entry.provider = toolId;
  entry.driver = (first && first.driver) || (p && p.driver) || entry.driver;
  entry.model = first ? first.id : '';
  entry.command = first && Array.isArray(first.command) ? first.command.slice() : [];
  const pay = TOOL_PAY[toolId] || {};
  if ((entry.billing === 'subscription' && !pay.sub) || (entry.billing === 'api_key' && !pay.key)) delete entry.billing;
}

function applyModel(entry, modelId) {
  const m = ((providerById(toolOf(entry)) || {}).models || []).find(x => x.id === modelId);
  entry.model = modelId;
  if (m) {
    entry.driver = m.driver || entry.driver;
    entry.command = Array.isArray(m.command) ? m.command.slice() : [];
  }
}

// What a role with no backups of its own falls back to: the shared `[failover] chain`, mapped to
// tools the way `ModelsConfig::fallback_chain` does, after the role's own model.
function sharedBackups(t) {
  const d = routingDraft;
  const named = [t, ...(t.fallbacks || []), d.defaults, ...Object.values(d.roles)];
  const chain = [];
  for (const model of d.failover.chain) {
    const entry = cloneTarget(named.find(x => x.model === model) || chain[chain.length - 1] || t);
    entry.model = model;
    delete entry.fallbacks;
    if (t.reasoning_effort) entry.reasoning_effort = t.reasoning_effort; else delete entry.reasoning_effort;
    if (t.billing) entry.billing = t.billing; else delete entry.billing;
    chain.push(entry);
  }
  const at = d.failover.chain.indexOf(t.model);
  return at < 0 ? [] : chain.slice(at + 1);
}

function targetChip(t) {
  const tool = toolOf(t);
  return `<span class="rt-chip">${esc(modelLabel(tool, t.model))} · ${esc(toolName(tool))}</span>`;
}

function targetFieldsHtml(roleKey, fi, t, withEffort) {
  const tool = toolOf(t);
  const at = f => `class="input rt-select" data-rk="${esc(roleKey)}" data-fi="${fi}" data-f="${f}"`;
  const providers = (providerCatalog && providerCatalog.providers) || [];
  let toolOpts = providers.map(p => {
    const sel = p.id === tool;
    const noModels = !(p.models || []).length;
    const note = !p.installed ? ' (not installed)' : noModels ? ' (no models found)' : isSpawnPreflightFailure(p) ? ' (spawn preflight failed)' : !p.ready ? ' (needs sign-in)' : '';
    return `<option value="${esc(p.id)}"${sel ? ' selected' : ''}${(!p.installed || noModels) && !sel ? ' disabled' : ''}>${esc(toolName(p.id) + note)}</option>`;
  }).join('');
  if (!providers.some(p => p.id === tool)) toolOpts = `<option value="${esc(tool)}" selected>${esc(toolName(tool))}</option>` + toolOpts;
  const payOpts = payOptions(t).map(([v, l]) => `<option value="${v}"${(t.billing || '') === v ? ' selected' : ''}>${esc(l)}</option>`).join('');
  const label = (n, text) => `<span class="field-label">${n ? `<span class="rt-step">${n}</span>` : ''}${text}</span>`;
  let html = `<label>${label(1, 'Tool')}<select ${at('tool')}>${toolOpts}</select></label>
    <label>${label(2, 'Model')}<select ${at('model')}>${modelOptionsHtml(menuModels(tool, t.model), t.model)}</select></label>
    <label>${label(3, 'Paid by')}<select ${at('billing')}>${payOpts}</select></label>`;
  if (withEffort) {
    const auto = roleKey === 'defaults' ? 'depends on role' : (REASONING_EFFORT_DEFAULTS[roleKey] || 'high');
    const cur = t.reasoning_effort || '';
    const effOpts = [['', `Auto (${auto})`], ['low', 'Low'], ['medium', 'Medium'], ['high', 'High'], ['xhigh', 'Extra high']]
      .map(([v, l]) => `<option value="${v}"${v === cur ? ' selected' : ''}>${esc(l)}</option>`).join('');
    html += `<label>${label(0, 'Effort')}<select ${at('effort')}>${effOpts}</select></label>`;
  }
  return html;
}

function smokeResultHtml(roleKey) {
  const res = smokeResults[roleKey];
  if (!res) return '';
  if (res.loading) return '<span class="rt-res">testing…</span>';
  if (res.ok) return `<span class="rt-res ok">✓ answered in ${esc((res.latency_ms / 1000).toFixed(1))} s</span>`;
  const err = String(res.error || 'unknown error');
  return `<span class="rt-res bad">✗ ${esc(err)}</span>`;
}

function fallbacksHtml(roleKey, t) {
  const own = t.fallbacks || [];
  const head = 'If this role hits a limit or its tool is down, it tries these in order:';
  if (!own.length) {
    const shared = sharedBackups(t);
    const chips = shared.length
      ? shared.map(targetChip).join('<span class="rt-muted">→</span>')
      : '<span class="rt-muted">None — the role waits.</span>';
    return `<div class="rt-fb">
      <div>${head} <span class="rt-muted">(the shared list)</span></div>
      <div class="rt-chain">${chips}</div>
      <div><button type="button" class="btn sm" data-fb-own="${esc(roleKey)}">Choose this role's own backups</button></div>
    </div>`;
  }
  const rows = own.map((f, i) => `<div class="rt-fb-row">
      <span class="rt-step">${i + 1}</span>
      <div class="rt-grid fb">${targetFieldsHtml(roleKey, i, f, false)}</div>
      <span class="rt-btns">
        <button type="button" class="btn sm ghost" data-fb-move="-1" data-rk="${esc(roleKey)}" data-fi="${i}" ${i === 0 ? 'disabled' : ''} aria-label="Move up">↑</button>
        <button type="button" class="btn sm ghost" data-fb-move="1" data-rk="${esc(roleKey)}" data-fi="${i}" ${i === own.length - 1 ? 'disabled' : ''} aria-label="Move down">↓</button>
        <button type="button" class="btn sm ghost" data-fb-remove data-rk="${esc(roleKey)}" data-fi="${i}" aria-label="Remove">Remove</button>
      </span>
    </div>`).join('');
  return `<div class="rt-fb">
    <div>${head}</div>
    ${rows}
    <div class="rt-btns"><button type="button" class="btn sm" data-fb-add="${esc(roleKey)}">+ Add a backup</button>
      <span class="rt-muted">Remove them all to use the shared list again.</span></div>
  </div>`;
}

function roleRowHtml(roleKey) {
  const t = getDraftRoleTarget(roleKey);
  const tool = toolOf(t);
  const payer = payerOf(t);
  const enforced = (TOOL_PAY[tool] || {}).enforced;
  const billedPill = payer.kind === 'key' ? '<span class="pill warn">billed per use</span>'
    : payer.kind === 'sub' ? '<span class="pill ok">subscription</span>' : '<span class="pill mut">tool decides</span>';
  const payNote = enforced || !t.billing ? '' : ` <span class="rt-muted">(${esc(toolName(tool))} picks how to pay on its own; this is a note for you)</span>`;
  const fbCount = (t.fallbacks || []).length;
  return `<div class="rt-role${roleKey === 'defaults' ? ' default' : ''}">
    <div class="rt-role-top">
      <div><div class="rt-role-name">${esc(roleTitle(roleKey))}</div><div class="rt-role-desc">${esc(roleDescription(roleKey))}</div></div>
      <span class="rt-btns">${billedPill}${roleKey === 'defaults' ? '' : `<button type="button" class="btn sm ghost" data-remove-role="${esc(roleKey)}" title="Back to following Default">Remove</button>`}</span>
    </div>
    <div class="rt-grid">${targetFieldsHtml(roleKey, -1, t, true)}</div>
    <div class="rt-sum">
      <span>Runs <b>${esc(modelLabel(tool, t.model))}</b> in ${esc(toolName(tool))}, paid ${payer.kind === 'auto' ? '' : 'by '}<b>${esc(payer.label)}</b>${t.billing ? '' : ' (automatic)'}${payNote}</span>
      <span class="rt-btns">
        <button type="button" class="btn sm" data-fb-toggle="${esc(roleKey)}" aria-expanded="${openFallbacks.has(roleKey)}">If it can’t run…${fbCount ? ` (${fbCount})` : ''}</button>
        <button type="button" class="btn sm" data-test-role="${esc(roleKey)}">Test</button>
        ${smokeResultHtml(roleKey)}
      </span>
    </div>
    ${openFallbacks.has(roleKey) ? fallbacksHtml(roleKey, t) : ''}
  </div>`;
}

// Shown on Roles, Accounts and Tools until the tools and the saved settings have both loaded.
function routingNotReadyHtml(what) {
  if (!routingDraft && modelsSettingsError) {
    return `<div class="setup-callout"><strong>Could not load your model settings.</strong> Nothing can be changed or saved here until they load. The Hub said: <span class="rt-mono">${esc(modelsSettingsError)}</span></div>`;
  }
  return `<div class="empty-state"><p>${providerCatalog ? 'Loading your saved settings…' : what}</p></div>`;
}

function renderRolesTab() {
  const pane = $('spane-roles');
  if (!providerCatalog || !ensureRoutingDraft()) {
    pane.innerHTML = routingNotReadyHtml('Checking your tools…');
    return;
  }
  const unset = ROUTING_ROLE_KEYS.filter(k => !routingDraft.roles[k]);
  const groups = {};
  for (const k of unset) {
    const f = ROLE_FOLLOWS[k] && routingDraft.roles[ROLE_FOLLOWS[k]] ? ROLE_FOLLOWS[k] : 'defaults';
    (groups[f] = groups[f] || []).push(roleTitle(k));
  }
  const following = Object.entries(groups)
    .map(([f, names]) => `Following ${f === 'defaults' ? 'Default' : roleTitle(f)}: ${names.join(', ')}`).join(' · ');
  const repoNote = modelsSettings && modelsSettings.source === 'repo'
    ? '<div class="setup-callout">The project open now has its own model settings file, so it keeps using that. These settings apply to your other projects.</div>'
    : '';
  const addMenu = addRoleMenuOpen && unset.length
    ? `<div class="rt-add-menu">${unset.map(k => `<button type="button" class="rt-add-opt" data-add-role="${esc(k)}"><span>${esc(roleTitle(k))}</span><span>${esc(roleDescription(k))}</span></button>`).join('')}</div>`
    : '';
  const preflightBanner = spawnPreflightBannerHtml(providerCatalog.providers);
  pane.innerHTML = `
    <p class="rt-hint">Each role: pick the <b>tool</b> that runs it, then the <b>model</b>, then <b>who pays</b>. Roles not listed here follow the Default row.</p>
    ${preflightBanner}
    ${repoNote}
    ${['defaults', ...setRoleKeys()].map(roleRowHtml).join('')}
    <div>
      <button type="button" class="btn sm" data-add-role-toggle ${unset.length ? '' : 'disabled'} aria-expanded="${addRoleMenuOpen}">+ Add a role</button>
      ${addMenu}
      ${following ? `<div class="rt-muted rt-following">${esc(following)}</div>` : ''}
    </div>`;
}
