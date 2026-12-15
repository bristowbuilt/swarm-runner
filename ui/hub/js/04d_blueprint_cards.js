// =========================================================
// BLUEPRINT CHAT CARDS, KANBAN CARDS & 1-CLICK WAVE STAGING
// =========================================================
let blueprintDrawer = {
  open: false, repoId: null, repoName: '', id: null, blueprint: null,
  tab: 'spec', editing: false, draftSpec: null, saving: false,
  challenging: false, addressing: false, locking: false,
  materializing: false, dismissing: false, forceLock: false,
  applyToDisk: true, commitBootstrap: false, error: ''
};

function extractApiErrorMessage(rawText, fallback = 'Request failed') {
  const trimmed = String(rawText || '').trim();
  if (!trimmed) return fallback;
  try {
    const parsed = JSON.parse(trimmed);
    if (parsed && typeof parsed.error === 'string' && parsed.error.trim()) return parsed.error.trim();
    if (parsed && typeof parsed.message === 'string' && parsed.message.trim()) return parsed.message.trim();
  } catch (_) {}
  return trimmed;
}

function blueprintStatusTone(status) {
  const s = String(status || 'draft').toLowerCase();
  if (s === 'challenging') return 'acc';
  if (s === 'locked' || s === 'materialized') return 'ok';
  return 'mut';
}

function blueprintKindLabel(kind) {
  return String(kind || '').toLowerCase() === 'greenfield' ? 'Greenfield' : 'Feature';
}

function blueprintFindingCounts(bp) {
  const challenges = Array.isArray(bp && bp.challenges) ? bp.challenges : [];
  const latestRound = challenges.length ? challenges[challenges.length - 1] : null;
  const counts = { blocker: 0, major: 0, minor: 0, total: 0, latestRound };
  if (!latestRound || !Array.isArray(latestRound.findings)) return counts;
  for (const f of latestRound.findings) {
    const sev = String((f && f.severity) || '').toLowerCase();
    if (sev === 'blocker') counts.blocker += 1;
    else if (sev === 'major') counts.major += 1;
    else counts.minor += 1;
    counts.total += 1;
  }
  return counts;
}

function blueprintWaveNumbers(bp) {
  const tickets = (bp && bp.spec && Array.isArray(bp.spec.tickets)) ? bp.spec.tickets : [];
  const waves = new Set();
  for (const tk of tickets) {
    const w = Number(tk && tk.wave);
    if (Number.isFinite(w) && w >= 1) waves.add(w);
  }
  return Array.from(waves).sort((a, b) => a - b);
}

function bpTomlQuote(raw) { return JSON.stringify(String(raw == null ? '' : raw)); }
function bpTomlArr(arr) { return '[' + (Array.isArray(arr) ? arr : []).map(bpTomlQuote).join(', ') + ']'; }
function bpTomlEdges(edges) {
  if (!Array.isArray(edges) || !edges.length) return '[]';
  return '[\n' + edges.map(e => `  [${bpTomlQuote(e[0])}, ${bpTomlQuote(e[1])}],`).join('\n') + '\n]';
}

function renderBlueprintTomlPreview(spec) {
  const s = spec || {};
  const rules = s.rules || {};
  const posture = (String(s.kind || '').toLowerCase() === 'greenfield' || String(rules.posture || '').toLowerCase() === 'greenfield')
    ? 'greenfield'
    : 'brownfield';
  const cleanTitle = String(s.title || s.slug || 'blueprint').replace(/[\r\n\t]/g, ' ');
  const lines = [
    `# Generated from Blueprint: ${cleanTitle}`,
    '[project]',
    `name = ${bpTomlQuote(s.slug || 'project')}`,
    `posture = ${bpTomlQuote(posture)}`,
    `proof_tier = ${bpTomlQuote(rules.proof_tier || 'standard')}`,
    `domains = ${bpTomlArr(rules.domains)}`
  ];
  if (rules.architecture) lines.push(`architecture = ${bpTomlQuote(rules.architecture)}`);
  lines.push(`jigs = ${bpTomlArr(rules.jigs)}`, '', '[boundaries]');
  const layers = Array.isArray(rules.layers) ? rules.layers : [];
  if (!layers.length) {
    lines.push('layers = []');
  } else {
    lines.push('layers = [');
    for (const l of layers) {
      lines.push(`  { name = ${bpTomlQuote(l.name)}, paths = ${bpTomlArr(l.paths)}, pure = ${Boolean(l.pure)} },`);
    }
    lines.push(']');
  }
  lines.push(`allowed_edges = ${bpTomlEdges(rules.allowed_edges)}`);
  lines.push(`forbidden_edges = ${bpTomlEdges(rules.forbidden_edges)}`);
  lines.push(`forbidden_core_imports = ${bpTomlArr(rules.forbidden_core_imports)}`);
  if (rules.max_file_lines != null || rules.max_files_per_worker != null) {
    lines.push('', '[blast_radius]');
    if (rules.max_file_lines != null) lines.push(`max_file_lines = ${Number(rules.max_file_lines)}`);
    if (rules.max_files_per_worker != null) lines.push(`max_files_per_worker = ${Number(rules.max_files_per_worker)}`);
  }
  return lines.join('\n') + '\n';
}

