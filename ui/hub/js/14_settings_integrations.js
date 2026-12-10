// =========================================================
// SETTINGS -> INTEGRATIONS TAB (GITHUB & LINEAR)
// =========================================================
let integrationsStatus = null;
let integrationsRepoId = null;
let integrationsRepoConfig = null;
let linearDiscoveredTeams = [];
let integrationsBusy = { savingRepo: false };
let integrationsTestState = {
  github: { loading: false, result: null },
  githubProbe: { loading: false, result: null },
  linear: { loading: false, result: null }
};
let integrationsDraft = {
  ghSlug: '',
  pr_per_swarm: false,
  draft_pr_default: true,
  base_branch: '',
  ghAutoDetected: false,
  linTeamId: '',
  linTeamKey: '',
  linTeamName: '',
  linProjectId: '',
  linProjectName: '',
  auto_sync_lifecycle: false
};

function resolveIntegrationsRepoId(preferredId) {
  const list = Array.isArray(repos) ? repos : [];
  if (preferredId && list.some(r => r.id === preferredId)) return preferredId;
  if (selectedRepoId && list.some(r => r.id === selectedRepoId)) return selectedRepoId;
  if (integrationsRepoId && list.some(r => r.id === integrationsRepoId)) return integrationsRepoId;
  return list.length ? list[0].id : null;
}

function hydrateIntegrationsDraft(cfg) {
  const gh = cfg && cfg.github ? cfg.github : null;
  const lin = cfg && cfg.linear ? cfg.linear : null;
  integrationsDraft = {
    ghSlug: gh && gh.owner && gh.repo ? `${gh.owner}/${gh.repo}` : '',
    pr_per_swarm: Boolean(gh && gh.pr_per_swarm),
    draft_pr_default: gh ? Boolean(gh.draft_pr_default) : true,
    base_branch: (gh && gh.base_branch) || '',
    ghAutoDetected: Boolean(gh && gh.auto_detected),
    linTeamId: (lin && lin.team_id) || '',
    linTeamKey: (lin && lin.team_key) || '',
    linTeamName: (lin && lin.team_name) || '',
    linProjectId: (lin && lin.project_id) || '',
    linProjectName: (lin && lin.project_name) || '',
    auto_sync_lifecycle: Boolean(lin && lin.auto_sync_lifecycle)
  };
}

function formatTokenSourceLabel(source) {
  return source === 'vault' ? 'vault' : source === 'env' ? 'env' : source === 'gh_cli' ? 'gh CLI' : 'not set';
}

async function loadIntegrationsSettings({ repoId = null } = {}) {
  const prevRepoId = integrationsRepoId;
  integrationsRepoId = resolveIntegrationsRepoId(repoId);
  if (prevRepoId && prevRepoId !== integrationsRepoId) {
    integrationsTestState.githubProbe = { loading: false, result: null };
  }
  const pane = $('spane-integrations');
  if (!integrationsStatus && pane && $('settings-modal').classList.contains('open') && settingsTab === 'integrations') {
    pane.innerHTML = '<div class="empty-state"><p>Loading GitHub &amp; Linear integration status…</p></div>';
  }
  const reqs = [apiFetch('/api/settings/integrations')];
  if (integrationsRepoId) {
    reqs.push(apiFetch(`/api/repos/${encodeURIComponent(integrationsRepoId)}/integrations`));
  }
  const [statusResp, repoResp] = await Promise.all(reqs);
  if (statusResp && statusResp.ok) integrationsStatus = await statusResp.json();
  if (repoResp && repoResp.ok) {
    integrationsRepoConfig = await repoResp.json();
    hydrateIntegrationsDraft(integrationsRepoConfig);
  } else if (!integrationsRepoId) {
    integrationsRepoConfig = null;
  }
  if ($('settings-modal').classList.contains('open') && settingsTab === 'integrations') {
    renderIntegrationsTab();
  }
}

