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

function renderApiKeysSection() {
  const entries = Array.isArray(secretSummaries)
    ? secretSummaries
    : STANDARD_SECRET_KEYS.map(key => ({ key, configured: false, masked_hint: null, updated_at_utc: null }));
  const configuredCount = entries.filter(s => s.configured).length;

  const rows = entries.map(s => {
    const busy = secretBusyKeys.has(s.key);
    const label = SECRET_KEY_LABELS[s.key] || 'Custom provider environment variable';
    const badge = s.configured
      ? `<span class="pill ok" data-secret-badge="${esc(s.key)}">${esc(s.masked_hint || '****')}</span>`
      : `<span class="pill mut" data-secret-badge="${esc(s.key)}">not set</span>`;
    const removeBtn = s.configured
      ? `<button type="button" class="btn sm danger" data-secret-delete="${esc(s.key)}" ${busy ? 'disabled' : ''}>Remove</button>`
      : '';
    return `<div class="secret-row" data-secret-row="${esc(s.key)}">
      <div class="secret-row-top">
        <div class="secret-row-title">
          <span class="secret-key-name">${esc(s.key)}</span>
          <span class="secret-key-sub">${esc(label)}</span>
        </div>
        ${badge}
      </div>
      <div class="secret-row-controls">
        <input type="password" class="input mono" autocomplete="off" spellcheck="false" placeholder="${s.configured ? 'Paste new value to rotate key…' : 'Paste API key…'}" data-secret-input="${esc(s.key)}" ${busy ? 'disabled' : ''}>
        <button type="button" class="btn sm primary" data-secret-save="${esc(s.key)}" ${busy ? 'disabled' : ''}>${busy ? 'Saving…' : 'Save'}</button>
        ${removeBtn}
      </div>
    </div>`;
  }).join('');

  return `<div class="section-card" id="api-keys-section" data-section="api-keys">
    <div class="section-head">
      <div>
        <div class="section-title">API Keys</div>
        <div class="role-sub">Stored exclusively in <code>~/.swarm-runner/secrets.json</code> (<code>0600</code>) — never written into git repos or shown in plaintext.</div>
      </div>
      <span class="pill ${configuredCount > 0 ? 'ok' : 'mut'}">${configuredCount} configured</span>
    </div>
    <div class="secrets-list">${rows}</div>
    <div class="custom-secret-row">
      <div class="field-label">Add Custom API Key (optional)</div>
      <div class="secret-row-controls">
        <input type="text" class="input mono" id="custom-secret-key" autocomplete="off" spellcheck="false" placeholder="CUSTOM_PROVIDER_API_KEY" style="max-width:240px">
        <input type="password" class="input mono" id="custom-secret-val" autocomplete="off" spellcheck="false" placeholder="Paste secret value…">
        <button type="button" class="btn sm" id="custom-secret-save">Add Key</button>
      </div>
    </div>
  </div>`;
}

