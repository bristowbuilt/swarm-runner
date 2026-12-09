// =========================================================
// VERIFICATION PANEL & INLINE MERMAID STATECHART SVG
// =========================================================
var vfSvgSeq = 0;

function vfEsc(s) {
  if (typeof esc === 'function') return esc(s);
  return String(s == null ? '' : s)
    .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;').replace(/'/g, '&#39;');
}

function vfClip(str, max) {
  const s = String(str || '').replace(/\s+/g, ' ').trim();
  return s.length > max ? `${s.slice(0, Math.max(1, max - 1))}…` : s;
}

function vfWrapLines(label, maxChars) {
  const clean = String(label || '').replace(/\s+/g, ' ').trim();
  if (!clean) return [''];
  if (clean.length <= maxChars) return [clean];
  const sep = clean.indexOf('; ');
  if (sep > 0 && sep <= maxChars) return [clean.slice(0, sep), vfClip(clean.slice(sep + 2), maxChars)];
  const cut = clean.lastIndexOf(' ', maxChars);
  const idx = cut > Math.floor(maxChars / 2) ? cut : maxChars;
  return [clean.slice(0, idx).trim(), vfClip(clean.slice(idx).trim(), maxChars)];
}

function vfStateTone(id, label) {
  const txt = `${id} ${label}`.toLowerCase();
  if (/\b(breaks?|fail(?:ed|ure)?|error|violat\w*|deadlock|invalid|panic|corrupt|bad)\b/.test(txt)) return 'bad';
  if (/\b(pass(?:ed|ing)?|clean|ok|done|valid|safe|verified|committed|healthy)\b/.test(txt)) return 'ok';
  if (/\b(init|start|ready|active|running|open)\b/.test(txt)) return 'acc';
  return 'default';
}

