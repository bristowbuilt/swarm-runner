$('settings-btn').onclick = () => openSettingsModal('providers');
$('board-settings-btn').onclick = () => openSettingsModal('providers');
$('close-settings').onclick = closeSettingsModal;
$('settings-close-foot').onclick = closeSettingsModal;
$('settings-modal').onclick = e => { if (e.target === $('settings-modal')) closeSettingsModal(); };
$('settings-apply-smart').onclick = applySmartDefaults;
$('settings-save-global').onclick = saveGlobalSettings;
document.querySelectorAll('.settings-tabs [data-stab]').forEach(btn => {
  btn.onclick = () => setSettingsTab(btn.dataset.stab);
});

$('spane-providers').addEventListener('click', async e => {
  if (e.target.closest('#refresh-providers-btn')) {
    await Promise.all([
      loadSecrets(),
      loadProviders({ autoOpenIfNoneReady: false })
    ]);
    toast('Provider probes refreshed');
    return;
  }
  const loginBtn = e.target.closest('[data-provider-login]');
  if (loginBtn) {
    await triggerProviderLogin(loginBtn.dataset.providerLogin);
    return;
  }
  const copyBtn = e.target.closest('[data-copy-auth-url]');
  if (copyBtn) {
    const url = copyBtn.dataset.copyAuthUrl || '';
    if (navigator.clipboard && url) {
      try {
        await navigator.clipboard.writeText(url);
        toast('Copied sign-in URL to clipboard');
      } catch (_) {
        toast('Could not copy URL automatically', 'err');
      }
    }
    return;
  }
  const saveBtn = e.target.closest('[data-secret-save]');
  if (saveBtn) {
    const key = saveBtn.dataset.secretSave;
    const row = saveBtn.closest('[data-secret-row]');
    const input = row && row.querySelector('[data-secret-input]');
    const val = input ? input.value : '';
    const ok = await saveSecretKey(key, val);
    if (ok && input) input.value = '';
    return;
  }
  const delBtn = e.target.closest('[data-secret-delete]');
  if (delBtn) {
    await deleteSecretKey(delBtn.dataset.secretDelete);
    return;
  }
  if (e.target.closest('#custom-secret-save')) {
    const keyInput = $('custom-secret-key');
    const valInput = $('custom-secret-val');
    const key = keyInput ? keyInput.value.trim().toUpperCase() : '';
    const val = valInput ? valInput.value : '';
    const ok = await saveSecretKey(key, val);
    if (ok) {
      if (keyInput) keyInput.value = '';
      if (valInput) valInput.value = '';
    }
  }
});

$('spane-providers').addEventListener('keydown', async e => {
  if (e.key !== 'Enter') return;
  const secretInput = e.target.closest('[data-secret-input]');
  if (secretInput) {
    e.preventDefault();
    const key = secretInput.dataset.secretInput;
    const ok = await saveSecretKey(key, secretInput.value);
    if (ok) secretInput.value = '';
    return;
  }
  if (e.target.id === 'custom-secret-key' || e.target.id === 'custom-secret-val') {
    e.preventDefault();
    const keyInput = $('custom-secret-key');
    const valInput = $('custom-secret-val');
    const key = keyInput ? keyInput.value.trim().toUpperCase() : '';
    const val = valInput ? valInput.value : '';
    const ok = await saveSecretKey(key, val);
    if (ok) {
      if (keyInput) keyInput.value = '';
      if (valInput) valInput.value = '';
    }
  }
});

$('spane-remote').addEventListener('click', async e => {
  if (e.target.closest('#generate-pair-link-btn')) {
    await updateRemoteAccess({ generate_pair_token: true }, 'Generated one-time phone pairing link');
    return;
  }
  if (e.target.closest('#toggle-remote-enabled-btn')) {
    const nextEnabled = !(remoteSettings && remoteSettings.enabled);
    const nextBind = nextEnabled ? '0.0.0.0' : '127.0.0.1';
    await updateRemoteAccess(
      { enabled: nextEnabled, bind_addr: nextBind },
      nextEnabled ? 'Remote access enabled (restart with --remote to bind 0.0.0.0)' : 'Switched to localhost only'
    );
    return;
  }
  if (e.target.closest('#refresh-remote-btn')) {
    await loadRemoteSettings();
    toast('Remote settings refreshed');
    return;
  }
  const copyBtn = e.target.closest('[data-copy-text]');
  if (copyBtn) {
    const text = copyBtn.dataset.copyText || '';
    if (navigator.clipboard && text) {
      try {
        await navigator.clipboard.writeText(text);
        toast('Copied to clipboard');
      } catch (_) {
        toast('Select and copy manually', 'err');
      }
    }
  }
});

