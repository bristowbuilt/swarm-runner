$('settings-btn').onclick = () => openSettingsModal('roles');
$('board-settings-btn').onclick = () => openSettingsModal('roles');
$('close-settings').onclick = closeSettingsModal;
$('settings-close-foot').onclick = closeSettingsModal;
$('settings-modal').onclick = e => { if (e.target === $('settings-modal')) closeSettingsModal(); };
$('settings-apply-smart').onclick = applySmartDefaults;
$('settings-save-global').onclick = saveGlobalSettings;
$('settings-discard').onclick = discardRoutingChanges;
document.querySelectorAll('.settings-tabs [data-stab]').forEach(btn => {
  btn.onclick = () => setSettingsTab(btn.dataset.stab);
});

// Accounts and Tools: sign-in, API keys, and which models each tool offers.
async function onSetupPaneClick(e) {
  if (e.target.closest('#refresh-providers-btn')) {
    await Promise.all([loadSecrets(), loadProviders({ autoOpenIfNoneReady: false })]);
    toast('Checked your tools again');
    return;
  }
  const gotoBtn = e.target.closest('[data-goto-tab]');
  if (gotoBtn) {
    setSettingsTab(gotoBtn.dataset.gotoTab);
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
  const pickBtn = e.target.closest('[data-pick-models]');
  if (pickBtn) {
    const tool = pickBtn.dataset.pickModels;
    if (openModelPickers.has(tool)) openModelPickers.delete(tool);
    else openModelPickers.add(tool);
    renderRoutingTabs();
    return;
  }
  const allBtn = e.target.closest('[data-offer-all], [data-offer-none]');
  if (allBtn && routingDraft) {
    const tool = allBtn.dataset.offerAll || allBtn.dataset.offerNone;
    const shown = filteredToolModels(tool).map(m => m.id);
    const cur = new Set(((routingDraft.tools[tool] || {}).models) || []);
    shown.forEach(id => (allBtn.dataset.offerAll ? cur.add(id) : cur.delete(id)));
    routingDraft.tools[tool] = { models: [...cur] };
    markRoutingDirty();
    renderRoutingTabs();
    return;
  }
  const saveBtn = e.target.closest('[data-secret-save]');
  if (saveBtn) {
    const key = saveBtn.dataset.secretSave;
    const row = saveBtn.closest('[data-secret-row]');
    const input = row && row.querySelector('[data-secret-input]');
    if (await saveSecretKey(key, input ? input.value : '')) clearSecretDrafts(`row:${key}`);
    return;
  }
  const delBtn = e.target.closest('[data-secret-delete]');
  if (delBtn) {
    await deleteSecretKey(delBtn.dataset.secretDelete);
    return;
  }
  if (e.target.closest('#custom-secret-save')) await saveNewSecretKey();
}

async function saveNewSecretKey() {
  const which = $('add-secret-which');
  const keyInput = $('custom-secret-key');
  const valInput = $('custom-secret-val');
  const key = (which && which.value) || (keyInput ? keyInput.value.trim().toUpperCase() : '');
  if (await saveSecretKey(key, valInput ? valInput.value : '')) clearSecretDrafts('which', 'customKey', 'customVal');
}

// After a key is saved, forget what was typed for it and show the emptied fields.
function clearSecretDrafts(...names) {
  for (const n of names) delete secretDrafts[n];
  renderRoutingTabs();
}

async function onSetupPaneKeydown(e) {
  if (e.key !== 'Enter') return;
  const secretInput = e.target.closest('[data-secret-input]');
  if (secretInput) {
    e.preventDefault();
    const key = secretInput.dataset.secretInput;
    if (await saveSecretKey(key, secretInput.value)) clearSecretDrafts(`row:${key}`);
    return;
  }
  if (e.target.id === 'custom-secret-key' || e.target.id === 'custom-secret-val') {
    e.preventDefault();
    await saveNewSecretKey();
  }
}

for (const id of ['spane-accounts', 'spane-tools']) {
  $(id).addEventListener('click', onSetupPaneClick);
  $(id).addEventListener('keydown', onSetupPaneKeydown);
}

$('spane-accounts').addEventListener('change', e => {
  if (e.target.id !== 'add-secret-which') return;
  secretDrafts.which = e.target.value;
  const keyInput = $('custom-secret-key');
  if (keyInput) keyInput.hidden = !!e.target.value;
});

// Remember what is typed into the key fields, so a re-render (say, a background refresh) keeps it.
$('spane-accounts').addEventListener('input', e => {
  const t = e.target;
  if (t.dataset.secretInput) secretDrafts[`row:${t.dataset.secretInput}`] = t.value;
  else if (t.id === 'custom-secret-key') secretDrafts.customKey = t.value;
  else if (t.id === 'custom-secret-val') secretDrafts.customVal = t.value;
});

$('spane-tools').addEventListener('input', e => {
  const filter = e.target.closest('[data-mfilter]');
  if (!filter) return;
  const tool = filter.dataset.mfilter;
  modelFilters[tool] = filter.value;
  const list = $(`rt-mlist-${tool}`);
  if (list) list.innerHTML = modelCheckboxesHtml(tool);
});

$('spane-tools').addEventListener('change', e => {
  const box = e.target.closest('[data-offer]');
  if (!box || !routingDraft) return;
  const tool = box.dataset.offer;
  const cur = new Set(((routingDraft.tools[tool] || {}).models) || []);
  if (box.checked) cur.add(box.value);
  else cur.delete(box.value);
  routingDraft.tools[tool] = { models: [...cur] };
  markRoutingDirty();
  // Only the count changes; keep the list (and the filter's focus) as it is.
  const count = $(`rt-count-${tool}`);
  if (count) count.textContent = modelCountText(tool);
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

// Roles: the entry a control edits is the role's own target (data-fi -1) or one of its backups.
function routingEntry(el) {
  if (!routingDraft) return null;
  const rk = el.dataset.rk;
  const t = rk === 'defaults' ? routingDraft.defaults : routingDraft.roles[rk];
  if (!t) return null;
  const fi = Number(el.dataset.fi);
  return { rk, fi, t, entry: fi < 0 ? t : (t.fallbacks || [])[fi] };
}

// Re-render the Roles tab and put keyboard focus back on the control that was used.
function rerenderRoles(el) {
  const sel = el && el.dataset.rk != null
    ? `[data-rk="${CSS.escape(el.dataset.rk)}"][data-fi="${el.dataset.fi}"]${el.dataset.f ? `[data-f="${el.dataset.f}"]` : ''}`
    : null;
  renderRoutingTabs();
  const again = sel && document.querySelector(`#spane-roles ${sel}`);
  if (again) again.focus();
}

$('spane-roles').addEventListener('change', e => {
  const el = e.target.closest('select[data-f]');
  const at = el && routingEntry(el);
  if (!at || !at.entry) return;
  const { entry } = at;
  const v = el.value;
  if (el.dataset.f === 'tool') applyTool(entry, v);
  else if (el.dataset.f === 'model') applyModel(entry, v);
  else if (el.dataset.f === 'billing') { if (v) entry.billing = v; else delete entry.billing; }
  else if (el.dataset.f === 'effort') { if (v) entry.reasoning_effort = v; else delete entry.reasoning_effort; }
  if (at.fi < 0) delete smokeResults[at.rk];
  markRoutingDirty();
  rerenderRoles(el);
});

$('spane-roles').addEventListener('click', async e => {
  if (!routingDraft) return;
  const btn = e.target.closest('button');
  if (!btn) return;
  const d = btn.dataset;
  if ('addRoleToggle' in d) {
    addRoleMenuOpen = !addRoleMenuOpen;
  } else if (d.addRole) {
    // Start from what the role runs on now, so adding it changes nothing until it is edited.
    routingDraft.roles[d.addRole] = cloneTarget(effectiveRoleTarget(d.addRole));
    addRoleMenuOpen = false;
    markRoutingDirty();
  } else if (d.removeRole) {
    delete routingDraft.roles[d.removeRole];
    delete smokeResults[d.removeRole];
    openFallbacks.delete(d.removeRole);
    markRoutingDirty();
  } else if (d.fbToggle) {
    if (openFallbacks.has(d.fbToggle)) openFallbacks.delete(d.fbToggle);
    else openFallbacks.add(d.fbToggle);
  } else if (d.fbOwn) {
    const t = getDraftRoleTarget(d.fbOwn);
    const seed = sharedBackups(t);
    if (!seed.length) {
      const copy = cloneTarget(t);
      delete copy.fallbacks;
      seed.push(copy);
    }
    t.fallbacks = seed;
    markRoutingDirty();
  } else if (d.fbAdd) {
    const t = getDraftRoleTarget(d.fbAdd);
    const last = cloneTarget((t.fallbacks || []).slice(-1)[0] || t);
    delete last.fallbacks;
    t.fallbacks = [...(t.fallbacks || []), last];
    markRoutingDirty();
  } else if (d.fbMove || 'fbRemove' in d) {
    const at = routingEntry(btn);
    if (!at || !at.entry) return;
    const list = at.t.fallbacks;
    if ('fbRemove' in d) list.splice(at.fi, 1);
    else {
      const to = at.fi + Number(d.fbMove);
      [list[at.fi], list[to]] = [list[to], list[at.fi]];
    }
    if (!list.length) delete at.t.fallbacks;
    markRoutingDirty();
  } else if (d.testRole) {
    await runRoleSmokeTest(d.testRole);
    return;
  } else {
    return;
  }
  rerenderRoles(btn);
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
