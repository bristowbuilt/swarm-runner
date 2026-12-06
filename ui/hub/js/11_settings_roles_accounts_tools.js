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
  return t.command && t.command.length ? String(t.command[0]).split('/').pop() : 'antigravity';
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
    const note = !p.installed ? ' (not installed)' : noModels ? ' (no models found)' : !p.ready ? ' (needs sign-in)' : '';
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
  pane.innerHTML = `
    <p class="rt-hint">Each role: pick the <b>tool</b> that runs it, then the <b>model</b>, then <b>who pays</b>. Roles not listed here follow the Default row.</p>
    ${repoNote}
    ${['defaults', ...setRoleKeys()].map(roleRowHtml).join('')}
    <div>
      <button type="button" class="btn sm" data-add-role-toggle ${unset.length ? '' : 'disabled'} aria-expanded="${addRoleMenuOpen}">+ Add a role</button>
      ${addMenu}
      ${following ? `<div class="rt-muted rt-following">${esc(following)}</div>` : ''}
    </div>`;
}

// The rows of the Roles tab using each payer ('sub:claude', 'key:ANTHROPIC_API_KEY', ...), as
// { main: Set, backup: Set } of row titles. Roles that follow Default count under Default.
function payerUsage() {
  const used = {};
  const add = (t, name, kind) => {
    const id = payerOf(t).id;
    used[id] = used[id] || { main: new Set(), backup: new Set() };
    used[id][kind].add(name);
  };
  for (const k of ['defaults', ...setRoleKeys()]) {
    const t = getDraftRoleTarget(k);
    add(t, roleTitle(k), 'main');
    for (const f of t.fallbacks || []) add(f, roleTitle(k), 'backup');
  }
  return used;
}

function usedByText(used, id) {
  const u = used[id];
  const parts = [];
  if (u && u.main.size) parts.push(`used by ${[...u.main].join(', ')}`);
  if (u && u.backup.size) parts.push(`backup for ${[...u.backup].join(', ')}`);
  return parts.join(' · ') || 'not used by any role yet';
}

function usageBarsHtml(p) {
  const accounts = Array.isArray(p && p.accounts) ? p.accounts : [];
  if (!accounts.length) return '';
  return `<div class="usage-list rt-full">${accounts.map(acc => {
    const hasPct = typeof acc.used_percent === 'number' && Number.isFinite(acc.used_percent);
    const pct = hasPct ? Math.max(0, Math.min(100, acc.used_percent)) : 0;
    const fillCls = pct >= 90 ? 'bad' : pct >= 70 ? 'warn' : '';
    const resetHtml = acc.reset_at ? `<span style="color:var(--mut)">resets ${esc(acc.reset_at)}</span>` : '';
    return `<div class="usage-item">
      <div class="usage-meta"><span>${esc(acc.label || acc.provider || 'account')}</span>
        <span style="font-family:var(--mono)">${esc(hasPct ? `${Math.round(pct)}% used` : (acc.status || 'active'))} ${resetHtml}</span></div>
      <div class="usage-bar"><div class="usage-fill ${fillCls}" style="width:${pct}%"></div></div>
    </div>`;
  }).join('')}</div>`;
}

function signInButtonHtml(p, again) {
  if (!p || !p.installed || !OAUTH_LOGIN_PROVIDERS.has(p.id)) return '';
  const st = providerLoginStates[p.id];
  const busy = st && st.loading;
  return `<button type="button" class="btn sm ${again ? '' : 'primary'}" data-provider-login="${esc(p.id)}" ${busy ? 'disabled' : ''}>${busy ? 'Signing in…' : (again ? 'Sign in again' : 'Sign in')}</button>`;
}

