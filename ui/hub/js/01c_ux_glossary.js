// =========================================================
// PLAIN-ENGLISH UX GLOSSARY, LIVE NARRATOR & MECHANIC CARDS
// =========================================================
const PROOF_TIER_PRESETS = ['fast', 'standard', 'formal'];

function normalizeProofTier(tier) {
  const raw = String(tier || '').trim().toLowerCase();
  if (raw === 'fast' || raw === 'none') return 'fast';
  if (raw === 'formal') return 'formal';
  if (raw === 'standard' || raw === 'stateful' || raw === 'contract') return 'standard';
  return 'standard';
}

const PDD_TIER_GUIDE = {
  fast: {
    label: 'Fast',
    short: 'Fast',
    summary: 'Build check + independent review, no upfront spec lock.',
    bestFor: 'Docs, copy tweaks, styling polish, or small low-risk changes.'
  },
  standard: {
    label: 'Standard (Recommended)',
    short: 'Standard',
    summary: 'Locked specs + spec tests + Step-4 blast radius + auto-triggered packs & visual QA.',
    bestFor: 'Features, APIs, workflows, and UI + backend changes.'
  },
  formal: {
    label: 'Formal',
    short: 'Formal',
    summary: 'Adds TLA+/TLC + statechart formal model checking & falsification on top of Standard.',
    bestFor: 'State machines, concurrency, auth, billing, persistence, or high-stakes invariants.'
  }
};

const WORKFLOW_MODE_GUIDE = {
  standard: {
    label: 'Full Build (Spec → Build → QA → Review)',
    short: 'Full Build',
    summary: 'Complete team flow: locks specs first, builds in isolated branches, runs live QA & verification packs, then independent review.'
  },
  design_iteration: {
    label: 'Design & UI Iteration',
    short: 'Design Iteration',
    summary: 'Visual-first loop: tight Builder ↔ Visual Critic cycle with desktop/mobile light & dark screenshots plus an optional mid-run checkpoint for your feedback.'
  },
  quick_fix: {
    label: 'Focused Bug Fix',
    short: 'Quick Fix',
    summary: 'Reproduces the issue first, applies a minimal isolated fix, and verifies with automated checks and independent QA sign-off.'
  }
};

const ROLE_PLAIN_INFO = {
  advisor: { title: 'Advisor', doing: 'chatting with you and planning the work' },
  coordinator: { title: 'Team Lead', doing: 'coordinating the team and tracking quality gates' },
  'spec-author': { title: 'Spec Writer', doing: 'writing upfront rules across logic, APIs, and UI flows' },
  builder: { title: 'Builder', doing: 'writing code in an isolated copy of your project' },
  reviewer: { title: 'Code Reviewer', doing: 'reviewing specs, diffs, cross-file seams, and running checks' },
  qa: { title: 'QA Engineer', doing: 'running verification packs, live user flows, and blast-radius proofs' },
  'visual-critic': { title: 'Visual & UX Critic', doing: 'inspecting desktop & mobile screenshots in Chrome' },
  'formal-verifier': { title: 'Formal Verifier', doing: 'model-checking invariants with TLA+/TLC & statecharts' },
  mechanic: { title: 'Mechanic', doing: 'applying and verifying a quick surgical tweak' },
  helper: { title: 'Helper', doing: 'assisting with research and focused tasks' },
  scout: { title: 'Scout', doing: 'reading the code to answer one question, without changing anything' }
};

// Defensive fallback labels for historical runs referencing legacy verifier aliases.
const LEGACY_ROLE_FALLBACK = {
  'spec-challenger': { title: 'Code Reviewer (legacy)', short: 'Reviewer', doing: 'reviewing specs and invariants' },
  'seam-reviewer': { title: 'Code Reviewer (legacy)', short: 'Reviewer', doing: 'checking cross-file contracts and seams' },
  tester: { title: 'QA Engineer (legacy)', short: 'QA', doing: 'running behavioral and edge-case tests' },
  challenger: { title: 'QA Engineer (legacy)', short: 'QA', doing: 'probing edge cases and adversarial checks' }
};

function getPddGuide(tier) {
  return PDD_TIER_GUIDE[normalizeProofTier(tier)] || PDD_TIER_GUIDE.standard;
}

function getWorkflowGuide(mode) {
  return WORKFLOW_MODE_GUIDE[String(mode || 'standard').toLowerCase()] || WORKFLOW_MODE_GUIDE.standard;
}