function parseMermaidStatechart(chartMmd) {
  const lines = String(chartMmd || '').split(/\r?\n/);
  const nodes = new Map();
  const edges = [];
  let title = '';
  let inFrontmatter = false;
  let inNoteBlock = false;
  let seenContent = false;

  const ensureNode = (id, label) => {
    const key = String(id || '').trim();
    if (!key) return null;
    const prev = nodes.get(key);
    const lbl = label != null ? String(label).trim() : '';
    if (!prev) nodes.set(key, { id: key, label: lbl || key });
    else if (lbl) prev.label = lbl;
    return key;
  };

  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (!line) continue;
    if (line === '---') { inFrontmatter = !seenContent && !inFrontmatter; continue; }
    if (inFrontmatter) {
      const m = line.match(/^title\s*:\s*(.+)$/i);
      if (m && !title) title = m[1].trim().replace(/^["']|["']$/g, '');
      continue;
    }
    seenContent = true;
    if (inNoteBlock) { if (/^end\s+note\b/i.test(line)) inNoteBlock = false; continue; }
    if (line.startsWith('%%')) {
      const m = line.match(/^%%\s*(?:title|accTitle)\s*:\s*(.+)$/i);
      if (m && !title) title = m[1].trim();
      continue;
    }
    const tm = line.match(/^(?:title|accTitle)\s*:\s*(.+)$/i);
    if (tm) { if (!title) title = tm[1].trim(); continue; }
    if (/^(?:stateDiagram(?:-v2)?|direction|classDef|class|style|accDescr)\b/i.test(line) || line === '--' || line === '}') continue;
    if (/^note\b/i.test(line)) { if (!line.includes(':')) inNoteBlock = true; continue; }

    const em = line.match(/^(\[\*\]|[A-Za-z0-9_.\-/]+)\s*-->\s*(\[\*\]|[A-Za-z0-9_.\-/]+)(?:\s*:\s*(.+))?$/);
    if (em) {
      const from = em[1] === '[*]' ? '__start__' : em[1];
      const to = em[2] === '[*]' ? '__end__' : em[2];
      ensureNode(from, from === '__start__' ? 'Start' : null);
      ensureNode(to, to === '__end__' ? 'End' : null);
      edges.push({ from, to, label: (em[3] || '').trim() });
      continue;
    }
    const qm = line.match(/^state\s+"([^"]*)"\s+as\s+([A-Za-z0-9_.\-/]+)\s*(\{)?$/i);
    if (qm) { ensureNode(qm[2], qm[1]); continue; }
    const cm = line.match(/^state\s+([A-Za-z0-9_.\-/]+)\s*:\s*(.+)$/i);
    if (cm) { ensureNode(cm[1], cm[2]); continue; }
    const om = line.match(/^state\s+([A-Za-z0-9_.\-/]+)\s*\{$/i);
    if (om) { ensureNode(om[1], null); continue; }
    const dm = line.match(/^([A-Za-z0-9_.\-/]+)\s*:\s*(.+)$/);
    if (dm) ensureNode(dm[1], dm[2]);
  }
  return { title, nodes, edges };
}

function renderMermaidStatechartSvg(chartMmd) {
  const raw = String(chartMmd || '');
  const { title, nodes, edges } = parseMermaidStatechart(raw);
  if (nodes.size === 0 && edges.length === 0) {
    return `<pre class="vf-mmd-raw">${vfEsc(raw.trim())}</pre>`;
  }

  const ids = Array.from(nodes.keys());
  const adj = new Map(ids.map(id => [id, []]));
  const indeg = new Map(ids.map(id => [id, 0]));
  let hasSelfLoop = false;
  for (const e of edges) {
    if (e.from === e.to) { hasSelfLoop = true; continue; }
    adj.get(e.from).push(e.to);
    indeg.set(e.to, (indeg.get(e.to) || 0) + 1);
  }

  const depth = new Map();
  const bfsFrom = (starts, base) => {
    const q = [];
    for (const s of starts) if (!depth.has(s)) { depth.set(s, base); q.push(s); }
    for (let i = 0; i < q.length; i++) {
      const u = q[i];
      for (const v of adj.get(u) || []) if (!depth.has(v)) { depth.set(v, depth.get(u) + 1); q.push(v); }
    }
  };

  const roots = [];
  if (nodes.has('__start__')) roots.push('__start__');
  for (const id of ids) if (id !== '__start__' && id !== '__end__' && (indeg.get(id) || 0) === 0) roots.push(id);
  if (!roots.length && ids.length) roots.push(ids[0]);
  bfsFrom(roots, 0);
  for (const id of ids) if (!depth.has(id)) bfsFrom([id], depth.size ? Math.max(...depth.values()) + 1 : 0);
  if (nodes.has('__end__')) {
    const others = ids.filter(id => id !== '__end__').map(id => depth.get(id) || 0);
    depth.set('__end__', Math.max(depth.get('__end__') || 0, others.length ? Math.max(...others) + 1 : 0));
  }

  const byLayer = new Map();
  for (const id of ids) {
    const d = depth.get(id) || 0;
    if (!byLayer.has(d)) byLayer.set(d, []);
    byLayer.get(d).push(id);
  }
  const rows = [];
  Array.from(byLayer.keys()).sort((a, b) => a - b).forEach(l => {
    const list = byLayer.get(l);
    for (let i = 0; i < list.length; i += 4) rows.push(list.slice(i, i + 4));
  });

  const NODE_W = 166, NODE_H = 48, GAP_X = 44, GAP_Y = 58, PAD_X = 36, PAD_Y = 24;
  const TITLE_H = title ? 26 : 0;
  const rowW = r => r.length * NODE_W + Math.max(0, r.length - 1) * GAP_X;
  const svgW = Math.max(360, Math.max(NODE_W, ...rows.map(rowW)) + PAD_X * 2 + (hasSelfLoop ? 68 : 0));
  const svgH = Math.max(120, PAD_Y * 2 + TITLE_H + rows.length * NODE_H + Math.max(0, rows.length - 1) * GAP_Y);

  const pos = new Map();
  rows.forEach((row, rIdx) => {
    const startX = Math.round((svgW - rowW(row)) / 2);
    const y = PAD_Y + TITLE_H + rIdx * (NODE_H + GAP_Y);
    row.forEach((id, cIdx) => {
      const x = startX + cIdx * (NODE_W + GAP_X);
      const isPseudo = id === '__start__' || id === '__end__';
      pos.set(id, { row: rIdx, col: cIdx, x, y, w: NODE_W, h: NODE_H, cx: x + NODE_W / 2, cy: y + NODE_H / 2, r: isPseudo ? 10 : 0, isPseudo });
    });
  });

  vfSvgSeq += 1;
  const markerId = `vf-arr-${vfSvgSeq}`;
  const pairSeen = new Map();
  const edgeParts = [];
  const labelParts = [];

  for (const e of edges) {
    const a = pos.get(e.from);
    const b = pos.get(e.to);
    if (!a || !b) continue;
    const pk = `${e.from}->${e.to}`;
    const idx = pairSeen.get(pk) || 0;
    pairSeen.set(pk, idx + 1);
    const spread = idx === 0 ? 0 : (idx % 2 === 1 ? 1 : -1) * Math.ceil(idx / 2) * 22;

    let d = '', lx = 0, ly = 0;
    if (e.from === e.to) {
      const rx = a.isPseudo ? a.cx + a.r : a.x + a.w;
      const loopX = rx + 42 + idx * 16;
      d = `M ${rx} ${a.cy - 12} C ${loopX} ${a.cy - 34}, ${loopX} ${a.cy + 34}, ${rx} ${a.cy + 12}`;
      lx = loopX + 4; ly = a.cy;
    } else if (b.row > a.row) {
      const x1 = a.cx + spread * 0.4, y1 = a.isPseudo ? a.cy + a.r : a.y + a.h;
      const x2 = b.cx + spread * 0.4, y2 = b.isPseudo ? b.cy - b.r : b.y;
      const midY = (y1 + y2) / 2;
      d = `M ${x1} ${y1} C ${x1} ${midY}, ${x2} ${midY}, ${x2} ${y2}`;
      lx = (x1 + x2) / 2 + spread * 0.5; ly = midY;
    } else if (b.row === a.row) {
      const right = b.cx >= a.cx;
      const x1 = a.isPseudo ? a.cx + (right ? a.r : -a.r) : (right ? a.x + a.w : a.x);
      const x2 = b.isPseudo ? b.cx + (right ? -b.r : b.r) : (right ? b.x : b.x + b.w);
      const hop = Math.abs(b.col - a.col) > 1 || idx > 0;
      const arcY = hop ? a.cy - 34 - Math.abs(spread) : a.cy + (right ? -10 : 10);
      d = `M ${x1} ${a.cy} Q ${(x1 + x2) / 2} ${arcY}, ${x2} ${b.cy}`;
      lx = (x1 + x2) / 2; ly = hop ? arcY + 12 : (a.cy + arcY) / 2;
    } else {
      const rightSide = a.cx >= svgW / 2;
      const x1 = a.isPseudo ? a.cx + (rightSide ? a.r : -a.r) : (rightSide ? a.x + a.w : a.x);
      const x2 = b.isPseudo ? b.cx + (rightSide ? b.r : -b.r) : (rightSide ? b.x + b.w : b.x);
      const ctrlX = rightSide ? Math.max(x1, x2) + 46 + Math.abs(spread) : Math.min(x1, x2) - 46 - Math.abs(spread);
      d = `M ${x1} ${a.cy} C ${ctrlX} ${a.cy}, ${ctrlX} ${b.cy}, ${x2} ${b.cy}`;
      lx = ctrlX * 0.75 + ((x1 + x2) / 2) * 0.25; ly = (a.cy + b.cy) / 2;
    }

    edgeParts.push(`<path class="vf-edge" d="${d}" fill="none" stroke="var(--mut)" stroke-width="1.5" marker-end="url(#${markerId})"></path>`);
    if (e.label) {
      const shortLbl = vfClip(e.label, 22);
      const pillW = Math.min(148, Math.max(34, shortLbl.length * 6.5 + 12));
      labelParts.push(`<g class="vf-edge-tag"><title>${vfEsc(e.label)}</title><rect class="vf-edge-bg" x="${Math.round(lx - pillW / 2)}" y="${Math.round(ly - 9)}" width="${Math.round(pillW)}" height="18" rx="6"></rect><text class="vf-edge-lbl" x="${Math.round(lx)}" y="${Math.round(ly + 3.5)}" text-anchor="middle">${vfEsc(shortLbl)}</text></g>`);
    }
  }

  const nodeParts = ids.map(id => {
    const p = pos.get(id);
    const node = nodes.get(id);
    if (id === '__start__') return `<g class="vf-node vf-start"><title>Initial state</title><circle cx="${p.cx}" cy="${p.cy}" r="9" fill="var(--acc)"></circle></g>`;
    if (id === '__end__') return `<g class="vf-node vf-end"><title>Terminal state</title><circle cx="${p.cx}" cy="${p.cy}" r="10" fill="none" stroke="var(--fg)" stroke-width="2"></circle><circle cx="${p.cx}" cy="${p.cy}" r="5.5" fill="var(--fg)"></circle></g>`;
    const tone = vfStateTone(id, node.label);
    const fill = tone === 'bad' ? 'var(--bad-soft)' : tone === 'ok' ? 'var(--ok-soft)' : tone === 'acc' ? 'var(--acc-soft)' : 'var(--card-alt)';
    const stroke = tone === 'bad' ? 'var(--bad)' : tone === 'ok' ? 'var(--ok)' : tone === 'acc' ? 'var(--acc)' : 'var(--bd-strong)';
    const textFill = tone === 'bad' ? 'var(--bad)' : tone === 'ok' ? 'var(--ok)' : 'var(--fg)';
    const wrapped = vfWrapLines(node.label, 21);
    const textHtml = wrapped.length === 1
      ? `<text class="vf-node-lbl" x="${p.cx}" y="${p.cy + 4}" text-anchor="middle" fill="${textFill}">${vfEsc(wrapped[0])}</text>`
      : `<text class="vf-node-lbl" x="${p.cx}" y="${p.cy - 3}" text-anchor="middle" fill="${textFill}">${vfEsc(wrapped[0])}</text><text class="vf-node-lbl" x="${p.cx}" y="${p.cy + 12}" text-anchor="middle" fill="${textFill}">${vfEsc(wrapped[1])}</text>`;
    return `<g class="vf-node vf-tone-${tone}" data-state-id="${vfEsc(id)}"><title>${vfEsc(node.label)}</title><rect x="${p.x}" y="${p.y}" width="${p.w}" height="${p.h}" rx="10" ry="10" fill="${fill}" stroke="${stroke}" stroke-width="1.5"></rect>${textHtml}</g>`;
  });

  const titlePart = title ? `<text class="vf-svg-title" x="${Math.round(svgW / 2)}" y="${PAD_Y + 6}" text-anchor="middle">${vfEsc(vfClip(title, 64))}</text>` : '';
  const ariaLabel = title ? `Statechart: ${title} (${ids.length} states, ${edges.length} transitions)` : `Formal statechart (${ids.length} states, ${edges.length} transitions)`;
  return `<svg class="vf-svg" viewBox="0 0 ${svgW} ${svgH}" role="img" aria-label="${vfEsc(ariaLabel)}"><defs><marker id="${markerId}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M 0 1 L 10 5 L 0 9 z" fill="var(--mut)"></path></marker></defs>${titlePart}${edgeParts.join('')}${nodeParts.join('')}${labelParts.join('')}</svg>`;
}

function vfPickArray(primary, fallback) {
  if (Array.isArray(primary) && primary.length) return primary;
  if (Array.isArray(fallback) && fallback.length) return fallback;
  return [];
}

function vfCollectSafetyProofs(board) {
  if (!board) return [];
  if (Array.isArray(board.safety_proofs) && board.safety_proofs.length) return board.safety_proofs;
  const signoffs = vfPickArray(board.qa_sign_offs, board.verification && board.verification.qa_sign_offs);
  const out = [];
  for (const s of signoffs) {
    if (!s || !Array.isArray(s.safety_proofs)) continue;
    for (const p of s.safety_proofs) if (p) out.push({ ...p, verifier: p.verifier || s.verifier || '' });
  }
  return out;
}

function renderFormalChecksGroup(runs) {
  const cards = runs.map(run => {
    const errors = Number(run.errors || 0);
    const distinctStates = Number(run.distinct_states || 0);
    const falsified = Boolean(run.falsified);
    const mmd = String(run.chart_mmd || '').trim();
    const passed = errors === 0 && distinctStates > 0 && falsified && Boolean(mmd);
    const sha = String(run.sync_commit_sha || run.head_sha || '').trim().slice(0, 8);
    const traceHtml = run.falsification_detail
      ? `<div class="vf-trace-box"><div class="vf-trace-label">Falsification Counterexample</div><pre class="vf-mmd-raw">${vfEsc(run.falsification_detail)}</pre></div>`
      : '';
    const svgHtml = mmd ? `<div class="vf-svg-wrap">${renderMermaidStatechartSvg(mmd)}</div>` : '';
    const rawHtml = mmd
      ? `<details class="vf-mmd-details"><summary>Mermaid source${run.chart_mmd_path ? ` · ${vfEsc(run.chart_mmd_path)}` : ''}</summary><div class="vf-mmd-actions"><button type="button" class="btn sm" data-copy-mmd="${vfEsc(mmd)}">Copy Mermaid</button></div><pre class="vf-mmd-raw">${vfEsc(mmd)}</pre></details>`
      : '';
    return `<div class="vf-subcard">
      <div class="vf-head">
        <div class="vf-head-title"><span class="vf-mono">${vfEsc(run.spec_path || 'TLA+ Spec')}</span>${run.cfg_path ? `<span class="vf-dim">${vfEsc(run.cfg_path)}</span>` : ''}</div>
        <div class="vf-badges"><span class="pill ${falsified ? 'ok' : 'warn'}">${falsified ? 'Falsified' : 'Unfalsified'}</span><span class="pill ${passed ? 'ok' : 'bad'}">${passed ? 'Passed' : 'Failed'}</span></div>
      </div>
      <div class="vf-stats">
        <span class="pill mut">${Number(run.distinct_states || 0)} distinct</span>
        <span class="pill mut">${Number(run.states_generated || 0)} generated</span>
        <span class="pill mut">${Number(run.arrow_count || 0)} arrows</span>
        <span class="pill ${errors === 0 ? 'ok' : 'bad'}">${errors} errors</span>
        ${sha ? `<span class="pill mut">${vfEsc(sha)}</span>` : ''}
      </div>
      ${traceHtml}${svgHtml}${rawHtml}
    </div>`;
  }).join('');
  return `<div class="vf-group"><div class="vf-group-title">Formal Verification &amp; Statecharts</div>${cards}</div>`;
}

function renderSafetyProofsGroup(proofs) {
  const rows = proofs.map(p => {
    const ok = Number(p.exit_code) === 0;
    const who = p.verifier ? `<span class="pill mut">@${vfEsc(p.verifier)}</span>` : '';
    return `<div class="vf-proof-row">
      <div class="vf-proof-top"><span class="pill acc">Step ${Number(p.proof_step || 4)}</span><strong class="vf-proof-surface">${vfEsc(p.surface || '')}</strong><span class="pill ${ok ? 'ok' : 'bad'}">exit ${vfEsc(p.exit_code)}</span>${who}</div>
      <div class="vf-proof-fact">${vfEsc(p.safety_fact || '')}</div>
      <div class="vf-proof-cmd"><code>${vfEsc(p.command || '')}</code></div>
      <div class="vf-proof-obs">${vfEsc(p.observed || '')}</div>
    </div>`;
  }).join('');
  return `<div class="vf-group"><div class="vf-group-title">Step-4 Blast-Radius Safety Proofs</div><div class="vf-proof-table">${rows}</div></div>`;
}

function renderVerificationPacksGroup(packs) {
  const cards = packs.map(pack => {
    const leaked = Number(pack.leaked_processes || 0);
    const features = Array.isArray(pack.features) ? pack.features : [];
    const featHtml = features.length
      ? `<div class="vf-feature-list">${features.map(f => `<div class="vf-feature-row"><span class="vf-mono">${vfEsc(f.id || '')}</span><span class="pill ${f.passed ? 'ok' : 'bad'}">${f.passed ? 'Pass' : 'Fail'}</span><span class="pill mut">${Number(f.checks || 0)} checks</span>${f.detail ? `<span class="vf-feature-detail">${vfEsc(f.detail)}</span>` : ''}</div>`).join('')}</div>`
      : '';
    return `<div class="vf-pack-card">
      <div class="vf-head">
        <div class="vf-head-title"><span class="vf-mono">${vfEsc(pack.pack_name || 'pack')}</span><span class="pill mut">${vfEsc(pack.target || 'all')}</span></div>
        <span class="pill ${pack.passed ? 'ok' : 'bad'}">${pack.passed ? 'Passed' : 'Failed'}</span>
      </div>
      <div class="vf-stats">
        <span class="pill ${pack.doctor_passed ? 'ok' : 'bad'}">${pack.doctor_passed ? 'Doctor OK' : 'Doctor Failed'}</span>
        <span class="pill ${pack.teardown_clean ? 'ok' : 'bad'}">${pack.teardown_clean ? 'Teardown Clean' : 'Teardown Dirty'}</span>
        <span class="pill ${pack.git_clean ? 'ok' : 'bad'}">${pack.git_clean ? 'Git Clean' : 'Git Dirty'}</span>
        <span class="pill ${leaked === 0 ? 'ok' : 'bad'}">${leaked} Leaked Processes</span>
      </div>
      ${pack.evidence_dir ? `<div class="vf-dim">Evidence: <code class="vf-mono">${vfEsc(pack.evidence_dir)}</code></div>` : ''}
      ${featHtml}
    </div>`;
  }).join('');
  return `<div class="vf-group"><div class="vf-group-title">Persistent Verification Packs</div>${cards}</div>`;
}

function renderVerificationSection(board) {
  if (!board) return '';
  const formalChecks = vfPickArray(board.formal_checks, board.verification && board.verification.formal_checks);
  const safetyProofs = vfCollectSafetyProofs(board);
  const packs = vfPickArray(board.verification_packs, board.verification && board.verification.verification_packs);
  if (!formalChecks.length && !safetyProofs.length && !packs.length) return '';

  const parts = [
    formalChecks.length ? renderFormalChecksGroup(formalChecks) : '',
    safetyProofs.length ? renderSafetyProofsGroup(safetyProofs) : '',
    packs.length ? renderVerificationPacksGroup(packs) : ''
  ].join('');
  return `<div class="section-card vf-card" data-vf-panel="1"><div class="section-head"><span class="section-title">Verification &amp; Formal Proofs</span><div class="vf-badges">${formalChecks.length ? `<span class="pill acc">${formalChecks.length} formal</span>` : ''}${safetyProofs.length ? `<span class="pill mut">${safetyProofs.length} safety</span>` : ''}${packs.length ? `<span class="pill mut">${packs.length} pack${packs.length === 1 ? '' : 's'}</span>` : ''}</div></div>${parts}</div>`;
}

function bindVerificationPanelEvents(root) {
  if (!root || typeof root.addEventListener !== 'function' || root.__vfBound) return;
  root.__vfBound = true;
  root.addEventListener('click', async e => {
    const btn = e && e.target && typeof e.target.closest === 'function' ? e.target.closest('[data-copy-mmd]') : null;
    if (!btn) return;
    const mmd = btn.getAttribute ? btn.getAttribute('data-copy-mmd') : (btn.dataset && btn.dataset.copyMmd);
    if (!mmd) return;
    let copied = false;
    try {
      if (typeof navigator !== 'undefined' && navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
        await navigator.clipboard.writeText(mmd);
        copied = true;
      }
    } catch (_) {}
    if (!copied && typeof document !== 'undefined' && document.body && typeof document.createElement === 'function') {
      try {
        const ta = document.createElement('textarea');
        ta.value = mmd;
        document.body.appendChild(ta);
        if (typeof ta.select === 'function') ta.select();
        if (typeof document.execCommand === 'function') copied = document.execCommand('copy');
        ta.remove();
      } catch (_) {}
    }
    if (!copied) return;
    const prev = btn.textContent;
    btn.textContent = 'Copied';
    if (typeof toast === 'function') toast('Mermaid statechart copied');
    if (typeof setTimeout === 'function') setTimeout(() => { if (btn.textContent === 'Copied') btn.textContent = prev || 'Copy Mermaid'; }, 1600);
  });
}

if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') bindVerificationPanelEvents(document);
