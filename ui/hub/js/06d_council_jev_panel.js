// =========================================================
// VERIFICATION PANEL: COUNCIL SCORECARD & JEV RECEIPT CARDS
// =========================================================

function vfHasCouncilData(council) {
  if (!council || typeof council !== 'object') return false;
  const rounds = Array.isArray(council.rounds) ? council.rounds : [];
  const judges = Array.isArray(council.judges) ? council.judges : [];
  const findings = Array.isArray(council.findings) ? council.findings : [];
  return rounds.length > 0 || judges.length > 0 || findings.length > 0;
}

function vfHasJevData(jev) {
  if (!jev || typeof jev !== 'object') return false;
  const receipts = Array.isArray(jev.receipts) ? jev.receipts : [];
  return receipts.length > 0 || Boolean(jev.launch_plan && typeof jev.launch_plan === 'object');
}

function vfCouncilFamilyLabel(family) {
  if (!family) return '';
  if (typeof family === 'string') {
    const map = { anthropic: 'Anthropic', google: 'Google', open_ai: 'OpenAI' };
    return map[family] || family;
  }
  if (typeof family === 'object' && family.other) return String(family.other);
  return '';
}

function vfCouncilVerdictMeta(verdict) {
  const key = String(verdict || 'pending').toLowerCase();
  const map = {
    ship: { label: 'Ship', cls: 'ok' },
    ship_with_cleanup: { label: 'Ship w/ Cleanup', cls: 'acc' },
    rework: { label: 'Rework', cls: 'warn' },
    escalated: { label: 'Escalated', cls: 'bad' },
    pending: { label: 'Pending', cls: 'mut' }
  };
  return map[key] || { label: key, cls: 'mut' };
}

function vfRule5TagLabel(tag) {
  const key = String(tag || 'none').toLowerCase();
  const map = {
    inherited_baseline_gap: 'Inherited / Baseline Gap',
    spec_conflict: 'Spec Conflict',
    guard_forced_primitive: 'Guard-Forced Primitive'
  };
  return map[key] || '';
}

function vfTriageMeta(disp) {
  const key = String(disp || '').toLowerCase();
  const map = {
    concede: { label: 'Conceded', cls: 'warn' },
    baseline_proven: { label: 'Baseline-Proven', cls: 'mut' },
    appeal_defensible: { label: 'Appeal Defensible', cls: 'acc' }
  };
  return map[key] || null;
}