function buildBlueprintSpecMarkdown(spec) {
  const s = spec || {};
  const parts = [];
  if (s.summary) parts.push(`## Summary\n${s.summary}`);
  if (s.problem) parts.push(`## Problem\n${s.problem}`);
  if (Array.isArray(s.goals) && s.goals.length) parts.push('## Goals\n' + s.goals.map(g => `- ${g}`).join('\n'));
  if (Array.isArray(s.non_goals) && s.non_goals.length) parts.push('## Non-Goals\n' + s.non_goals.map(g => `- ${g}`).join('\n'));
  if (s.architecture_overview) parts.push(`## Architecture Overview\n${s.architecture_overview}`);
  const layers = (s.rules && Array.isArray(s.rules.layers)) ? s.rules.layers : [];
  if (layers.length) {
    parts.push('### Layers\n' + layers.map(l => `- **${l.name}** (${l.pure ? 'pure' : 'impure'}, \`${(l.paths || []).join('`, `')}\`): ${l.responsibility || ''}`).join('\n'));
  }
  if (Array.isArray(s.contracts) && s.contracts.length) parts.push('## Contracts\n' + s.contracts.map(c => `- ${c}`).join('\n'));
  if (Array.isArray(s.invariants) && s.invariants.length) parts.push('## Invariants\n' + s.invariants.map(i => `- ${i}`).join('\n'));
  if (s.verification_plan) parts.push(`## Verification Plan\n${s.verification_plan}`);
  return parts.join('\n\n');
}

function cloneBpSpec(spec) {
  try { return JSON.parse(JSON.stringify(spec || {})); } catch (_) { return Object.assign({}, spec || {}); }
}

function normalizeBpTab(tab) {
  const t = String(tab || 'spec').toLowerCase();
  if (t === 'rules' || t === 'toml') return 'rules';
  if (t === 'challenge' || t === 'challenges') return 'challenge';
  if (t === 'batch' || t === 'plan' || t === 'waves') return 'batch';
  return 'spec';
}

function blueprintNeedsForceLock(bp) {
  const fc = blueprintFindingCounts(bp);
  if (!fc.latestRound) return { needs: true, reason: 'This blueprint has not been challenged yet.' };
  const verdict = String(fc.latestRound.verdict || '').toLowerCase();
  if (verdict === 'reject') return { needs: true, reason: 'Latest Challenger verdict is Reject.' };
  if (fc.blocker > 0) return { needs: true, reason: `Latest Challenge has ${fc.blocker} unresolved Blocker finding${fc.blocker === 1 ? '' : 's'}.` };
  return { needs: false, reason: '' };
}

function isGreenfieldEmptySnap(snap) {
  return Boolean(snap && snap.is_greenfield_empty);
}

function renderAdvisorStarterChips(snap) {
  const bpChip = '<button type="button" class="starter-chip blueprint-chip" data-starter-prompt="Let\'s architect a project / feature Blueprint for ">Architect a project / feature (Blueprint)</button>';
  const otherChips = [
    '<button type="button" class="starter-chip" data-starter-prompt="Quick tweak with Mechanic: ">Quick tweak (Mechanic)</button>',
    '<button type="button" class="starter-chip" data-starter-prompt="Let\'s do a design &amp; UI iteration on ">Design / UI iteration</button>',
    '<button type="button" class="starter-chip" data-starter-prompt="Help me plan a new feature: ">Plan a new feature</button>'
  ];
  return isGreenfieldEmptySnap(snap)
    ? `<div class="starter-chips">${bpChip}${otherChips.join('')}</div>`
    : `<div class="starter-chips">${otherChips.join('')}${bpChip}</div>`;
}