function renderProvidersTab() {
  const pane = $('spane-providers');
  if (!providerCatalog) {
    pane.innerHTML = '<div class="empty-state"><p>Probing installed agent harnesses…</p></div>';
    return;
  }
  const providers = providerCatalog.providers || [];
  const readyCount = providers.filter(p => p.ready).length;
  const callout = !providerCatalog.any_ready
    ? `<div class="setup-callout">
         <strong>No ready agent harness detected yet.</strong>
         Sign in with 1 click on an installed harness or save an API key below, then click <strong>Refresh Probes</strong>.
       </div>`
    : '';

  const cards = providers.map(p => {
    const statusPill = p.ready
      ? '<span class="pill ok">ready</span>'
      : p.installed
        ? '<span class="pill warn">auth needed</span>'
        : '<span class="pill mut">not installed</span>';
    const cardCls = p.ready ? 'ready' : p.installed ? 'auth-needed' : '';
    const hint = !p.ready && PROVIDER_HINTS[p.id]
      ? `<div class="provider-hint">${esc(PROVIDER_HINTS[p.id])}</div>`
      : '';
    const loginState = providerLoginStates[p.id];
    const loginBtnHtml = OAUTH_LOGIN_PROVIDERS.has(p.id)
      ? `<div class="provider-actions">
           <button type="button" class="btn sm ${p.ready ? '' : 'primary'}" data-provider-login="${esc(p.id)}" ${loginState && loginState.loading ? 'disabled' : ''}>${loginState && loginState.loading ? 'Signing in…' : (p.ready ? 'Sign In Again' : 'Sign In')}</button>
         </div>`
      : '';
    const loginBoxHtml = renderProviderLoginBox(p.id);
    const accounts = Array.isArray(p.accounts) ? p.accounts : [];
    const accountsHtml = accounts.length
      ? `<div class="usage-list">${accounts.map(acc => {
          const hasPct = typeof acc.used_percent === 'number' && Number.isFinite(acc.used_percent);
          const pct = hasPct ? Math.max(0, Math.min(100, acc.used_percent)) : 0;
          const fillCls = pct >= 90 ? 'bad' : pct >= 70 ? 'warn' : '';
          const pctLabel = hasPct ? `${Math.round(pct)}%` : (acc.status || 'active');
          const resetHtml = acc.reset_at ? `<span style="color:var(--mut)">resets ${esc(acc.reset_at)}</span>` : '';
          return `<div class="usage-item">
            <div class="usage-meta">
              <span>${esc(acc.label || acc.provider || 'account')}</span>
              <span style="font-family:var(--mono)">${esc(pctLabel)} ${resetHtml}</span>
            </div>
            <div class="usage-bar"><div class="usage-fill ${fillCls}" style="width:${pct}%"></div></div>
          </div>`;
        }).join('')}</div>`
      : '';
    return `<div class="provider-card ${cardCls}">
      <div class="provider-head">
        <div>
          <div class="provider-name">${esc(p.label)}</div>
          <div style="display:flex;gap:6px;margin-top:4px;flex-wrap:wrap">
            <span class="pill mut">${esc(p.id)}</span>
            <span class="pill acc">driver: ${esc(p.driver)}</span>
            <span class="pill mut">${(p.models || []).length} models</span>
          </div>
        </div>
        ${statusPill}
      </div>
      <div class="provider-detail">${esc(p.detail || '')}</div>
      ${loginBtnHtml}
      ${loginBoxHtml}
      ${hint}
      ${accountsHtml}
    </div>`;
  }).join('');

  pane.innerHTML = `
    <div class="settings-toolbar">
      <span style="font-size:12.5px;color:var(--fg-soft)"><strong>${readyCount}</strong> of <strong>${providers.length}</strong> universal harnesses ready</span>
      <button type="button" class="btn sm" id="refresh-providers-btn">Refresh Probes</button>
    </div>
    ${callout}
    <div class="provider-grid">${cards}</div>
    ${renderApiKeysSection()}
  `;
}

function renderRolePickerOptions(roleKey) {
  const target = getDraftRoleTarget(roleKey);
  const query = (roleSearch[roleKey] || '').trim().toLowerCase();
  const discovered = allDiscoveredModels().filter(m => {
    if (!query) return true;
    return (
      m.id.toLowerCase().includes(query) ||
      m.label.toLowerCase().includes(query) ||
      m.provider.toLowerCase().includes(query) ||
      m.driver.toLowerCase().includes(query) ||
      m.providerLabel.toLowerCase().includes(query)
    );
  });
  if (!discovered.length) {
    return '<div style="padding:10px;text-align:center;font-size:11.5px;color:var(--mut)">No discovered models match — enter a custom driver &amp; model below.</div>';
  }
  const shown = 60;
  const more = discovered.length > shown
    ? `<div style="padding:8px 10px;font-size:11.5px;color:var(--mut)">Showing ${shown} of ${discovered.length}. Type a name, provider or driver (for example "pi" or "deepseek") to find the rest.</div>`
    : '';
  return discovered.slice(0, shown).map(m => {
    const isSel = target.model === m.id && target.driver === m.driver && (target.provider === m.provider || !target.provider);
    const ctx = m.context_window ? `${Math.round(m.context_window / 1000)}k` : '';
    const cmdJson = JSON.stringify(m.command || []);
    return `<button type="button" class="picker-opt ${isSel ? 'selected' : ''}"
      data-pick-role="${esc(roleKey)}"
      data-pick-driver="${esc(m.driver)}"
      data-pick-provider="${esc(m.provider)}"
      data-pick-model="${esc(m.id)}"
      data-pick-command="${esc(cmdJson)}">
      <span class="picker-opt-main">
        <span class="dot ${m.providerReady ? 'ok' : m.providerInstalled ? 'warn' : ''}"></span>
        <span>${esc(m.label)}</span>
        <span class="picker-opt-id">${esc(m.id)}</span>
      </span>
      <span style="display:flex;align-items:center;gap:5px">
        ${ctx ? `<span class="pill mut">${esc(ctx)}</span>` : ''}
        <span class="pill ${m.providerReady ? 'acc' : 'mut'}">${esc(m.provider)}/${esc(m.driver)}</span>
      </span>
    </button>`;
  }).join('') + more;
}