async function testGitHubIntegration() {
  integrationsTestState.github = { loading: true, result: null };
  if (integrationsRepoId) integrationsTestState.githubProbe = { loading: true, result: null };
  renderIntegrationsTab();
  try {
    const reqOpts = integrationsRepoId
      ? { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ repo_id: integrationsRepoId }) }
      : { method: 'POST' };
    const r = await apiFetch('/api/settings/integrations/github/test', reqOpts);
    if (!r) {
      integrationsTestState.github = { loading: false, result: { ok: false, error: 'Hub unreachable' } };
      integrationsTestState.githubProbe = { loading: false, result: null };
    } else {
      const data = await r.json();
      integrationsTestState.github = { loading: false, result: data };
      integrationsTestState.githubProbe = { loading: false, result: data.repo_probe || null };
      const probe = data.repo_probe;
      if (data.ok && probe && !probe.ok) {
        const missing = Array.isArray(probe.missing_permission_labels) ? probe.missing_permission_labels : [];
        toast(missing.length ? `GitHub connected as @${data.login || ''}, missing permissions: ${missing.join(', ')}` : (probe.error || 'Repository permission probe failed'), 'err');
      } else {
        toast(data.ok && data.login ? `GitHub connected as @${data.login}` : (data.error || 'GitHub connection test failed'), data.ok ? 'ok' : 'err');
      }
    }
  } catch (err) {
    integrationsTestState.github = { loading: false, result: { ok: false, error: String(err) } };
    integrationsTestState.githubProbe = { loading: false, result: null };
  }
  renderIntegrationsTab();
}