function renderBlueprintChatCard(bp) {
  if (!bp) return '';
  const spec = bp.spec || {};
  const status = String(bp.status || 'draft').toLowerCase();
  const isDismissed = status === 'dismissed';
  const isChallenging = status === 'challenging';
  const isMaterialized = status === 'materialized';
  const kindLabel = blueprintKindLabel(spec.kind);
  const layers = (spec.rules && Array.isArray(spec.rules.layers)) ? spec.rules.layers.length : 0;
  const tickets = Array.isArray(spec.tickets) ? spec.tickets.length : 0;
  const waves = blueprintWaveNumbers(bp);
  const fc = blueprintFindingCounts(bp);
  const summaryText = String(spec.summary || spec.problem || '').trim();

  let verdictHtml = '';
  if (isChallenging) {
    verdictHtml = `<div class="bp-card-verdict">
      <div class="bp-card-verdict-left">
        <span class="bp-spinner" aria-hidden="true"></span>
        <strong>Challenging architecture…</strong>
        <span class="bp-card-verdict-summary">Independent Reviewer model is auditing layers, contracts &amp; risks.</span>
      </div>
      <span class="pill acc">challenging</span>
    </div>`;
  } else if (fc.latestRound) {
    const verdict = String(fc.latestRound.verdict || 'revise').toLowerCase();
    verdictHtml = `<div class="bp-card-verdict">
      <div class="bp-card-verdict-left">
        <span class="pill bp-verdict-${esc(verdict)}">Round ${esc(fc.latestRound.round)} · ${esc(verdict)}</span>
        ${fc.blocker ? `<span class="pill bp-sev-blocker">${fc.blocker} blocker${fc.blocker === 1 ? '' : 's'}</span>` : ''}
        ${fc.major ? `<span class="pill bp-sev-major">${fc.major} major</span>` : ''}
        ${fc.minor ? `<span class="pill bp-sev-minor">${fc.minor} minor</span>` : ''}
        ${!fc.total ? '<span class="pill ok">0 findings</span>' : ''}
      </div>
      ${fc.latestRound.summary ? `<div class="bp-card-verdict-summary">${esc(fc.latestRound.summary)}</div>` : ''}
    </div>`;
  }

  let actionsHtml = '';
  if (isDismissed) {
    actionsHtml = `<div class="card-actions"><button type="button" class="btn sm" data-bp-open="${esc(bp.id)}" data-bp-tab="spec">Inspect</button></div>`;
  } else if (isMaterialized) {
    actionsHtml = `<div class="card-actions">
      <button type="button" class="btn primary sm" data-bp-open="${esc(bp.id)}" data-bp-tab="batch">Inspect &amp; Stage Waves</button>
      <button type="button" class="btn sm" data-bp-open="${esc(bp.id)}" data-bp-tab="spec">Inspect Spec</button>
    </div>`;
  } else {
    const disableMut = isChallenging || status !== 'draft';
    actionsHtml = `<div class="card-actions">
      <button type="button" class="btn primary sm" data-bp-open="${esc(bp.id)}" data-bp-tab="spec">Inspect &amp; Edit</button>
      <button type="button" class="btn sm" data-bp-challenge="${esc(bp.id)}" ${disableMut ? 'disabled' : ''}>${isChallenging ? 'Challenging…' : 'Challenge Architecture'}</button>
      <button type="button" class="btn sm" data-bp-address="${esc(bp.id)}" ${disableMut ? 'disabled' : ''}>Address Findings</button>
      <button type="button" class="btn sm" data-bp-open="${esc(bp.id)}" data-bp-tab="batch">Lock &amp; Materialize</button>
    </div>`;
  }

  return `<div class="card blueprint ${isDismissed ? 'dismissed' : ''}" data-blueprint-id="${esc(bp.id)}">
    <div class="bp-card-head">
      <div class="bp-card-title-wrap">
        <div class="bp-card-title">${esc(spec.title || bp.id)}</div>
        <div class="bp-card-badges">
          <span class="pill acc">${esc(kindLabel)}</span>
          <span class="pill ${blueprintStatusTone(status)}">${esc(status)}</span>
          <span class="pill mut">rev ${esc(bp.revision || 1)}</span>
          ${spec.slug ? `<span class="pill mut">${esc(spec.slug)}</span>` : ''}
        </div>
      </div>
    </div>
    ${summaryText ? `<div class="bp-card-summary">${esc(summaryText)}</div>` : ''}
    <div class="bp-card-stats">
      <span>${layers} layer${layers === 1 ? '' : 's'}</span><span>·</span>
      <span>${tickets} ticket${tickets === 1 ? '' : 's'}</span><span>·</span>
      <span>${waves.length} wave${waves.length === 1 ? '' : 's'}</span>
    </div>
    ${verdictHtml}
    ${actionsHtml}
  </div>`;
}