function renderAccountsTab() {
  const pane = $('spane-accounts');
  if (!providerCatalog || !ensureRoutingDraft()) {
    pane.innerHTML = routingNotReadyHtml('Checking your accounts…');
    return;
  }
  const used = payerUsage();
  const subs = Object.keys(TOOL_PAY).filter(id => TOOL_PAY[id].sub).map(id => {
    const p = providerById(id);
    const probed = probedPay(id);
    // Claude Code and Codex can be ready on an API key alone; only their sign-in check counts.
    const signedIn = TOOL_PAY[id].enforced ? !!(probed && probed.sub) : !!(p && p.ready);
    const title = (probed && probed.sub) || TOOL_PAY[id].sub;
    let sub;
    let right;
    if (!p || !p.installed) {
      sub = `Needs ${toolName(id)} installed first`;
      right = '<button type="button" class="btn sm" data-goto-tab="tools">Set up</button>';
    } else if (signedIn) {
      sub = `Signed in through ${toolName(id)} · ${usedByText(used, `sub:${id}`)}`;
      right = '<span class="pill ok">signed in</span>';
    } else {
      sub = `Not signed in · ${usedByText(used, `sub:${id}`)}`;
      right = signInButtonHtml(p, false) || '<span class="pill warn">not signed in</span>';
    }
    return `<div class="rt-card">
      <div><div class="rt-card-title"><span class="dot ${signedIn ? 'ok' : p && p.installed ? 'warn' : ''}"></span>${esc(title)}</div>
        <div class="rt-card-sub">${esc(sub)}</div></div>
      <span class="rt-btns">${right}</span>
      ${renderProviderLoginBox(id) ? `<div class="rt-full">${renderProviderLoginBox(id)}</div>` : ''}
      ${usageBarsHtml(p)}
    </div>`;
  }).join('');

  const entries = Array.isArray(secretSummaries) ? secretSummaries : [];
  const saved = entries.filter(s => s.configured);
  const keyCards = saved.map(s => {
    const busy = secretBusyKeys.has(s.key);
    const works = SECRET_KEY_LABELS[s.key] ? ` · works with ${SECRET_KEY_LABELS[s.key]}` : '';
    return `<div class="rt-card" data-secret-row="${esc(s.key)}">
      <div><div class="rt-card-title"><span class="dot ok"></span>${esc(keyLabel(s.key))}</div>
        <div class="rt-card-sub"><span class="rt-mono">${esc(s.key)}</span>${esc(works)} · ${esc(usedByText(used, `key:${s.key}`))}</div></div>
      <span class="pill mut">${esc(s.masked_hint || 'saved')}</span>
      <div class="secret-row-controls rt-full">
        <input type="password" class="input mono" autocomplete="off" spellcheck="false" placeholder="Paste a new key to replace it…" data-secret-input="${esc(s.key)}" value="${esc(secretDrafts['row:' + s.key] || '')}" ${busy ? 'disabled' : ''}>
        <button type="button" class="btn sm" data-secret-save="${esc(s.key)}" ${busy ? 'disabled' : ''}>${busy ? 'Saving…' : 'Replace'}</button>
        <button type="button" class="btn sm danger" data-secret-delete="${esc(s.key)}" ${busy ? 'disabled' : ''}>Remove</button>
      </div>
    </div>`;
  }).join('');
  // Keys a role is set to use but that are not saved yet: say so where they would be added.
  const missing = Object.keys(used)
    .filter(id => id.startsWith('key:') && id !== 'key:?' && !saved.some(s => `key:${s.key}` === id))
    .map(id => id.slice(4));
  const missingCards = missing.map(key => {
    const busy = secretBusyKeys.has(key);
    return `<div class="rt-card" data-secret-row="${esc(key)}">
      <div><div class="rt-card-title"><span class="dot warn"></span>${esc(keyLabel(key))}</div>
        <div class="rt-card-sub"><span class="rt-mono">${esc(key)}</span> · not saved, but ${esc(usedByText(used, `key:${key}`))}</div></div>
      <span class="pill warn">not saved</span>
      <div class="secret-row-controls rt-full">
        <input type="password" class="input mono" autocomplete="off" spellcheck="false" placeholder="Paste the key…" data-secret-input="${esc(key)}" value="${esc(secretDrafts['row:' + key] || '')}" ${busy ? 'disabled' : ''}>
        <button type="button" class="btn sm primary" data-secret-save="${esc(key)}" ${busy ? 'disabled' : ''}>${busy ? 'Saving…' : 'Save'}</button>
      </div>
    </div>`;
  }).join('');
  const unsavedStandard = STANDARD_SECRET_KEYS.filter(k => !saved.some(s => s.key === k) && !missing.includes(k));
  const which = 'which' in secretDrafts && (secretDrafts.which === '' || unsavedStandard.includes(secretDrafts.which))
    ? secretDrafts.which
    : (unsavedStandard[0] || '');
  const addCard = `<div class="rt-card">
    <div><div class="rt-card-title">Add an API key</div>
      <div class="rt-card-sub">Its models then appear under the tools that can use it.</div></div>
    <div class="secret-row-controls rt-full">
      <select class="input rt-select rt-key-pick" id="add-secret-which">
        ${unsavedStandard.map(k => `<option value="${esc(k)}"${k === which ? ' selected' : ''}>${esc(keyLabel(k))}</option>`).join('')}
        <option value=""${which ? '' : ' selected'}>Another service…</option>
      </select>
      <input type="text" class="input mono" id="custom-secret-key" autocomplete="off" spellcheck="false" placeholder="Its name, e.g. MISTRAL_API_KEY" value="${esc(secretDrafts.customKey || '')}" ${which ? 'hidden' : ''}>
      <input type="password" class="input mono" id="custom-secret-val" autocomplete="off" spellcheck="false" placeholder="Paste the key…" value="${esc(secretDrafts.customVal || '')}">
      <button type="button" class="btn sm primary" id="custom-secret-save">+ Add key</button>
    </div>
  </div>`;

  // Re-rendering replaces the inputs; put the cursor back where it was.
  const f = document.activeElement;
  const refocus = f && pane.contains(f) ? (f.id ? `#${f.id}` : f.dataset.secretInput ? `[data-secret-input="${CSS.escape(f.dataset.secretInput)}"]` : '') : '';
  pane.innerHTML = `
    <p class="rt-hint">Where the money comes from. Subscriptions are signed in through a tool; API keys are kept in Swarm Runner (never in your projects).</p>
    <div class="rt-sec">Subscriptions</div>
    ${subs}
    <div class="rt-sec">API keys</div>
    ${keyCards || (missingCards ? '' : '<p class="rt-muted" style="margin:0">No API keys saved yet.</p>')}
    ${missingCards}
    ${addCard}`;
  const again = refocus && pane.querySelector(refocus);
  if (again) again.focus();
}

