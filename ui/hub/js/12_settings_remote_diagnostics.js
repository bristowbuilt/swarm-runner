function renderRemoteTab() {
  const pane = $('spane-remote');
  if (!pane) return;
  if (!remoteSettings) {
    pane.innerHTML = '<div class="empty-state"><p>Loading remote access settings…</p></div>';
    return;
  }
  const rs = remoteSettings;
  const enabled = Boolean(rs.enabled);
  const modeLabel = enabled ? 'remote enabled' : 'localhost only';
  const modeCls = enabled ? 'ok' : 'mut';
  const toggleLabel = remoteBusy
    ? 'Updating…'
    : enabled
      ? 'Switch to Localhost Only'
      : 'Enable Remote Auth';
  const grant = latestPairingGrant;
  const grantHtml = grant
    ? `<div class="remote-pair-box" id="remote-pair-box">
        <div class="section-head">
          <strong style="font-size:13px">One-Time Phone Pairing Link</strong>
          <span class="pill ok">single-use · ${esc(grant.ttl_secs || 600)}s TTL</span>
        </div>
        <div>
          <div class="field-label">Pairing URL (open on your phone)</div>
          <div class="remote-copy-row">
            <input class="input mono" id="remote-pair-url" readonly value="${esc(grant.url || '')}">
            <button type="button" class="btn sm" data-copy-text="${esc(grant.url || '')}">Copy URL</button>
          </div>
        </div>
        <div>
          <div class="field-label">Raw One-Time Token</div>
          <div class="remote-copy-row">
            <input class="input mono" id="remote-pair-token" readonly value="${esc(grant.token || '')}">
            <button type="button" class="btn sm" data-copy-text="${esc(grant.token || '')}">Copy Token</button>
          </div>
        </div>
      </div>`
    : '';

  pane.innerHTML = `
    <div class="remote-card" data-card="remote-access">
      <div class="remote-head">
        <div class="remote-title-wrap">
          <span class="remote-icon" aria-hidden="true">
            <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="2" width="14" height="20" rx="2" ry="2"></rect><line x1="12" y1="18" x2="12.01" y2="18"></line></svg>
          </span>
          <div>
            <div class="section-title">Remote Access (Phone / LAN / Tailscale)</div>
            <div style="font-size:12px;color:var(--mut)">Fail-closed HMAC-SHA256 session cookies · localhost bypasses automatically</div>
          </div>
        </div>
        <span class="pill ${modeCls}" id="remote-mode-pill">${esc(modeLabel)}</span>
      </div>
      <div class="diag-kv-grid">
        <div class="diag-kv"><span class="field-label">Configured Bind</span><span class="diag-kv-val">${esc(rs.bind_addr || '127.0.0.1')}:${esc(rs.port || 7742)}</span></div>
        <div class="diag-kv"><span class="field-label">Suggested LAN / Tailscale Host</span><span class="diag-kv-val">${esc(rs.suggested_host || '127.0.0.1')}</span></div>
        <div class="diag-kv"><span class="field-label">Active Pairing Tokens</span><span class="diag-kv-val">${esc(rs.active_pairing_tokens || 0)} unused</span></div>
        <div class="diag-kv"><span class="field-label">Config File (0600)</span><span class="diag-kv-val">${esc(rs.config_path || '~/.swarm-runner/remote.json')}</span></div>
      </div>
      <div class="card-actions">
        <button type="button" class="btn primary" id="generate-pair-link-btn" ${remoteBusy ? 'disabled' : ''}>Generate Pairing Link</button>
        <button type="button" class="btn" id="toggle-remote-enabled-btn" ${remoteBusy ? 'disabled' : ''}>${esc(toggleLabel)}</button>
        <button type="button" class="btn sm ghost" id="refresh-remote-btn" ${remoteBusy ? 'disabled' : ''}>Refresh</button>
      </div>
      ${grantHtml}
      <div class="provider-hint">
        CLI: swarm-runner ui --remote --port ${esc(rs.port || 7742)} · swarm-runner service install --remote · swarm-runner pair
      </div>
      <div style="font-size:11.5px;color:var(--warn)">
        Security: bind your LAN or Tailscale IP directly (<code>--remote</code> or <code>--bind &lt;ip&gt;</code>) — do not front the hub with a localhost reverse proxy (e.g. <code>tailscale serve</code>, Caddy, ngrok), which appears as loopback and bypasses pairing auth.
      </div>
    </div>
  `;
}

