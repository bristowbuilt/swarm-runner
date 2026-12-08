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