async function probeGitHubRepoPermissions() {
  if (!integrationsRepoId) return;
  integrationsTestState.githubProbe = { loading: true, result: null };
  renderIntegrationsTab();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(integrationsRepoId)}/integrations/github/probe`, { method: 'POST' });
    const data = r ? await r.json() : { ok: false, error: 'Hub unreachable' };
    integrationsTestState.githubProbe = { loading: false, result: data };
    const missing = Array.isArray(data.missing_permission_labels) ? data.missing_permission_labels : [];
    toast(data.ok ? `GitHub permissions verified for ${data.owner}/${data.repo}` : (missing.length ? `Missing GitHub permissions: ${missing.join(', ')}` : (data.error || 'GitHub permission probe failed')), data.ok ? 'ok' : 'err');
  } catch (err) {
    integrationsTestState.githubProbe = { loading: false, result: { ok: false, error: String(err) } };
  }
  renderIntegrationsTab();
}

async function testLinearIntegration() {
  integrationsTestState.linear = { loading: true, result: null };
  renderIntegrationsTab();
  try {
    const r = await apiFetch('/api/settings/integrations/linear/test', { method: 'POST' });
    if (!r) {
      integrationsTestState.linear = { loading: false, result: { ok: false, error: 'Hub unreachable' } };
    } else {
      const data = await r.json();
      integrationsTestState.linear = { loading: false, result: data };
      if (data.ok && Array.isArray(data.teams)) {
        linearDiscoveredTeams = data.teams;
        if (!integrationsDraft.linTeamId && data.teams.length === 1) {
          integrationsDraft.linTeamId = data.teams[0].id;
          integrationsDraft.linTeamKey = data.teams[0].key;
          integrationsDraft.linTeamName = data.teams[0].name;
        }
      }
      toast(data.ok && data.viewer ? `Linear connected as ${data.viewer.name}` : (data.error || 'Linear connection test failed'), data.ok ? 'ok' : 'err');
    }
  } catch (err) {
    integrationsTestState.linear = { loading: false, result: { ok: false, error: String(err) } };
  }
  renderIntegrationsTab();
}

function buildIntegrationsPayloadFromDraft({ clearGithub = false, clearLinear = false } = {}) {
  const payload = { github: null, linear: null };
  if (!clearGithub) {
    const slug = String(integrationsDraft.ghSlug || '').trim();
    if (slug) {
      const parts = slug.split('/');
      if (parts.length !== 2 || !parts[0].trim() || !parts[1].trim()) {
        toast('GitHub repository must be formatted as owner/repo.', 'err');
        return null;
      }
      payload.github = {
        owner: parts[0].trim(),
        repo: parts[1].trim(),
        pr_per_swarm: Boolean(integrationsDraft.pr_per_swarm),
        draft_pr_default: Boolean(integrationsDraft.draft_pr_default),
        base_branch: String(integrationsDraft.base_branch || '').trim() || null,
        auto_detected: false
      };
    }
  }
  if (!clearLinear) {
    const teamId = String(integrationsDraft.linTeamId || '').trim();
    const teamKey = String(integrationsDraft.linTeamKey || '').trim();
    const teamName = String(integrationsDraft.linTeamName || '').trim();
    if (teamId || teamKey || teamName) {
      if (!teamId || !teamKey || !teamName) {
        toast('Linear binding requires a selected team (click Test Connection to load teams).', 'err');
        return null;
      }
      const prev = (integrationsRepoConfig && integrationsRepoConfig.linear) || {};
      payload.linear = {
        team_id: teamId,
        team_key: teamKey,
        team_name: teamName,
        project_id: String(integrationsDraft.linProjectId || '').trim() || null,
        project_name: String(integrationsDraft.linProjectName || '').trim() || null,
        auto_sync_lifecycle: Boolean(integrationsDraft.auto_sync_lifecycle),
        in_progress_state_id: prev.in_progress_state_id || null,
        in_review_state_id: prev.in_review_state_id || null,
        done_state_id: prev.done_state_id || null
      };
    }
  }
  return payload;
}

async function saveRepoIntegrationsBinding(opts = {}) {
  if (!integrationsRepoId) {
    toast('Register or select a repository first to save repo bindings.', 'err');
    return;
  }
  const payload = buildIntegrationsPayloadFromDraft(opts);
  if (!payload) return;
  integrationsBusy.savingRepo = true;
  renderIntegrationsTab();
  try {
    const r = await apiFetch(`/api/repos/${encodeURIComponent(integrationsRepoId)}/integrations`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(payload)
    });
    if (!r) return;
    if (r.ok) {
      integrationsRepoConfig = await r.json();
      hydrateIntegrationsDraft(integrationsRepoConfig);
      toast('Repository integration bindings saved');
      if (!opts.clearGithub && integrationsRepoConfig && integrationsRepoConfig.github) {
        await probeGitHubRepoPermissions();
      }
    } else {
      let msg = `Failed to save bindings (HTTP ${r.status})`;
      try { const body = await r.json(); if (body && body.error) msg = body.error; } catch (_) {}
      toast(msg, 'err');
    }
  } finally {
    integrationsBusy.savingRepo = false;
    renderIntegrationsTab();
  }
}

function renderCapabilityPill(label, status) {
  const cls = status === 'allowed' ? 'ok' : status === 'denied' ? 'bad' : 'mut';
  return `<span class="pill ${cls}">${esc(label)}: ${status === 'allowed' ? 'ok' : status === 'denied' ? 'denied' : 'unknown'}</span>`;
}

function renderGitHubProbeBox(probe, loading) {
  if (loading) return '<div class="integration-result"><span class="pill acc">probing…</span><span>Checking repository permissions…</span></div>';
  if (!probe) return '';
  const slug = probe.owner && probe.repo ? `${probe.owner}/${probe.repo}` : '';
  const originText = [formatTokenSourceLabel(probe.source), probe.secret_key, probe.masked_hint].filter(Boolean).join(' · ');
  const caps = [
    renderCapabilityPill('Read repo', probe.can_read_repo),
    renderCapabilityPill('Read issues', probe.can_read_issues),
    renderCapabilityPill('Write issues', probe.can_write_issues),
    renderCapabilityPill('Push', probe.can_push),
    renderCapabilityPill('Open PR', probe.can_open_pr)
  ].join(' ');
  const missingLabels = Array.isArray(probe.missing_permission_labels) ? probe.missing_permission_labels : [];
  const missingHtml = missingLabels.length
    ? `<div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;margin-top:6px"><span style="font-size:12px;color:var(--bad)">Missing permissions:</span>${missingLabels.map(lbl => `<span class="pill bad">${esc(lbl)}</span>`).join('')}</div>`
    : '';
  const errHtml = probe.error ? `<div style="margin-top:6px;font-size:12px">${esc(probe.error)}</div>` : '';
  return `<div class="integration-result ${probe.ok ? 'ok' : 'bad'}" data-github-probe-result="true"><div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap"><span class="pill ${probe.ok ? 'ok' : 'bad'}">${probe.ok ? 'permissions ok' : 'scope issue'}</span><span>${slug ? `<strong>${esc(slug)}</strong>` : 'Repository probe'}${originText ? ` · ${esc(originText)}` : ''}</span></div><div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;margin-top:6px">${caps}</div>${missingHtml}${errHtml}</div>`;
}