async function loadRemoteSettings() {
  const r = await apiFetch('/api/settings/remote');
  if (!r || !r.ok) return;
  remoteSettings = await r.json();
  if ($('settings-modal').classList.contains('open') && settingsTab === 'remote') {
    renderRemoteTab();
  }
}

async function updateRemoteAccess(payload, successMsg) {
  remoteBusy = true;
  renderRemoteTab();
  try {
    const r = await apiFetch('/api/settings/remote', {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(payload)
    });
    if (!r) return;
    if (r.ok) {
      const data = await r.json();
      if (data && data.settings) remoteSettings = data.settings;
      if (data && data.pairing) latestPairingGrant = data.pairing;
      toast(successMsg);
    } else {
      toast((await r.text()).trim() || `Remote update failed (HTTP ${r.status})`, 'err');
    }
  } finally {
    remoteBusy = false;
    renderRemoteTab();
  }
}

function renderDiagnosticsTab() {
  const pane = $('spane-diagnostics');
  if (!diagnosticsReport) {
    pane.innerHTML = '<div class="empty-state"><p>Loading diagnostics…</p></div>';
    return;
  }
  const d = diagnosticsReport;
  const ps = d.providers_summary || { total: 0, installed: 0, ready: 0 };
  const dm = d.daemon || { label: '', installed: false, running: false, pid: null, plist_path: '' };
  const su = d.self_update || {
    running_sha: 'unknown',
    source_head_sha: null,
    source_dir: null,
    rebuild_available: false,
    update_in_progress: false,
    active_swarms: 0,
    desktop_app_installed: false
  };
  const daemonState = dm.running
    ? `Running${dm.pid ? ` (PID ${dm.pid})` : ''}`
    : dm.installed
      ? 'Stopped'
      : 'Not installed';
  const toolRows = (d.tools || []).map(t => `
    <div class="check-row">
      <div>
        <strong style="font-family:var(--mono)">${esc(t.tool)}</strong>
        <span style="color:var(--mut);margin-left:8px;font-size:12px">${esc(t.required_for || '')}</span>
      </div>
      <span class="pill ${t.available ? 'ok' : 'bad'}">${t.available ? 'available' : 'missing'}</span>
    </div>`).join('');

  const u = updateCheck;
  const currentVerLabel = u && u.current_version ? formatVersionTag(u.current_version) : '—';
  const updateBadgeHtml = u && u.update_available && u.latest_version
    ? renderUpdatePillHtml(u)
    : u && u.status === 'up_to_date'
      ? '<span class="pill ok">Up to date</span>'
      : u && u.status === 'offline'
        ? '<span class="pill mut">Offline</span>'
        : '<span class="pill mut">Not checked</span>';

  const updateBusy = Boolean(su.update_in_progress || selfUpdateState.running || selfUpdateState.restarting);
  const activeSwarms = Number(su.active_swarms || 0);
  const updateDisabledReason = updateBusy
    ? 'Update or restart is already in progress'
    : activeSwarms > 0
      ? `Stop ${activeSwarms} active swarm(s) before updating`
      : !su.source_dir
        ? 'Source checkout not detected (set SWARM_SOURCE_DIR)'
        : '';
  const buildStatusPill = su.rebuild_available
    ? '<span class="pill acc">Local code ahead</span>'
    : su.source_dir
      ? '<span class="pill ok">Up to date with source</span>'
      : '<span class="pill mut">Source not linked</span>';
  const phasePill = selfUpdateState.phase
    ? `<span class="pill ${selfUpdateState.phase === 'error' ? 'bad' : selfUpdateState.phase === 'done' ? 'ok' : 'acc'}" id="self-update-phase">${esc(selfUpdateState.phase)}</span>`
    : '';
  const showLog = selfUpdateState.lines.length > 0 || selfUpdateState.error || updateBusy;
  const logText = selfUpdateState.lines.length
    ? selfUpdateState.lines.join('\n')
    : (selfUpdateState.error || 'Waiting for build output…');

  pane.innerHTML = `
    <div class="settings-toolbar">
      <span style="font-size:12.5px;color:var(--fg-soft)">Environment, embedded packs, provider health &amp; launchd daemon</span>
      <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap">
        <button type="button" class="btn sm" id="check-updates-btn">Check for Updates</button>
        <button type="button" class="btn sm" id="refresh-diagnostics-btn">Refresh Diagnostics</button>
      </div>
    </div>
    <div class="section-card" data-card="app-build-restart">
      <div class="section-head">
        <span class="section-title">App Build &amp; Restart</span>
        <div class="self-update-meta">
          <span class="pill mut" style="font-family:var(--mono)">${esc(currentVerLabel)} · ${esc(su.running_sha || 'unknown')}</span>
          ${su.source_head_sha ? `<span class="pill mut" style="font-family:var(--mono)">HEAD ${esc(su.source_head_sha)}</span>` : ''}
          ${buildStatusPill}
          ${phasePill}
        </div>
      </div>
      <div class="diag-kv-grid">
        <div class="diag-kv"><span class="field-label">Source Checkout</span><span class="diag-kv-val">${esc(su.source_dir || 'Not detected (set SWARM_SOURCE_DIR)')}</span></div>
        <div class="diag-kv"><span class="field-label">Active Swarms / Desktop App</span><span class="diag-kv-val">${esc(activeSwarms)} active · ${su.desktop_app_installed ? 'Swarm Runner.app installed' : 'CLI daemon only'}</span></div>
      </div>
      <div class="self-update-actions">
        <button type="button" class="btn primary sm" id="system-update-restart-btn" ${updateDisabledReason ? `disabled title="${esc(updateDisabledReason)}"` : ''}>${selfUpdateState.running ? 'Updating…' : 'Update &amp; Restart'}</button>
        <button type="button" class="btn sm" id="system-restart-btn" ${updateBusy ? 'disabled title="Restart or update in progress"' : (activeSwarms > 0 ? `title="${esc(`${activeSwarms} active swarm(s) running — will prompt before forcing`)}"` : '')}>${selfUpdateState.restarting ? 'Restarting…' : 'Restart Daemon'}</button>
        ${updateDisabledReason ? `<span style="font-size:11.5px;color:var(--mut)">${esc(updateDisabledReason)}</span>` : ''}
      </div>
      ${showLog ? `<pre class="self-update-log ${selfUpdateState.error ? 'error' : ''}" id="self-update-log">${esc(logText)}</pre>` : ''}
    </div>
    <div class="metrics-row">
      <div class="metric-card">
        <div class="field-label">Providers Ready</div>
        <div class="metric-val">${esc(ps.ready)} / ${esc(ps.total)}</div>
        <div style="font-size:11px;color:var(--mut)">${esc(ps.installed)} installed</div>
      </div>
      <div class="metric-card">
        <div class="field-label">Embedded Packs</div>
        <div class="metric-val" style="color:${d.embedded_packs_ok ? 'var(--ok)' : 'var(--bad)'}">${d.embedded_packs_ok ? 'OK' : 'Missing'}</div>
        <div style="font-size:11px;color:var(--mut)">roles · profiles · rust jig</div>
      </div>
      <div class="metric-card">
        <div class="field-label">Daemon (launchd)</div>
        <div class="metric-val" style="font-size:14px;color:${dm.running ? 'var(--ok)' : 'var(--warn)'}">${esc(daemonState)}</div>
        <div style="font-size:11px;color:var(--mut);font-family:var(--mono)">${esc(dm.label)}</div>
      </div>
    </div>
    <div class="section-card">
      <div class="section-head">
        <span class="section-title">Release &amp; Updates</span>
        <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap" id="diag-update-status">
          <span class="pill mut" style="font-family:var(--mono)">${esc(currentVerLabel)}</span>
          ${updateBadgeHtml}
        </div>
      </div>
      ${renderUpdateDownloadHtml(u, isDesktopApp() ? navigator.platform || navigator.userAgent : '')}
    </div>
    <div class="section-card">
      <div class="section-head">
        <span class="section-title">Paths &amp; Service</span>
        <span class="pill mut">swarm-runner service install</span>
      </div>
      <div class="diag-kv-grid">
        <div class="diag-kv"><span class="field-label">Hub Home</span><span class="diag-kv-val">${esc(d.hub_home)}</span></div>
        <div class="diag-kv"><span class="field-label">Binary Path</span><span class="diag-kv-val">${esc(d.binary_path)}</span></div>
        <div class="diag-kv"><span class="field-label">Launchd Plist</span><span class="diag-kv-val">${esc(dm.plist_path)}</span></div>
        <div class="diag-kv"><span class="field-label">Service CLI</span><span class="diag-kv-val">swarm-runner service install | status | restart</span></div>
      </div>
    </div>
    <div class="section-card">
      <div class="section-head">
        <span class="section-title">Toolchain Checks</span>
        <span class="pill mut">${(d.tools || []).filter(t => t.available).length} / ${(d.tools || []).length} available</span>
      </div>
      <div class="check-list">${toolRows}</div>
    </div>
  `;
  const logEl = $('self-update-log');
  if (logEl) logEl.scrollTop = logEl.scrollHeight;
}