function renderCouncilScorecardGroup(council, headSha) {
  if (!vfHasCouncilData(council)) return '';
  const meanNum = Number(council.panel_mean);
  const meanText = Number.isFinite(meanNum) ? meanNum.toFixed(1) : '0.0';
  const verdict = vfCouncilVerdictMeta(council.final_verdict);
  const hardGatesOk = Boolean(council.hard_gates_passed);
  const judges = (Array.isArray(council.judges) ? council.judges : []).filter(Boolean).slice(0, 2);
  const tc = council.triage_counts && typeof council.triage_counts === 'object' ? council.triage_counts : {};
  const delta = council.remediation_delta && typeof council.remediation_delta === 'object' ? council.remediation_delta : null;
  const findings = (Array.isArray(council.findings) ? council.findings : []).filter(Boolean);

  const judgeRows = judges.map(j => {
    const jv = vfCouncilVerdictMeta(j.verdict);
    const fam = vfCouncilFamilyLabel(j.family);
    const initScore = Number(j.initial_score);
    const finalScore = Number(j.final_score);
    const scoreText = (Number.isFinite(initScore) && Number.isFinite(finalScore) && initScore !== finalScore)
      ? `${finalScore} / 100 (${initScore} → ${finalScore})`
      : `${Number.isFinite(finalScore) ? finalScore : 0} / 100`;
    return `<div class="vf-council-judge"><div class="vf-council-judge-main"><span class="vf-mono vf-council-judge-id">${vfEsc(j.judge_id || 'judge')}</span>${fam ? `<span class="pill mut">${vfEsc(fam)}</span>` : ''}<span class="pill ${jv.cls}">${vfEsc(jv.label)}</span></div><span class="vf-council-judge-score vf-mono">${vfEsc(scoreText)}</span></div>`;
  }).join('');

  let deltaHtml = '';
  if (delta) {
    const initM = Number(delta.initial_mean);
    const finM = Number(delta.final_mean);
    const diff = (Number.isFinite(initM) && Number.isFinite(finM)) ? (finM - initM) : 0;
    const sign = diff >= 0 ? '+' : '';
    const initStr = Number.isFinite(initM) ? initM.toFixed(1) : '0.0';
    const finStr = Number.isFinite(finM) ? finM.toFixed(1) : meanText;
    const stillOpen = Number(delta.still_open_count || 0);
    deltaHtml = `<div class="vf-council-delta"><span class="pill acc">Fix Round ${Number(delta.fix_round || 1)}</span><span class="vf-mono">${vfEsc(`${initStr} → ${finStr} / 100 (${sign}${diff.toFixed(1)})`)}</span><span class="pill ok">${Number(delta.resolved_count || 0)} resolved</span><span class="pill ${stillOpen === 0 ? 'mut' : 'bad'}">${stillOpen} still open</span></div>`;
  }

  const triageHtml = `<div class="vf-stats"><span class="pill ${Number(tc.conceded || 0) > 0 ? 'warn' : 'mut'}">Conceded: ${Number(tc.conceded || 0)}</span><span class="pill mut">Baseline-Proven: ${Number(tc.baseline_proven || 0)}</span><span class="pill ok">Appealed Upheld: ${Number(tc.appealed_upheld || 0)}</span><span class="pill ${Number(tc.appealed_dismissed || 0) > 0 ? 'bad' : 'mut'}">Appealed Dismissed: ${Number(tc.appealed_dismissed || 0)}</span></div>`;

  let findingsHtml = '';
  if (findings.length) {
    const items = findings.map(f => {
      const sev = String(f.severity || 'p2').toUpperCase();
      const sevCls = sev === 'P0' ? 'bad' : sev === 'P1' ? 'warn' : 'mut';
      const loc = f.line != null ? `${f.file || ''}:${f.line}` : String(f.file || '');
      const r5 = vfRule5TagLabel(f.rule5_tag);
      const tri = vfTriageMeta(f.disposition);
      const appeal = f.appeal_ruling ? String(f.appeal_ruling).toLowerCase() : '';
      const fix = f.fix_status ? String(f.fix_status).toLowerCase() : '';
      const pills = [
        `<span class="pill ${sevCls}">${vfEsc(sev)}</span>`,
        f.judge_id ? `<span class="pill mut vf-mono">${vfEsc(f.judge_id)}</span>` : '',
        r5 ? `<span class="pill mut">${vfEsc(r5)}</span>` : '',
        tri ? `<span class="pill ${tri.cls}">${vfEsc(tri.label)}</span>` : '',
        appeal ? `<span class="pill ${appeal === 'uphold' ? 'ok' : 'bad'}">${appeal === 'uphold' ? 'Appeal Upheld' : 'Appeal Dismissed'}</span>` : '',
        fix ? `<span class="pill ${fix === 'resolved' ? 'ok' : 'bad'}">${fix === 'resolved' ? 'Resolved' : 'Still Open'}</span>` : ''
      ].filter(Boolean).join('');
      return `<div class="vf-council-finding"><div class="vf-proof-top">${pills}${loc ? `<code class="vf-mono vf-council-loc">${vfEsc(loc)}</code>` : ''}</div><div class="vf-proof-fact">${vfEsc(f.mechanism || '')}</div></div>`;
    }).join('');
    findingsHtml = `<details class="vf-mmd-details"><summary>Findings (${findings.length})</summary><div class="vf-council-findings">${items}</div></details>`;
  }

  return `<div class="vf-group"><div class="vf-group-title">Council Scorecard</div><div class="vf-council-card"><div class="vf-head"><div class="vf-head-title"><span class="vf-council-mean vf-mono">${vfEsc(meanText)} / 100</span><span class="pill ${verdict.cls}">${vfEsc(verdict.label)}</span><span class="pill ${hardGatesOk ? 'ok' : 'bad'}">${hardGatesOk ? 'Hard Gates Pass' : 'Hard Gates Fail'}</span></div><div class="vf-badges">${vfCommitPill(council.head_sha, headSha)}</div></div>${judgeRows ? `<div class="vf-council-judges">${judgeRows}</div>` : ''}${deltaHtml}${triageHtml}${findingsHtml}</div></div>`;
}

function vfJevPhaseLabel(phase) {
  const key = String(phase || '').toLowerCase();
  const map = { launch: 't=0 · Launch', spec: 't=spec · Spec', pr_triage: 't=pr · PR Triage' };
  return map[key] || key || 'Jev';
}