function renderGitHubTestBox() {
  const { loading, result } = integrationsTestState.github;
  const probeState = integrationsTestState.githubProbe || { loading: false, result: null };
  const probe = probeState.result || (result && result.repo_probe) || null;
  let identityHtml = '';
  if (loading) identityHtml = '<div class="integration-result"><span class="pill acc">testing…</span><span>Checking GitHub identity…</span></div>';
  else if (result) {
    identityHtml = result.ok
      ? `<div class="integration-result ok"><div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap"><span class="pill ok">connected</span><span>Signed in as <strong>@${esc(result.login || '')}</strong>${result.name ? ` (${esc(result.name)})` : ''} · via ${esc(formatTokenSourceLabel(result.source))}</span></div></div>`
      : `<div class="integration-result bad"><span class="pill bad">error</span><span>${esc(result.error || 'Connection failed')}</span></div>`;
  }
  return `${identityHtml}${loading ? '' : renderGitHubProbeBox(probe, probeState.loading)}`;
}

function renderLinearTestBox() {
  const { loading, result } = integrationsTestState.linear;
  if (loading) return '<div class="integration-result"><span class="pill acc">testing…</span><span>Querying Linear workspace &amp; teams…</span></div>';
  if (!result) return '';
  if (result.ok) {
    const viewer = result.viewer || {};
    const teams = Array.isArray(result.teams) ? result.teams : [];
    const emailPart = viewer.email ? ` (${esc(viewer.email)})` : '';
    const chips = teams.length
      ? `<div class="integration-team-chips">${teams.map(t => `<span class="pill mut">${esc(t.key)} · ${esc(t.name)}</span>`).join('')}</div>`
      : '';
    return `<div class="integration-result ok"><div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap"><span class="pill ok">connected</span><span>Workspace user <strong>${esc(viewer.name || '')}</strong>${emailPart} · ${teams.length} team${teams.length === 1 ? '' : 's'}</span></div>${chips}</div>`;
  }
  return `<div class="integration-result bad"><span class="pill bad">error</span><span>${esc(result.error || 'Connection failed')}</span></div>`;
}

function renderLinearTeamOptions() {
  const seen = new Set();
  const options = ['<option value="">Select Linear team…</option>'];
  const allTeams = linearDiscoveredTeams.slice();
  if (integrationsDraft.linTeamId && !allTeams.some(t => t.id === integrationsDraft.linTeamId)) {
    allTeams.unshift({ id: integrationsDraft.linTeamId, key: integrationsDraft.linTeamKey || 'TEAM', name: integrationsDraft.linTeamName || integrationsDraft.linTeamId });
  }
  for (const t of allTeams) {
    if (!t || !t.id || seen.has(t.id)) continue;
    seen.add(t.id);
    options.push(`<option value="${esc(t.id)}" ${t.id === integrationsDraft.linTeamId ? 'selected' : ''}>${esc(t.key)} — ${esc(t.name)}</option>`);
  }
  return options.join('');
}

function renderIntegrationSwitch(id, field, checked, disabled, title, desc) {
  return `<button type="button" role="switch" aria-checked="${checked ? 'true' : 'false'}" class="integration-toggle ${checked ? 'on' : ''}" id="${esc(id)}" data-toggle-field="${esc(field)}" ${disabled}>
    <span class="integration-switch-track" aria-hidden="true"><span class="integration-switch-thumb"></span></span>
    <span class="integration-toggle-text"><strong>${esc(title)}</strong> — ${esc(desc)}</span>
  </button>`;
}