function handleSystemUpdateProgress(ev) {
  const phase = String((ev && ev.phase) || '');
  const line = String((ev && ev.line) || '');
  const done = Boolean(ev && ev.done);
  const err = ev && ev.error ? String(ev.error) : null;

  selfUpdateState.phase = phase || selfUpdateState.phase;
  if (line) {
    selfUpdateState.lines.push(`[${phase || 'update'}] ${line}`);
    if (selfUpdateState.lines.length > 200) selfUpdateState.lines.shift();
  }
  if (err) {
    selfUpdateState.error = err;
    selfUpdateState.running = false;
    selfUpdateState.restarting = false;
    toast(`Update failed: ${err}`, 'err');
  } else if (phase === 'restarting') {
    selfUpdateState.restarting = true;
    startHealthReloadPoll(selfUpdateState.expectedOldSha);
  } else if (done) {
    selfUpdateState.running = false;
    if (phase === 'done') startHealthReloadPoll(selfUpdateState.expectedOldSha);
  }

  if ($('settings-modal').classList.contains('open') && settingsTab === 'diagnostics') {
    const logEl = $('self-update-log');
    const phaseEl = $('self-update-phase');
    if (logEl && !done && !err && phase !== 'restarting') {
      logEl.textContent = selfUpdateState.lines.join('\n');
      logEl.scrollTop = logEl.scrollHeight;
      if (phaseEl && selfUpdateState.phase) phaseEl.textContent = selfUpdateState.phase;
    } else {
      renderDiagnosticsTab();
    }
  }
}