function vfCollectJevOverrides(launchPlan) {
  if (!launchPlan || typeof launchPlan !== 'object') return [];
  const fields = [
    'workflow_mode', 'proof_tier', 'needs_formal', 'needs_benchmark', 'review_gate',
    'needs_scouts', 'needs_visual_critic', 'needs_verify_pack_extension',
    'needs_exploratory_qa', 'multi_ticket_batch'
  ];
  const out = [];
  for (const key of fields) {
    if (launchPlan[`${key}_source`] === 'explicit_override') {
      out.push({ key, value: launchPlan[key] });
    }
  }
  return out;
}

function renderJevReceiptsGroup(jev) {
  if (!vfHasJevData(jev)) return '';
  const receipts = (Array.isArray(jev.receipts) ? jev.receipts : []).filter(Boolean);
  const overrides = vfCollectJevOverrides(jev.launch_plan);
  const overrideKeys = new Set(overrides.map(o => o.key));
  const totalLatency = receipts.reduce((sum, r) => sum + Number(r.latency_ms || 0), 0);
  const totalCost = receipts.reduce((sum, r) => sum + Number(r.cost_usd || 0), 0);

  const overrideHtml = overrides.length
    ? `<div class="vf-stats">${overrides.map(o => `<span class="pill warn">Override: ${vfEsc(o.key)} = ${vfEsc(String(o.value))}</span>`).join('')}</div>`
    : '';

  const rows = receipts.map(r => {
    const latency = Number(r.latency_ms || 0);
    const cost = Number(r.cost_usd || 0);
    const isFallback = Boolean(r.fallback_used);
    const decisions = r.decisions && typeof r.decisions === 'object' ? Object.entries(r.decisions) : [];
    const decHtml = decisions.length
      ? `<div class="vf-jev-decisions">${decisions.map(([k, d]) => {
          const st = d && d.status ? String(d.status).toLowerCase() : 'advisory';
          const decFallback = Boolean(isFallback || (d && d.fallback));
          const badgeCls = decFallback ? 'warn' : st === 'locked' ? 'ok' : 'acc';
          const badgeLabel = decFallback ? 'Fallback' : st === 'locked' ? 'Locked' : 'Advisory';
          const confNum = d && Number.isFinite(Number(d.confidence)) ? Math.round(Number(d.confidence) * 100) : null;
          const choice = d && d.choice != null ? String(d.choice) : '–';
          const ovPill = (String(r.phase || '').toLowerCase() === 'launch' && overrideKeys.has(k))
            ? '<span class="pill warn">Override</span>'
            : '';
          return `<div class="vf-jev-dec-row"><span class="vf-mono vf-jev-dec-key">${vfEsc(k)}</span><span class="vf-mono">${vfEsc(choice)}</span><span class="pill ${badgeCls}">${vfEsc(badgeLabel)}</span>${confNum != null ? `<span class="pill mut vf-mono">${confNum}%</span>` : ''}${ovPill}</div>`;
        }).join('')}</div>`
      : '';
    const reasonHtml = isFallback && r.fallback_reason
      ? `<div class="vf-dim">Fallback reason: ${vfEsc(r.fallback_reason)}</div>`
      : '';
    return `<div class="vf-jev-row"><div class="vf-head"><div class="vf-head-title"><span class="vf-mono">${vfEsc(vfJevPhaseLabel(r.phase))}</span><span class="pill ${isFallback ? 'warn' : 'ok'}">${isFallback ? 'Fallback' : 'Active'}</span>${r.model ? `<span class="vf-dim vf-mono">${vfEsc(r.model)}</span>` : ''}</div><div class="vf-badges"><span class="pill mut vf-mono">${vfEsc(`${latency} ms`)}</span><span class="pill mut vf-mono">${vfEsc(`$${cost.toFixed(5)}`)}</span></div></div>${reasonHtml}${decHtml}</div>`;
  }).join('');

  return `<div class="vf-group"><div class="vf-group-title">Jev Routing &amp; Classifier Receipts</div><div class="vf-jev-card"><div class="vf-head"><div class="vf-head-title"><span>TypeSafe Jev</span><span class="pill mut">${receipts.length} receipt${receipts.length === 1 ? '' : 's'}</span></div><div class="vf-badges"><span class="pill mut vf-mono">${vfEsc(`${totalLatency} ms`)}</span><span class="pill mut vf-mono">${vfEsc(`$${totalCost.toFixed(5)}`)}</span></div></div>${overrideHtml}${rows ? `<div class="vf-jev-list">${rows}</div>` : ''}</div></div>`;
}