// The probe detail without file paths: "ready via /usr/bin/claude · runs on …" -> "Runs on …".
function plainToolDetail(p) {
  if (!p.ready) return p.installed ? p.detail || '' : '';
  const text = String(p.detail || '').split(' · ').filter(part => !/(^ready via |\bvia \/)/.test(part)).join(' · ');
  return text ? text.charAt(0).toUpperCase() + text.slice(1) : '';
}

function filteredToolModels(tool) {
  const q = (modelFilters[tool] || '').trim().toLowerCase();
  const all = (providerById(tool) || {}).models || [];
  return q ? all.filter(m => m.id.toLowerCase().includes(q) || String(m.label || '').toLowerCase().includes(q)) : all;
}

function modelCheckboxesHtml(tool) {
  const chosen = ((routingDraft.tools || {})[tool] || {}).models || [];
  const list = filteredToolModels(tool);
  if (!list.length) return '<span class="rt-muted">No models match.</span>';
  const box = m => `<label><input type="checkbox" data-offer="${esc(tool)}" value="${esc(m.id)}"${chosen.includes(m.id) ? ' checked' : ''}>${esc(vendorOf(m.id) ? m.id.slice(vendorOf(m.id).length + 1) : (m.label || m.id))}</label>`;
  if (!list.some(m => vendorOf(m.id))) return list.map(box).join('');
  const groups = {};
  for (const m of list) (groups[vendorOf(m.id) || 'other'] = groups[vendorOf(m.id) || 'other'] || []).push(m);
  return Object.entries(groups).map(([g, ms]) => `<div class="rt-mgroup">${esc(g)}</div>${ms.map(box).join('')}`).join('');
}

function modelCountText(tool) {
  const all = (providerById(tool) || {}).models || [];
  const chosen = ((routingDraft.tools || {})[tool] || {}).models || [];
  const picked = all.filter(m => chosen.includes(m.id)).length;
  if (!all.length) return 'no models found';
  if (all.length === 1) return '1 model';
  return picked ? `${picked} of ${all.length} models in the role menus` : `all ${all.length} models in the role menus`;
}