function renderKanbanBlueprintCard(card) {
  if (!card) return '';
  const bp = card.blueprint || null;
  const spec = (bp && bp.spec) || {};
  const status = String((bp && bp.status) || 'draft').toLowerCase();
  const kindLabel = blueprintKindLabel(spec.kind);
  const layers = (spec.rules && Array.isArray(spec.rules.layers)) ? spec.rules.layers.length : 0;
  const waves = bp ? blueprintWaveNumbers(bp) : [];
  const fc = bp ? blueprintFindingCounts(bp) : { latestRound: null, blocker: 0, major: 0, minor: 0 };
  const verdict = fc.latestRound ? String(fc.latestRound.verdict || '').toLowerCase() : '';
  const badgeCls = status === 'challenging' ? 'acc'
    : status === 'locked' ? 'ok'
    : verdict === 'reject' ? 'bp-verdict-reject'
    : verdict === 'revise' ? 'warn'
    : verdict === 'pass' ? 'ok'
    : 'mut';
  const metaBits = [
    `<span class="pill acc">${esc(kindLabel)}</span>`,
    `<span class="pill mut">${layers} layer${layers === 1 ? '' : 's'} · ${waves.length} wave${waves.length === 1 ? '' : 's'}</span>`
  ];
  if (fc.blocker > 0) metaBits.push(`<span class="pill bp-sev-blocker">${fc.blocker} blocker${fc.blocker === 1 ? '' : 's'}</span>`);

  return `<div class="k-card k-card-blueprint" data-bcard-id="${esc(card.id)}" data-bcard-col="${esc(card.column || 'plan')}" data-bcard-kind="blueprint" data-bcard-repo="${esc(card.repo_id)}" data-bcard-repo-name="${esc(card.repo_name)}" data-bcard-brief="" data-bcard-selectable="0" data-bcard-tab="${esc(card.target_tab || 'advisor')}" data-bcard-run="">
    ${status === 'challenging' ? '<div class="spectrum-line"></div>' : ''}
    <div class="k-card-head"><div class="k-card-title">${esc(card.title || spec.title || card.id)}</div></div>
    <div class="k-card-sub">${esc(card.subtitle || spec.summary || '')}</div>
    <div class="k-card-meta">${metaBits.join('')}</div>
    <div class="k-card-foot">
      <span>${esc(card.repo_name)}</span>
      <span class="pill ${badgeCls}">${esc(card.badge || status)}</span>
    </div>
  </div>`;
}

function stageBlueprintWave(repoId, repoName, blueprintId, wave) {
  if (!repoId || !blueprintId) return 0;
  const targetWave = Number(wave);
  const matching = (boardCards || []).filter(c =>
    isSelectableBriefCard(c)
    && c.repo_id === repoId
    && c.blueprint_link
    && c.blueprint_link.blueprint_id === blueprintId
    && Number(c.blueprint_link.wave) === targetWave
  );
  if (!matching.length) {
    toast(`No pending briefs found for Wave ${targetWave}`, 'err');
    return 0;
  }
  selectedCampaignRepoId = repoId;
  selectedCampaignRepoName = repoName || (matching[0] && matching[0].repo_name) || resolveRepoName(repoId);
  selectedCampaignBriefIds = new Set();
  batchStartsAfter = new Map();
  batchStagingMode = true;

  const staged = matching.slice(0, MAX_CAMPAIGN_TICKETS);
  for (const card of staged) selectedCampaignBriefIds.add(card.id);
  for (const card of staged) {
    const rawDeps = (card.blueprint_link && Array.isArray(card.blueprint_link.depends_on_brief_ids))
      ? card.blueprint_link.depends_on_brief_ids
      : [];
    const inWaveDeps = [];
    const seen = new Set();
    for (const depId of rawDeps) {
      if (depId && depId !== card.id && selectedCampaignBriefIds.has(depId) && !seen.has(depId)) {
        seen.add(depId);
        inWaveDeps.push(depId);
      }
    }
    if (inWaveDeps.length === 1) batchStartsAfter.set(card.id, inWaveDeps[0]);
    else if (inWaveDeps.length > 1) batchStartsAfter.set(card.id, inWaveDeps);
  }
  renderKanbanBoard();
  renderCampaignBar();
  toast(`Staged Wave ${targetWave} (${staged.length} ticket${staged.length === 1 ? '' : 's'}) in Batch`);
  return staged.length;
}