function startHealthReloadPoll(expectedOldSha) {
  if (selfUpdateState.pollTimer) return;
  const startedAt = Date.now();
  let sawOffline = false;
  selfUpdateState.pollTimer = setInterval(async () => {
    try {
      const r = await fetch('/health', { cache: 'no-store' });
      if (r && r.ok) {
        const data = await r.json();
        const shaChanged = Boolean(expectedOldSha && data && data.build_sha && data.build_sha !== expectedOldSha);
        const elapsedMs = Date.now() - startedAt;
        if (sawOffline || shaChanged || elapsedMs >= 2000) {
          clearInterval(selfUpdateState.pollTimer);
          selfUpdateState.pollTimer = null;
          toast('Swarm Runner daemon is back — reloading…');
          setTimeout(() => location.reload(), 300);
        }
      } else {
        sawOffline = true;
      }
    } catch (_) {
      sawOffline = true;
    }
    if (Date.now() - startedAt > 60000 && selfUpdateState.pollTimer) {
      clearInterval(selfUpdateState.pollTimer);
      selfUpdateState.pollTimer = null;
      selfUpdateState.restarting = false;
      selfUpdateState.running = false;
      toast('Timed out waiting for daemon restart — check launchd logs.', 'err');
      if ($('settings-modal').classList.contains('open') && settingsTab === 'diagnostics') {
        renderDiagnosticsTab();
      }
    }
  }, 1000);
}

async function triggerSystemUpdateRestart() {
  const su = diagnosticsReport && diagnosticsReport.self_update;
  selfUpdateState.running = true;
  selfUpdateState.restarting = false;
  selfUpdateState.phase = 'building_cli';
  selfUpdateState.error = null;
  selfUpdateState.lines = ['Starting self-update rebuild…'];
  selfUpdateState.expectedOldSha = (su && su.running_sha) || null;
  renderDiagnosticsTab();

  const r = await apiFetch('/api/system/update-restart', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({})
  });
  if (!r) {
    selfUpdateState.running = false;
    renderDiagnosticsTab();
    return;
  }
  if (r.ok || r.status === 202) {
    const data = await r.json().catch(() => ({}));
    if (data && data.running_sha) selfUpdateState.expectedOldSha = data.running_sha;
    toast('Self-update rebuild started — streaming progress…');
  } else {
    let msg = `Update failed (HTTP ${r.status})`;
    try {
      const body = await r.json();
      if (body && body.error) msg = body.error;
    } catch (_) {
      const raw = (await r.text().catch(() => '')).trim();
      if (raw) msg = raw;
    }
    selfUpdateState.running = false;
    selfUpdateState.phase = 'error';
    selfUpdateState.error = msg;
    selfUpdateState.lines.push(`[error] ${msg}`);
    toast(msg, 'err');
    renderDiagnosticsTab();
  }
}