function renderIntegrationsTab() {
  const pane = $('spane-integrations');
  if (!pane) return;
  const st = integrationsStatus || { github: { configured: false, source: 'none' }, linear: { configured: false, source: 'none' }, gh_cli_available: false };
  const gh = st.github || { configured: false, source: 'none' };
  const lin = st.linear || { configured: false, source: 'none' };
  const ghBusy = secretBusyKeys.has('GITHUB_TOKEN');
  const linBusy = secretBusyKeys.has('LINEAR_API_KEY');
  const repoList = Array.isArray(repos) ? repos : [];
  const activeRepo = repoList.find(r => r.id === integrationsRepoId) || null;
  const repoPickerHtml = repoList.length
    ? `<select class="select integration-repo-select" id="integrations-repo-select" aria-label="Target repository">${repoList.map(r => `<option value="${esc(r.id)}" ${r.id === integrationsRepoId ? 'selected' : ''}>${esc(r.name)}</option>`).join('')}</select>`
    : '<span class="pill mut">no repo registered</span>';
  const ghStatusPill = gh.configured
    ? `<span class="pill ok">${esc(formatTokenSourceLabel(gh.source))}${gh.masked_hint ? ' · ' + esc(gh.masked_hint) : ''}</span>`
    : '<span class="pill mut">not connected</span>';
  const ghCliPill = st.gh_cli_available
    ? `<span class="pill ${gh.source === 'gh_cli' ? 'ok' : 'acc'}">gh CLI available</span>`
    : '<span class="pill mut">gh CLI absent</span>';
  const linStatusPill = lin.configured
    ? `<span class="pill ok">${esc(formatTokenSourceLabel(lin.source))}${lin.masked_hint ? ' · ' + esc(lin.masked_hint) : ''}</span>`
    : '<span class="pill mut">not connected</span>';
  const disRepo = activeRepo ? '' : 'disabled';
  const disSave = !activeRepo || integrationsBusy.savingRepo ? 'disabled' : '';

  pane.innerHTML = `
    <div class="settings-toolbar">
      <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap">
        <span style="font-size:12.5px;color:var(--fg-soft)">${activeRepo ? `Active repo: <strong>${esc(activeRepo.name)}</strong>` : 'Register a repository to configure per-repo bindings.'}</span>
        ${repoPickerHtml}
      </div>
      <button type="button" class="btn sm" id="refresh-integrations-btn">Refresh</button>
    </div>
    <div class="integration-grid">
      <div class="integration-card ${gh.configured ? 'connected' : ''}" data-integration-card="github">
        <div class="provider-head">
          <div><div class="provider-name">GitHub</div><div class="role-sub">Issues, PR-per-swarm automation &amp; origin binding</div></div>
          <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap">${ghCliPill}${ghStatusPill}</div>
        </div>
        <div class="secret-row" data-integration-secret="GITHUB_TOKEN">
          <div class="secret-row-top"><span class="secret-key-name">GITHUB_TOKEN</span><span class="secret-key-sub">Vault &gt; Env &gt; gh CLI fallback</span></div>
          <div class="secret-row-controls">
            <input type="password" class="input mono" id="int-github-token" autocomplete="off" spellcheck="false" placeholder="${gh.source === 'vault' ? 'Paste new GITHUB_TOKEN to rotate…' : 'Paste GitHub personal access token…'}" ${ghBusy ? 'disabled' : ''}>
            <button type="button" class="btn sm primary" data-int-secret-save="GITHUB_TOKEN" ${ghBusy ? 'disabled' : ''}>${ghBusy ? 'Saving…' : 'Save'}</button>
            ${gh.source === 'vault' ? `<button type="button" class="btn sm danger" data-int-secret-delete="GITHUB_TOKEN" ${ghBusy ? 'disabled' : ''}>Delete</button>` : ''}
          </div>
        </div>
        <div class="integration-actions">
          <button type="button" class="btn sm" id="test-github-btn" ${integrationsTestState.github.loading ? 'disabled' : ''}>${integrationsTestState.github.loading ? 'Testing…' : 'Test Connection'}</button>
          ${activeRepo ? `<button type="button" class="btn sm" id="probe-github-btn" ${integrationsTestState.githubProbe.loading ? 'disabled' : ''}>${integrationsTestState.githubProbe.loading ? 'Probing…' : 'Probe Permissions'}</button>` : ''}
        </div>
        ${renderGitHubTestBox()}
        <div class="integration-binding-box">
          <div class="secret-row-top"><span class="field-label" style="margin:0">Repository Binding</span>${integrationsDraft.ghAutoDetected ? '<span class="pill acc">auto-detected</span>' : ''}</div>
          <div class="integration-field-grid">
            <div><div class="field-label">owner/repo</div><input type="text" class="input mono" id="int-gh-slug" value="${esc(integrationsDraft.ghSlug)}" placeholder="owner/repo" ${disRepo}></div>
            <div><div class="field-label">Base branch</div><input type="text" class="input mono" id="int-gh-branch" value="${esc(integrationsDraft.base_branch)}" placeholder="main (optional)" ${disRepo}></div>
          </div>
          ${renderIntegrationSwitch('int-gh-pr-per-swarm', 'pr_per_swarm', integrationsDraft.pr_per_swarm, disRepo, 'PR-per-swarm', 'open a pull request when a swarm completes')}
          ${renderIntegrationSwitch('int-gh-draft-pr', 'draft_pr_default', integrationsDraft.draft_pr_default, disRepo, 'Draft PR by default', 'create swarm pull requests as drafts')}
          <div class="integration-actions">
            <button type="button" class="btn sm primary" id="save-repo-integrations-gh" ${disSave}>${integrationsBusy.savingRepo ? 'Saving…' : 'Save GitHub Binding'}</button>
            ${integrationsDraft.ghSlug ? `<button type="button" class="btn sm" id="clear-repo-integrations-gh" ${disSave}>Unbind</button>` : ''}
          </div>
        </div>
      </div>
      <div class="integration-card ${lin.configured ? 'connected' : ''}" data-integration-card="linear">
        <div class="provider-head">
          <div><div class="provider-name">Linear</div><div class="role-sub">Issue import &amp; swarm lifecycle status sync</div></div>
          ${linStatusPill}
        </div>
        <div class="secret-row" data-integration-secret="LINEAR_API_KEY">
          <div class="secret-row-top"><span class="secret-key-name">LINEAR_API_KEY</span><span class="secret-key-sub">Vault &gt; Env resolution</span></div>
          <div class="secret-row-controls">
            <input type="password" class="input mono" id="int-linear-token" autocomplete="off" spellcheck="false" placeholder="${lin.source === 'vault' ? 'Paste new LINEAR_API_KEY to rotate…' : 'Paste Linear personal API key…'}" ${linBusy ? 'disabled' : ''}>
            <button type="button" class="btn sm primary" data-int-secret-save="LINEAR_API_KEY" ${linBusy ? 'disabled' : ''}>${linBusy ? 'Saving…' : 'Save'}</button>
            ${lin.source === 'vault' ? `<button type="button" class="btn sm danger" data-int-secret-delete="LINEAR_API_KEY" ${linBusy ? 'disabled' : ''}>Delete</button>` : ''}
          </div>
        </div>
        <div class="integration-actions">
          <button type="button" class="btn sm" id="test-linear-btn" ${integrationsTestState.linear.loading ? 'disabled' : ''}>${integrationsTestState.linear.loading ? 'Testing…' : 'Test Connection'}</button>
        </div>
        ${renderLinearTestBox()}
        <div class="integration-binding-box">
          <div class="field-label" style="margin:0">Repository Team Binding</div>
          <div><div class="field-label">Linear Team</div><select class="select" id="int-lin-team-select" ${disRepo}>${renderLinearTeamOptions()}</select></div>
          <div class="integration-field-grid">
            <div><div class="field-label">Team Key</div><input type="text" class="input mono" id="int-lin-team-key" value="${esc(integrationsDraft.linTeamKey)}" placeholder="ENG" ${disRepo}></div>
            <div><div class="field-label">Team Name</div><input type="text" class="input" id="int-lin-team-name" value="${esc(integrationsDraft.linTeamName)}" placeholder="Engineering" ${disRepo}></div>
          </div>
          ${renderIntegrationSwitch('int-lin-auto-sync', 'auto_sync_lifecycle', integrationsDraft.auto_sync_lifecycle, disRepo, 'Auto-sync swarm lifecycle', 'keep Linear issue states aligned with swarm progress')}
          <div class="integration-actions">
            <button type="button" class="btn sm primary" id="save-repo-integrations-lin" ${disSave}>${integrationsBusy.savingRepo ? 'Saving…' : 'Save Linear Binding'}</button>
            ${integrationsDraft.linTeamId ? `<button type="button" class="btn sm" id="clear-repo-integrations-lin" ${disSave}>Unbind</button>` : ''}
          </div>
        </div>
      </div>
    </div>`;
}