$('pair-form').addEventListener('submit', async e => {
  e.preventDefault();
  const input = $('pair-token-input');
  const btn = $('pair-submit-btn');
  const token = input ? input.value.trim() : '';
  if (!token) {
    openPairingOverlay('Paste a one-time pairing token first.');
    return;
  }
  if (btn) {
    btn.disabled = true;
    btn.textContent = 'Pairing…';
  }
  try {
    const r = await apiFetch('/api/pair', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ token })
    });
    if (!r) return;
    if (r.ok) {
      closePairingOverlay();
      toast('Device paired successfully');
      connectWs();
      await Promise.all([
        loadRepos(),
        loadProviders({ autoOpenIfNoneReady: false })
      ]);
    } else {
      let msg = 'Invalid, expired, or already-used pairing token.';
      try {
        const body = await r.json();
        if (body && body.error) msg = body.error;
      } catch (_) {}
      openPairingOverlay(msg);
    }
  } finally {
    if (btn) {
      btn.disabled = false;
      btn.textContent = 'Pair & Sign In';
    }
  }
});

$('spane-diagnostics').addEventListener('click', async e => {
  if (e.target.closest('#system-update-restart-btn')) {
    await triggerSystemUpdateRestart();
    return;
  }
  if (e.target.closest('#system-restart-btn')) {
    await triggerSystemRestart(false);
    return;
  }
  if (e.target.closest('#refresh-diagnostics-btn')) {
    await Promise.all([loadDiagnostics(), loadUpdateCheck({ refresh: true })]);
    toast('Diagnostics refreshed');
    return;
  }
  if (e.target.closest('#check-updates-btn')) {
    await loadUpdateCheck({ refresh: true });
    if (updateCheck && updateCheck.update_available && updateCheck.latest_version) {
      toast(`Update available (${formatVersionTag(updateCheck.latest_version)})`);
    } else if (updateCheck && updateCheck.status === 'up_to_date') {
      toast('Swarm Runner is up to date');
    } else {
      toast('Update check unavailable (offline)');
    }
  }
});

$('spane-routing').addEventListener('input', e => {
  const search = e.target.closest('[data-role-search]');
  if (search) {
    const roleKey = search.dataset.roleSearch;
    roleSearch[roleKey] = search.value;
    const listEl = $(`picker-list-${roleKey}`);
    if (listEl) listEl.innerHTML = renderRolePickerOptions(roleKey);
    return;
  }
  const field = e.target.closest('[data-role-field]');
  if (field) {
    const roleKey = field.dataset.roleKey;
    const prop = field.dataset.roleField;
    const target = cloneTarget(getDraftRoleTarget(roleKey));
    if (prop === 'command') target.command = parseCommandInput(field.value);
    else if (prop === 'reasoning_effort') {
      if (field.value) target.reasoning_effort = field.value;
      else delete target.reasoning_effort;
    } else target[prop] = field.value;
    setDraftRoleTarget(roleKey, target);
    return;
  }
  if (e.target.id === 'failover-chain-input' && routingDraft) {
    routingDraft.failover.chain = e.target.value.split(',').map(s => s.trim()).filter(Boolean);
  }
});

$('spane-routing').addEventListener('change', e => {
  const field = e.target.closest('select[data-role-field="reasoning_effort"]');
  if (!field) return;
  const roleKey = field.dataset.roleKey;
  const target = cloneTarget(getDraftRoleTarget(roleKey));
  if (field.value) target.reasoning_effort = field.value;
  else delete target.reasoning_effort;
  setDraftRoleTarget(roleKey, target);
});

$('spane-routing').addEventListener('click', async e => {
  if (e.target.closest('#routing-apply-smart')) {
    applySmartDefaults();
    return;
  }
  const testBtn = e.target.closest('[data-test-role]');
  if (testBtn) {
    await runRoleSmokeTest(testBtn.dataset.testRole);
    return;
  }
  const pick = e.target.closest('[data-pick-role]');
  if (pick) {
    const roleKey = pick.dataset.pickRole;
    const prev = getDraftRoleTarget(roleKey);
    let cmd = [];
    try { cmd = JSON.parse(pick.dataset.pickCommand || '[]'); } catch (_) {}
    const nextTarget = {
      driver: pick.dataset.pickDriver || 'acp',
      provider: pick.dataset.pickProvider || '',
      model: pick.dataset.pickModel || '',
      command: Array.isArray(cmd) ? cmd : []
    };
    if (prev && prev.reasoning_effort) nextTarget.reasoning_effort = prev.reasoning_effort;
    if (prev && Array.isArray(prev.fallbacks) && prev.fallbacks.length) nextTarget.fallbacks = prev.fallbacks;
    if (prev && prev.billing && prev.driver === nextTarget.driver) nextTarget.billing = prev.billing;
    setDraftRoleTarget(roleKey, nextTarget);
    delete smokeResults[roleKey];
    renderRoutingTab();
  }
});

document.addEventListener('keydown', e => {
  if (e.key === 'Escape') {
    if ($('lightbox').classList.contains('open')) {
      $('lightbox').classList.remove('open');
    } else if ($('plan-drawer') && $('plan-drawer').classList.contains('open')) {
      closePlanDrawer();
    } else if ($('settings-modal').classList.contains('open')) {
      closeSettingsModal();
    } else if ($('memory-drawer').classList.contains('open')) {
      $('memory-drawer').classList.remove('open');
    } else if (viewMode === 'board' && batchStagingMode) {
      setBatchStagingMode(false);
    }
  }
});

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