function getRolePlainInfo(role) {
  const key = String(role || 'helper').toLowerCase().replace(/_/g, '-');
  return ROLE_PLAIN_INFO[key] || LEGACY_ROLE_FALLBACK[key] || { title: key, doing: 'working on the task' };
}

function translateActivityLine(member, act) {
  const info = getRolePlainInfo(member && member.role);
  if (!act || !act.summary) return `${info.title} is ${info.doing}…`;
  const raw = String(act.summary || '');
  const lower = raw.toLowerCase();
  if (lower.includes('run_visual_qa')) return `${info.title} is running live Chromium visual & click-through QA…`;
  if (lower.includes('run_verification_pack')) return `${info.title} is running live verification pack…`;
  if (lower.includes('run_formal_check')) return `${info.title} is running TLA+/TLC formal verification…`;
  if (lower.includes('run_check')) return `${info.title} is running build, lint, boundary & test checks…`;
  if (lower.includes('impact_scan')) return `${info.title} is scanning affected files and callers…`;
  if (lower.includes('pdd')) return `${info.title} is updating spec & verification records…`;
  if (lower.includes('post_message')) return `${info.title} posted an update to the team board.`;
  if (lower.includes('swarm')) return `${info.title} is organizing team members…`;
  const clean = raw.length > 110 ? `${raw.slice(0, 107)}…` : raw;
  return `${info.title}: ${clean}`;
}

function renderPddExplainerBox(tier, workflowMode) {
  const pdd = getPddGuide(tier);
  const wf = getWorkflowGuide(workflowMode);
  return `<div class="ux-mode-guide">
    <div class="ux-guide-row">
      <span class="ux-guide-k">Workflow · ${esc(wf.short)}</span>
      <span class="ux-guide-v">${esc(wf.summary)}</span>
    </div>
    <div class="ux-guide-row">
      <span class="ux-guide-k">Preset · ${esc(pdd.short)}</span>
      <span class="ux-guide-v">${esc(pdd.summary)} <em>Best for: ${esc(pdd.bestFor)}</em></span>
    </div>
  </div>`;
}

// Short plain names for the people on a run: "Team lead", "Builder 1", "Reviewer", "QA".
const ROLE_SHORT_NAME = {
  coordinator: 'Team lead',
  'spec-author': 'Spec writer',
  builder: 'Builder',
  reviewer: 'Reviewer',
  qa: 'QA',
  'visual-critic': 'Visual critic',
  'formal-verifier': 'Formal verifier',
  mechanic: 'Mechanic',
  helper: 'Helper',
  scout: 'Scout'
};
const SENDER_PLAIN_NAME = { coordinator: 'Team lead', owner: 'You', 'merge-queue': 'Merge queue', watchdog: 'Watchdog' };

// "Builder 2" when the run has several builders, "Reviewer" when it has one.
function plainMemberName(name, members) {
  const n = String(name || '');
  if (SENDER_PLAIN_NAME[n]) return SENDER_PLAIN_NAME[n];
  const list = Array.isArray(members) ? members : [];
  const me = list.find(m => m.name === n);
  if (!me) return n;
  // Numbered in natural name order, so builder-2 comes before builder-10.
  const same = list.filter(m => m.role === me.role)
    .sort((a, b) => a.name.localeCompare(b.name, undefined, { numeric: true }));
  const base = ROLE_SHORT_NAME[me.role] || (LEGACY_ROLE_FALLBACK[me.role] && LEGACY_ROLE_FALLBACK[me.role].short) || getRolePlainInfo(me.role).title;
  return same.length > 1 ? `${base} ${same.indexOf(me) + 1}` : base;
}

// A ticket's stages in order; the run view draws one step per stage before "done".
const RUN_STAGES = [
  { key: 'reading_code', label: 'Reading the code' },
  { key: 'writing_checks', label: 'Writing checks' },
  { key: 'building', label: 'Building' },
  { key: 'in_review', label: 'In review' },
  { key: 'merging', label: 'Adding to project' },
  { key: 'done', label: 'Done' }
];

// "under 1 min", "14 min", "1 h 05 min".
function plainDuration(secs) {
  const mins = Math.floor(Math.max(0, Number(secs) || 0) / 60);
  if (mins < 1) return 'under 1 min';
  if (mins < 60) return `${mins} min`;
  return `${Math.floor(mins / 60)} h ${String(mins % 60).padStart(2, '0')} min`;
}

