// =========================================================
// SETTINGS: ACCOUNTS AND TOOLS TABS
// =========================================================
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
  const text = String(p.detail || '').split(' · ').filter(part => !/(^ready via |\bvia (?:\/|[a-zA-Z]:[\\/]))/.test(part)).join(' · ');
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
  const preflightBanner = spawnPreflightBannerHtml(providers);
  const cards = providers.map(p => {
    const preflightFailed = isSpawnPreflightFailure(p);
    const state = p.ready ? 'Ready' : preflightFailed ? 'Spawn preflight failed' : p.installed ? 'Needs sign-in' : 'Not installed';
    const detail = preflightFailed ? '' : plainToolDetail(p);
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
    let preflightWarning = '';
    if (preflightFailed) {
      const info = parseSpawnPreflightDetail(p.detail);
      preflightWarning = `<div class="provider-login-box bad rt-full" role="alert">
        <div><strong>Spawn preflight failed</strong>${info.path ? ` · <span class="rt-mono">${esc(info.path)}</span>` : ''}</div>
        ${info.error ? `<div style="margin-top:4px">${esc(info.error)}</div>` : ''}
        ${info.fix ? `<div style="margin-top:4px">Suggested fix: ${esc(info.fix)}</div>` : ''}
      </div>`;
    }
    const hint = !p.ready && !preflightFailed && PROVIDER_HINTS[p.id]
      ? `<div class="provider-hint rt-full">To set it up, run in a terminal: ${esc(PROVIDER_HINTS[p.id])}</div>`
      : '';
    return `<div class="rt-card">
      <div><div class="rt-card-title"><span class="dot ${p.ready ? 'ok' : preflightFailed ? 'bad' : p.installed ? 'warn' : ''}"></span>${esc(toolName(p.id))}</div>
        <div class="rt-card-sub">${esc([state, detail].filter(Boolean).join(' · '))}${p.installed ? ` · <span id="rt-count-${esc(p.id)}">${esc(modelCountText(p.id))}</span>` : ''}</div></div>
      <span class="rt-btns">
        ${p.installed && n > 1 ? `<button type="button" class="btn sm" data-pick-models="${esc(p.id)}" aria-expanded="${pickerOpen}">Choose models</button>` : ''}
        ${signInButtonHtml(p, p.ready)}
      </span>
      ${preflightWarning}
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
    ${preflightBanner}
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