function bindIntegrationsEvents() {
  const pane = $('spane-integrations');
  if (!pane) return;
  pane.addEventListener('click', async e => {
    if (e.target.closest('#refresh-integrations-btn')) {
      await loadIntegrationsSettings({ repoId: integrationsRepoId });
      toast('Integrations refreshed');
    } else if (e.target.closest('[data-int-secret-save]')) {
      const key = e.target.closest('[data-int-secret-save]').dataset.intSecretSave;
      const input = key === 'GITHUB_TOKEN' ? $('int-github-token') : $('int-linear-token');
      if (await saveSecretKey(key, input ? input.value : '') && input) input.value = '';
    } else if (e.target.closest('[data-int-secret-delete]')) {
      await deleteSecretKey(e.target.closest('[data-int-secret-delete]').dataset.intSecretDelete);
    } else if (e.target.closest('#test-github-btn')) {
      await testGitHubIntegration();
    } else if (e.target.closest('#probe-github-btn')) {
      await probeGitHubRepoPermissions();
    } else if (e.target.closest('#test-linear-btn')) {
      await testLinearIntegration();
    } else if (e.target.closest('#save-repo-integrations-gh') || e.target.closest('#save-repo-integrations-lin')) {
      await saveRepoIntegrationsBinding();
    } else if (e.target.closest('#clear-repo-integrations-gh')) {
      await saveRepoIntegrationsBinding({ clearGithub: true });
    } else if (e.target.closest('#clear-repo-integrations-lin')) {
      await saveRepoIntegrationsBinding({ clearLinear: true });
    } else if (e.target.closest('[data-toggle-field]')) {
      const btn = e.target.closest('[data-toggle-field]');
      if (btn.disabled) return;
      const field = btn.dataset.toggleField;
      if (field === 'pr_per_swarm' || field === 'draft_pr_default' || field === 'auto_sync_lifecycle') {
        integrationsDraft[field] = !integrationsDraft[field];
        renderIntegrationsTab();
      }
    }
  });
  pane.addEventListener('input', e => {
    if (e.target.id === 'int-gh-slug') { integrationsDraft.ghSlug = e.target.value; integrationsDraft.ghAutoDetected = false; }
    else if (e.target.id === 'int-gh-branch') integrationsDraft.base_branch = e.target.value;
    else if (e.target.id === 'int-lin-team-key') integrationsDraft.linTeamKey = e.target.value;
    else if (e.target.id === 'int-lin-team-name') integrationsDraft.linTeamName = e.target.value;
  });
  pane.addEventListener('change', async e => {
    if (e.target.id === 'integrations-repo-select') await loadIntegrationsSettings({ repoId: e.target.value });
    else if (e.target.id === 'int-lin-team-select') {
      integrationsDraft.linTeamId = e.target.value;
      const found = linearDiscoveredTeams.find(t => t.id === e.target.value);
      if (found) { integrationsDraft.linTeamKey = found.key; integrationsDraft.linTeamName = found.name; }
      renderIntegrationsTab();
    }
  });
  pane.addEventListener('keydown', async e => {
    if (e.key !== 'Enter') return;
    if (e.target.id === 'int-github-token' || e.target.id === 'int-linear-token') {
      e.preventDefault();
      const key = e.target.id === 'int-github-token' ? 'GITHUB_TOKEN' : 'LINEAR_API_KEY';
      if (await saveSecretKey(key, e.target.value)) e.target.value = '';
    }
  });
}

bindIntegrationsEvents();