function renderQualityGateCard(board, isDone) {
  const gate = board && board.completion_gate;
  const items = (board && Array.isArray(board.obligations) && board.obligations.length)
    ? board.obligations
    : (gate && Array.isArray(gate.obligations) && gate.obligations.length)
      ? gate.obligations
      : (gate && Array.isArray(gate.checks) && gate.checks.length)
        ? gate.checks
        : null;
  if (!items) return '';
  const map = {
    pass: { cls: 'ok', icon: '✓', label: 'Pass' },
    pending: { cls: 'acc', icon: '○', label: 'Pending' },
    stale: { cls: 'warn', icon: '↻', label: 'Stale' },
    failed: { cls: 'bad', icon: '✗', label: 'Failed' },
    not_required: { cls: 'mut', icon: '–', label: 'Not Required' }
  };
  const rows = items.map(c => {
    const st = map[String(c.status || 'pending').toLowerCase()] || map.pending;
    return `<div class="ux-gate-row">
      <span class="ux-gate-ic ${st.cls === 'acc' ? 'pend' : st.cls}">${st.icon}</span>
      <div class="ux-gate-txt">
        <strong>${esc(c.label)}</strong>
        <span>${esc(c.detail)}</span>
      </div>
      <span class="pill ${st.cls}">${st.label}</span>
    </div>`;
  }).join('');
  const overrideBanner = gate && gate.overridden && gate.override_reason
    ? `<div class="ux-override-note">Gate override recorded: ${esc(gate.override_reason)}</div>`
    : '';
  return `<div class="section-card">
    <div class="section-head">
      <span class="section-title">Verification Obligations</span>
      <span class="pill ${gate && gate.passed ? 'ok' : isDone ? 'ok' : 'acc'}">${gate && gate.passed ? 'All Met' : 'Enforced Before Finish'}</span>
    </div>
    <div class="ux-gate-list">${rows}</div>
    ${overrideBanner}
  </div>`;
}

function renderMechanicCard(run) {
  if (!run) return '';
  const st = String(run.status || 'failed');
  const badgeMap = {
    merged: { cls: 'ok', label: 'Verified & Merged' },
    reverted: { cls: 'mut', label: 'Reverted' },
    no_changes: { cls: 'mut', label: 'No Changes' },
    running: { cls: 'acc', label: 'Mechanic Working…' },
    check_failed: { cls: 'bad', label: 'Checks Failed · Repo Untouched' },
    scope_exceeded: { cls: 'warn', label: 'Too Large for Mechanic' },
    merge_conflict: { cls: 'warn', label: 'Merge Conflict · Repo Untouched' },
    failed: { cls: 'bad', label: 'Failed · Repo Untouched' }
  };
  const meta = badgeMap[st] || { cls: 'mut', label: st };
  const files = Array.isArray(run.files_changed) ? run.files_changed : [];
  const fileChips = files.length
    ? `<div class="mech-files">${files.map(f => `<span class="pill mut mono">${esc(f)}</span>`).join('')}</div>`
    : '';
  const deltaPill = (run.added_lines || run.removed_lines)
    ? `<span class="pill ok">+${Number(run.added_lines || 0)}</span> <span class="pill bad">−${Number(run.removed_lines || 0)}</span>`
    : '';
  const revertBtn = st === 'merged'
    ? `<button type="button" class="btn sm" data-revert-mechanic="${esc(run.id)}">Undo / Revert</button>`
    : '';
  const errLine = run.error ? `<div class="mech-err">${esc(run.error)}</div>` : '';
  return `<div class="card mechanic-card" data-mechanic-id="${esc(run.id)}">
    <div class="card-head">
      <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap">
        <span class="pill acc">Mechanic</span>
        <span class="card-title">${esc(run.title)}</span>
      </div>
      <span class="pill ${meta.cls}">${esc(meta.label)}</span>
    </div>
    ${run.summary ? `<div class="prose">${renderMarkdown(run.summary)}</div>` : ''}
    ${errLine}
    <div class="mech-meta-row">${deltaPill}${fileChips}</div>
    ${revertBtn ? `<div class="card-actions">${revertBtn}</div>` : ''}
  </div>`;
}