function renderSmokeBadge(roleKey) {
  const res = smokeResults[roleKey];
  if (!res) return '';
  if (res.loading) {
    return '<div class="smoke-result"><span>Testing read-only smoke turn…</span><span class="pill acc">running</span></div>';
  }
  if (res.ok) {
    const snippet = res.output ? ` · ${res.output.slice(0, 120)}` : '';
    return `<div class="smoke-result ok"><span>✓ OK · ${esc(res.latency_ms)} ms${esc(snippet)}</span><span class="pill ok">passed</span></div>`;
  }
  return `<div class="smoke-result bad"><span>✗ Failed · ${esc(res.latency_ms)} ms · ${esc(res.error || 'unknown error')}</span><span class="pill bad">error</span></div>`;
}

function renderRoutingTab() {
  const pane = $('spane-routing');
  if (!routingDraft) {
    initRoutingDraft((modelsSettings && (modelsSettings.global_config || modelsSettings.effective_config)) || (providerCatalog && providerCatalog.recommended_config));
  }
  const sourceLabel = modelsSettings ? modelsSettings.source : 'auto';
  const hasGlobal = modelsSettings ? !!modelsSettings.has_global_override : false;
  const globalPath = modelsSettings ? modelsSettings.global_path : '~/.swarm-runner/models.toml';

  const roleCards = ROUTING_ROLES.map(r => {
    const target = getDraftRoleTarget(r.key);
    const cmdStr = (target.command || []).join(' ');
    const curEffort = target.reasoning_effort || '';
    const smartDefault = REASONING_EFFORT_DEFAULTS[r.key] || 'high';
    const effortOptions = [
      { value: '', label: `Auto (${smartDefault})` },
      { value: 'low', label: 'low' },
      { value: 'medium', label: 'medium' },
      { value: 'high', label: 'high' },
      { value: 'xhigh', label: 'xhigh' }
    ].map(o => `<option value="${esc(o.value)}"${o.value === curEffort ? ' selected' : ''}>${esc(o.label)}</option>`).join('');
    return `<div class="role-card" data-role-card="${esc(r.key)}">
      <div class="role-head">
        <div>
          <div class="section-title">${esc(r.title)}</div>
          <div class="role-sub">${esc(r.subtitle)}</div>
        </div>
        <button type="button" class="btn sm" data-test-role="${esc(r.key)}">Test Model</button>
      </div>
      <input type="search" class="input" placeholder="Search discovered models for ${esc(r.title)}…" value="${esc(roleSearch[r.key] || '')}" data-role-search="${esc(r.key)}">
      <div class="picker-list" id="picker-list-${esc(r.key)}">${renderRolePickerOptions(r.key)}</div>
      <div class="role-fields">
        <div>
          <div class="field-label">Driver</div>
          <input class="input mono" value="${esc(target.driver)}" placeholder="acp | claude | codex | pi" data-role-field="driver" data-role-key="${esc(r.key)}">
        </div>
        <div>
          <div class="field-label">Provider</div>
          <input class="input mono" value="${esc(target.provider)}" placeholder="omp | claude | codex" data-role-field="provider" data-role-key="${esc(r.key)}">
        </div>
        <div>
          <div class="field-label">Model</div>
          <input class="input mono" value="${esc(target.model)}" placeholder="model id" data-role-field="model" data-role-key="${esc(r.key)}">
        </div>
        <div>
          <div class="field-label">Reasoning Effort</div>
          <select class="input mono" data-role-field="reasoning_effort" data-role-key="${esc(r.key)}">${effortOptions}</select>
        </div>
        <div>
          <div class="field-label">Command (optional)</div>
          <input class="input mono" value="${esc(cmdStr)}" placeholder="auto-discover or e.g. omp acp" data-role-field="command" data-role-key="${esc(r.key)}">
        </div>
      </div>
      <div id="smoke-slot-${esc(r.key)}">${renderSmokeBadge(r.key)}</div>
    </div>`;
  }).join('');

  const failoverStr = (routingDraft && routingDraft.failover && Array.isArray(routingDraft.failover.chain))
    ? routingDraft.failover.chain.join(', ')
    : '';

  pane.innerHTML = `
    <div class="settings-toolbar">
      <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap">
        <span class="pill ${sourceLabel === 'repo' ? 'warn' : sourceLabel === 'global' ? 'ok' : 'acc'}">effective: ${esc(sourceLabel)}</span>
        <span class="pill mut">${hasGlobal ? 'global override active' : 'no global models.toml yet'}</span>
        <span style="font-family:var(--mono);font-size:11px;color:var(--mut)">${esc(globalPath)}</span>
      </div>
      <button type="button" class="btn sm" id="routing-apply-smart">Apply Smart Defaults</button>
    </div>
    ${roleCards}
    <div class="role-card">
      <div class="field-label">Failover Chain (comma-separated model IDs)</div>
      <input class="input mono" id="failover-chain-input" value="${esc(failoverStr)}" placeholder="sonnet, opus, gpt-5.4">
    </div>
  `;
}