function renderToolsTab() {
  const pane = $('spane-tools');
  if (!providerCatalog || !ensureRoutingDraft()) {
    pane.innerHTML = routingNotReadyHtml('Checking your tools…');
    return;
  }
  const providers = providerCatalog.providers || [];
  const cards = providers.map(p => {
    const state = p.ready ? 'Ready' : p.installed ? 'Needs sign-in' : 'Not installed';
    const detail = plainToolDetail(p);
    const n = (p.models || []).length;
    const pickerOpen = openModelPickers.has(p.id);
    const picker = pickerOpen ? `<div class="rt-models">
        <div class="rt-mtools">
          <input type="search" class="input" data-mfilter="${esc(p.id)}" placeholder="Filter models…" value="${esc(modelFilters[p.id] || '')}" aria-label="Filter ${esc(toolName(p.id))} models">
          <button type="button" class="btn sm" data-offer-all="${esc(p.id)}">All</button>
          <button type="button" class="btn sm" data-offer-none="${esc(p.id)}">None</button>
        </div>
        <span class="rt-muted">Ticked models appear in the role menus. With nothing ticked, all of them do. All and None act on the models the filter shows.</span>
        <div class="rt-mlist" id="rt-mlist-${esc(p.id)}">${modelCheckboxesHtml(p.id)}</div>
      </div>` : '';
    const hint = !p.ready && PROVIDER_HINTS[p.id]
      ? `<div class="provider-hint rt-full">To set it up, run in a terminal: ${esc(PROVIDER_HINTS[p.id])}</div>`
      : '';
    return `<div class="rt-card">
      <div><div class="rt-card-title"><span class="dot ${p.ready ? 'ok' : p.installed ? 'warn' : ''}"></span>${esc(toolName(p.id))}</div>
        <div class="rt-card-sub">${esc([state, detail].filter(Boolean).join(' · '))}${p.installed ? ` · <span id="rt-count-${esc(p.id)}">${esc(modelCountText(p.id))}</span>` : ''}</div></div>
      <span class="rt-btns">
        ${p.installed && n > 1 ? `<button type="button" class="btn sm" data-pick-models="${esc(p.id)}" aria-expanded="${pickerOpen}">Choose models</button>` : ''}
        ${signInButtonHtml(p, p.ready)}
      </span>
      ${hint}
      ${renderProviderLoginBox(p.id) ? `<div class="rt-full">${renderProviderLoginBox(p.id)}</div>` : ''}
      ${picker}
    </div>`;
  }).join('');
  pane.innerHTML = `
    <div class="settings-toolbar">
      <p class="rt-hint">The programs that run a role. Sign in here, and use <b>Choose models</b> to decide which of a tool’s models appear in the role menus.</p>
      <button type="button" class="btn sm" id="refresh-providers-btn">Check again</button>
    </div>
    ${providerCatalog.any_ready ? '' : '<div class="setup-callout"><strong>No tool is ready yet.</strong> Sign in to one below, or save an API key on the Accounts tab, then click <strong>Check again</strong>.</div>'}
    ${cards}`;
}

// Renders the open Roles, Accounts or Tools tab. Safe to call any time.
function renderRoutingTabs() {
  if (!$('settings-modal').classList.contains('open')) return;
  if (settingsTab === 'roles') renderRolesTab();
  else if (settingsTab === 'accounts') renderAccountsTab();
  else if (settingsTab === 'tools') renderToolsTab();
}

function renderProviderLoginBox(providerId) {
  const st = providerLoginStates[providerId];
  if (!st) return '';
  if (st.loading) {
    return `<div class="provider-login-box">
      <div style="display:flex;align-items:center;justify-content:space-between;gap:8px">
        <span>${esc(st.instructions || 'Starting sign-in…')}</span>
        <span class="pill acc">signing in</span>
      </div>
    </div>`;
  }
  const boxCls = st.status === 'completed' && st.ready
    ? 'ok'
    : (st.status === 'awaiting_browser' || st.status === 'completed')
      ? 'warn'
      : 'bad';
  const pillCls = boxCls === 'ok' ? 'ok' : boxCls === 'warn' ? 'warn' : 'bad';
  const urlRow = isSafeAuthUrl(st.auth_url)
    ? `<div class="provider-login-url">
         <a class="btn sm primary" href="${esc(st.auth_url)}" target="_blank" rel="noopener noreferrer">Open Sign-In URL ↗</a>
         <button type="button" class="btn sm" data-copy-auth-url="${esc(st.auth_url)}">Copy URL</button>
       </div>`
    : '';
  const outHtml = st.output
    ? `<pre class="provider-login-out">${esc(st.output)}</pre>`
    : '';
  return `<div class="provider-login-box ${boxCls}">
    <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap">
      <span>${esc(st.instructions || '')}</span>
      <span class="pill ${pillCls}">${esc(st.status || 'status')}</span>
    </div>
    ${urlRow}
    ${outHtml}
  </div>`;
}