async function triggerSystemRestart(force = false) {
  const su = diagnosticsReport && diagnosticsReport.self_update;
  selfUpdateState.restarting = true;
  selfUpdateState.phase = 'restarting';
  selfUpdateState.error = null;
  selfUpdateState.expectedOldSha = (su && su.running_sha) || null;
  if (!selfUpdateState.lines.length) selfUpdateState.lines = ['Requesting daemon restart…'];
  renderDiagnosticsTab();

  const r = await apiFetch('/api/system/restart', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ force: Boolean(force) })
  });
  if (!r) {
    selfUpdateState.restarting = false;
    renderDiagnosticsTab();
    return;
  }
  if (r.ok || r.status === 202) {
    toast('Restarting daemon — waiting for health check…');
    startHealthReloadPoll(selfUpdateState.expectedOldSha);
  } else if (r.status === 409 && !force) {
    selfUpdateState.restarting = false;
    selfUpdateState.phase = '';
    let msg = 'Active swarms are running.';
    try {
      const body = await r.json();
      if (body && body.error) msg = body.error;
    } catch (_) {}
    renderDiagnosticsTab();
    if (window.confirm(`${msg}\n\nForce restart the daemon and stop active swarms?`)) {
      await triggerSystemRestart(true);
    }
  } else {
    let msg = `Restart failed (HTTP ${r.status})`;
    try {
      const body = await r.json();
      if (body && body.error) msg = body.error;
    } catch (_) {
      const raw = (await r.text().catch(() => '')).trim();
      if (raw) msg = raw;
    }
    selfUpdateState.restarting = false;
    selfUpdateState.phase = 'error';
    selfUpdateState.error = msg;
    toast(msg, 'err');
    renderDiagnosticsTab();
  }
}

function applySmartDefaults() {
  if (!modelsSettings || !providerCatalog || !providerCatalog.recommended_config) {
    toast('Still loading your settings and tools. Try again in a moment.', 'err');
    return;
  }
  initRoutingDraft(providerCatalog.recommended_config);
  markRoutingDirty();
  smokeResults = {};
  setSettingsTab('roles');
  toast('Recommended setup filled in. Click Save to keep it.');
}

function discardRoutingChanges() {
  routingDirty = false;
  routingDraft = null;
  ensureRoutingDraft();
  updateSettingsFootMeta();
  smokeResults = {};
  renderRoutingTabs();
}

async function runRoleSmokeTest(roleKey) {
  const target = getDraftRoleTarget(roleKey);
  smokeResults[roleKey] = { loading: true };
  renderRoutingTabs();
  const r = await apiFetch('/api/providers/test', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      driver: target.driver,
      provider: target.provider,
      model: target.model,
      command: target.command || [],
      billing: target.billing || null
    })
  });
  if (!r) {
    smokeResults[roleKey] = { ok: false, latency_ms: 0, output: '', error: 'Hub unreachable' };
  } else if (r.ok) {
    smokeResults[roleKey] = await r.json();
  } else {
    const errText = await r.text();
    smokeResults[roleKey] = { ok: false, latency_ms: 0, output: '', error: errText || `HTTP ${r.status}` };
  }
  renderRoutingTabs();
}

async function saveGlobalSettings() {
  if (!modelsSettings || !routingDraft) {
    toast('Your saved settings have not loaded yet, so there is nothing safe to save.', 'err');
    return;
  }
  const roles = {};
  for (const [k, v] of Object.entries(routingDraft.roles)) roles[k] = cloneTarget(v);
  const tools = {};
  for (const [k, v] of Object.entries(routingDraft.tools || {})) {
    if (v && Array.isArray(v.models) && v.models.length) tools[k] = { models: v.models.slice() };
  }
  const payload = {
    defaults: cloneTarget(routingDraft.defaults),
    roles,
    failover: { chain: routingDraft.failover.chain.slice() },
    tools
  };
  const r = await apiFetch('/api/settings/models', {
    method: 'PUT',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(payload)
  });
  if (!r) return;
  if (r.ok) {
    toast('Saved. New runs use these settings.');
    routingDirty = false;
    await loadModelsSettings();
  } else {
    toast(await r.text(), 'err');
  }
}

