// =========================================================
// UNIFIED VERIFICATION PANEL: OBLIGATIONS & PROOF LEDGER
// =========================================================
var vfSvgSeq = 0;

function vfEsc(s) {
  if (typeof esc === 'function') return esc(s);
  return String(s == null ? '' : s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;').replace(/'/g, '&#39;');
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
  const nodes = new Map(), edges = [];
  let title = '', inFrontmatter = false, inNoteBlock = false, seenContent = false;
  const ensureNode = (id, label) => {
    const key = String(id || '').trim();
    if (!key) return null;
    const prev = nodes.get(key), lbl = label != null ? String(label).trim() : '';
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
    if (line.startsWith('%%')) { const m = line.match(/^%%\s*(?:title|accTitle)\s*:\s*(.+)$/i); if (m && !title) title = m[1].trim(); continue; }
    const tm = line.match(/^(?:title|accTitle)\s*:\s*(.+)$/i);
    if (tm) { if (!title) title = tm[1].trim(); continue; }
    if (/^(?:stateDiagram(?:-v2)?|direction|classDef|class|style|accDescr)\b/i.test(line) || line === '--' || line === '}') continue;
    if (/^note\b/i.test(line)) { if (!line.includes(':')) inNoteBlock = true; continue; }
    const em = line.match(/^(\[\*\]|[A-Za-z0-9_.\-/]+)\s*-->\s*(\[\*\]|[A-Za-z0-9_.\-/]+)(?:\s*:\s*(.+))?$/);
    if (em) {
      const from = em[1] === '[*]' ? '__start__' : em[1], to = em[2] === '[*]' ? '__end__' : em[2];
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
  if (nodes.size === 0 && edges.length === 0) return `<pre class="vf-mmd-raw">${vfEsc(raw.trim())}</pre>`;

  const ids = Array.from(nodes.keys());
  const adj = new Map(ids.map(id => [id, []])), indeg = new Map(ids.map(id => [id, 0]));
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

  const NODE_W = 166, NODE_H = 48, GAP_X = 44, GAP_Y = 58, PAD_X = 36, PAD_Y = 24, TITLE_H = title ? 26 : 0;
  const rowW = r => r.length * NODE_W + Math.max(0, r.length - 1) * GAP_X;
  const svgW = Math.max(360, Math.max(NODE_W, ...rows.map(rowW)) + PAD_X * 2 + (hasSelfLoop ? 68 : 0));
  const svgH = Math.max(120, PAD_Y * 2 + TITLE_H + rows.length * NODE_H + Math.max(0, rows.length - 1) * GAP_Y);
  const pos = new Map();
  rows.forEach((row, rIdx) => {
    const startX = Math.round((svgW - rowW(row)) / 2), y = PAD_Y + TITLE_H + rIdx * (NODE_H + GAP_Y);
    row.forEach((id, cIdx) => {
      const x = startX + cIdx * (NODE_W + GAP_X), isPseudo = id === '__start__' || id === '__end__';
      pos.set(id, { row: rIdx, col: cIdx, x, y, w: NODE_W, h: NODE_H, cx: x + NODE_W / 2, cy: y + NODE_H / 2, r: isPseudo ? 10 : 0, isPseudo });
    });
  });

  vfSvgSeq += 1;
  const markerId = `vf-arr-${vfSvgSeq}`, pairSeen = new Map(), edgeParts = [], labelParts = [];
  for (const e of edges) {
    const a = pos.get(e.from), b = pos.get(e.to);
    if (!a || !b) continue;
    const pk = `${e.from}->${e.to}`, idx = pairSeen.get(pk) || 0;
    pairSeen.set(pk, idx + 1);
    const spread = idx === 0 ? 0 : (idx % 2 === 1 ? 1 : -1) * Math.ceil(idx / 2) * 22;
    let d = '', lx = 0, ly = 0;
    if (e.from === e.to) {
      const rx = a.isPseudo ? a.cx + a.r : a.x + a.w, loopX = rx + 42 + idx * 16;
      d = `M ${rx} ${a.cy - 12} C ${loopX} ${a.cy - 34}, ${loopX} ${a.cy + 34}, ${rx} ${a.cy + 12}`;
      lx = loopX + 4; ly = a.cy;
    } else if (b.row > a.row) {
      const x1 = a.cx + spread * 0.4, y1 = a.isPseudo ? a.cy + a.r : a.y + a.h;
      const x2 = b.cx + spread * 0.4, y2 = b.isPseudo ? b.cy - b.r : b.y, midY = (y1 + y2) / 2;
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
      const shortLbl = vfClip(e.label, 22), pillW = Math.min(148, Math.max(34, shortLbl.length * 6.5 + 12));
      labelParts.push(`<g class="vf-edge-tag"><title>${vfEsc(e.label)}</title><rect class="vf-edge-bg" x="${Math.round(lx - pillW / 2)}" y="${Math.round(ly - 9)}" width="${Math.round(pillW)}" height="18" rx="6"></rect><text class="vf-edge-lbl" x="${Math.round(lx)}" y="${Math.round(ly + 3.5)}" text-anchor="middle">${vfEsc(shortLbl)}</text></g>`);
    }
  }
  const nodeParts = ids.map(id => {
    const p = pos.get(id), node = nodes.get(id);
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

const VF_OB_STATUS = {
  pass: { label: 'Pass', cls: 'ok', icon: '✓' },
  pending: { label: 'Pending', cls: 'acc', icon: '○' },
  stale: { label: 'Stale', cls: 'warn', icon: '↻' },
  failed: { label: 'Failed', cls: 'bad', icon: '✗' },
  not_required: { label: 'Not Required', cls: 'mut', icon: '–' }
};
const VF_PROOF_KIND_LABEL = { full_check: 'Full Check', spec_tests: 'Spec Tests', mutation_check: 'Mutation', benchmark: 'Benchmark', review_sign_off: 'Review Sign-Off' };

function vfFmtNum(v) {
  const n = Number(v);
  if (!Number.isFinite(n)) return '–';
  const abs = Math.abs(n);
  if (abs === 0) return '0';
  if (abs >= 1000) return n.toFixed(1).replace(/\.0$/, '');
  if (abs >= 10) return n.toFixed(2).replace(/\.?0+$/, '');
  return n.toFixed(3).replace(/\.?0+$/, '');
}

function vfPickArray(primary, fallback) {
  return (Array.isArray(primary) && primary.length) ? primary : (Array.isArray(fallback) && fallback.length) ? fallback : [];
}
function vfShortSha(sha) { return String(sha || '').trim().slice(0, 8); }
function vfShaMatchesHead(sha, headSha) {
  const s = String(sha || '').trim(), h = String(headSha || '').trim();
  return !s || !h || h.startsWith(s) || s.startsWith(h);
}
function vfFormalRunPassed(run) {
  return Boolean(run && Number(run.errors || 0) === 0 && Number(run.distinct_states || 0) > 0 && run.falsified && String(run.chart_mmd || '').trim());
}
function vfRunnerPill(runner, role) {
  const who = String(runner || '').trim(), r = String(role || '').trim();
  if (!who && !r) return '';
  return `<span class="pill mut vf-mono">${vfEsc(who ? `@${who}${r ? ` · ${r}` : ''}` : r)}</span>`;
}
function vfCommitPill(sha, headSha) {
  const short = vfShortSha(sha);
  if (!short) return '';
  const stale = Boolean(headSha && !vfShaMatchesHead(sha, headSha));
  return `<span class="pill ${stale ? 'warn' : 'mut'} vf-mono" title="${vfEsc(stale ? `Anchored at ${sha} (HEAD is ${vfShortSha(headSha)})` : `Commit ${sha}`)}">${vfEsc(short)}${stale ? ' stale' : ''}</span>`;
}

function vfCollectLegacySafetyProofs(board) {
  if (!board) return [];
  if (Array.isArray(board.safety_proofs) && board.safety_proofs.length) return board.safety_proofs;
  const signoffs = vfPickArray(board.qa_sign_offs, board.verification && board.verification.qa_sign_offs);
  const out = [];
  for (const s of signoffs) {
    if (!s || !Array.isArray(s.safety_proofs)) continue;
    for (const p of s.safety_proofs) if (p) out.push({ ...p, verifier: p.verifier || s.verifier || '', role: p.role || s.role || '', commit_sha: p.commit_sha || s.commit_sha || '' });
  }
  return out;
}

function vfCollectUnifiedProofs(board) {
  const out = vfPickArray(board.proofs, board.verification && board.verification.proofs).filter(Boolean).slice();
  const hasKind = k => out.some(r => r && r.kind === k);
  if (!hasKind('formal_model')) {
    for (const run of vfPickArray(board.formal_checks, board.verification && board.verification.formal_checks)) {
      if (run) out.push({ kind: 'formal_model', commit_sha: run.sync_commit_sha || run.head_sha || null, runner: run.runner || '', runner_role: 'formal-verifier', passed: vfFormalRunPassed(run), summary: run.spec_path || 'Formal model check', detail: { type: 'formal_model', run } });
    }
  }
  if (!hasKind('blast_radius')) {
    const sps = vfCollectLegacySafetyProofs(board);
    if (sps.length) {
      const f = sps[0] || {};
      out.push({ kind: 'blast_radius', commit_sha: f.commit_sha || null, runner: f.verifier || '', runner_role: f.role || 'qa', passed: sps.some(p => Number(p.proof_step || 4) === 4 && Number(p.exit_code) === 0), summary: `${sps.length} blast-radius proof${sps.length === 1 ? '' : 's'}`, detail: { type: 'blast_radius', proofs: sps } });
    }
  }
  if (!hasKind('verification_pack')) {
    for (const run of vfPickArray(board.verification_packs, board.verification && board.verification.verification_packs)) {
      if (run) out.push({ kind: 'verification_pack', commit_sha: run.head_sha || null, runner: run.runner || '', runner_role: 'qa', passed: Boolean(run.passed), summary: run.summary || run.pack_name || 'Verification pack', detail: { type: 'verification_pack', run } });
    }
  }
  if (!hasKind('benchmark')) {
    for (const run of vfPickArray(board.benchmarks, board.verification && board.verification.benchmarks)) {
      if (run) out.push({ kind: 'benchmark', commit_sha: run.head_sha || null, runner: run.runner || '', runner_role: 'qa', passed: Boolean(run.passed), summary: run.summary || run.bench_name || 'Benchmark run', recorded_at_utc: run.recorded_at_utc || '', detail: { type: 'benchmark', run } });
    }
  }
  return out;
}

function vfCollectPostScreenshots(board, opts) {
  const posts = Array.isArray(board && board.posts) ? board.posts : [];
  const repoId = opts && opts.repoId ? String(opts.repoId) : '', runId = opts && opts.runId ? String(opts.runId) : '';
  const shots = [];
  for (const p of posts) {
    ((p && p.signals && Array.isArray(p.signals.screenshots)) ? p.signals.screenshots : []).forEach((s, idx) => {
      if (!s) return;
      const url = (repoId && runId && p.seq != null) ? `/runs/${encodeURIComponent(repoId)}/${encodeURIComponent(runId)}/api/screenshot/${encodeURIComponent(p.seq)}/${idx}` : '';
      shots.push({ url, path: String(s.path || ''), caption: String(s.caption || s.path || 'Screenshot'), seq: p.seq, sender: p.sender || '' });
    });
  }
  return shots;
}

function renderObligationsGroup(obligations, headSha, gate) {
  const rows = obligations.map(ob => {
    const stKey = String(ob.status || 'pending').toLowerCase(), st = VF_OB_STATUS[stKey] || VF_OB_STATUS.pending;
    const triggerHtml = ob.trigger_reason ? `<span class="vf-ob-trigger">${vfEsc(ob.trigger_reason)}</span>` : '';
    const meta = [vfRunnerPill(ob.runner, ob.runner_role), vfCommitPill(ob.commit_sha, headSha)].filter(Boolean).join('');
    return `<div class="vf-ob-row st-${vfEsc(stKey)}"><span class="vf-ob-ic ${st.cls}">${st.icon}</span><div class="vf-ob-body"><div class="vf-ob-top"><strong>${vfEsc(ob.label || ob.id || 'Obligation')}</strong>${triggerHtml}</div>${ob.detail ? `<div class="vf-ob-detail">${vfEsc(ob.detail)}</div>` : ''}${meta ? `<div class="vf-ob-meta">${meta}</div>` : ''}</div><span class="pill ${st.cls}">${vfEsc(st.label)}</span></div>`;
  }).join('');
  const overrideHtml = gate && gate.overridden && gate.override_reason ? `<div class="ux-override-note">Gate override recorded: ${vfEsc(gate.override_reason)}</div>` : '';
  return `<div class="vf-group"><div class="vf-group-title">Obligations</div><div class="vf-ob-list">${rows}</div>${overrideHtml}</div>`;
}

function renderFormalProofsGroup(records, headSha) {
  const cards = records.map(rec => {
    const run = (rec.detail && rec.detail.run) || rec;
    const errors = Number(run.errors || 0), falsified = Boolean(run.falsified), mmd = String(run.chart_mmd || '').trim();
    const passed = vfFormalRunPassed(run), sha = run.sync_commit_sha || run.head_sha || rec.commit_sha || '', runner = run.runner || rec.runner || '';
    const traceHtml = run.falsification_detail ? `<div class="vf-trace-box"><div class="vf-trace-label">Falsification Counterexample</div><pre class="vf-mmd-raw">${vfEsc(run.falsification_detail)}</pre></div>` : '';
    const svgHtml = mmd ? `<div class="vf-svg-wrap">${renderMermaidStatechartSvg(mmd)}</div>` : '';
    const reportMd = String(run.report_md || '').trim();
    const reportHtml = reportMd
      ? `<details class="vf-mmd-details"><summary>Formal report${run.report_path ? ` · ${vfEsc(run.report_path)}` : ' · report.md'}</summary><div class="vf-report-body">${typeof renderMarkdown === 'function' ? `<div class="prose">${renderMarkdown(reportMd)}</div>` : `<pre class="vf-mmd-raw">${vfEsc(reportMd)}</pre>`}</div></details>`
      : (run.report_path ? `<div class="vf-dim">Report: <code class="vf-mono">${vfEsc(run.report_path)}</code></div>` : '');
    const rawHtml = mmd ? `<details class="vf-mmd-details"><summary>Mermaid source${run.chart_mmd_path ? ` · ${vfEsc(run.chart_mmd_path)}` : ''}</summary><div class="vf-mmd-actions"><button type="button" class="btn sm" data-copy-mmd="${vfEsc(mmd)}">Copy Mermaid</button></div><pre class="vf-mmd-raw">${vfEsc(mmd)}</pre></details>` : '';
    return `<div class="vf-subcard"><div class="vf-head"><div class="vf-head-title"><span class="vf-mono">${vfEsc(run.spec_path || 'TLA+ Spec')}</span>${run.cfg_path ? `<span class="vf-dim">${vfEsc(run.cfg_path)}</span>` : ''}</div><div class="vf-badges"><span class="pill ${falsified ? 'ok' : 'warn'}">${falsified ? 'Falsified' : 'Unfalsified'}</span><span class="pill ${passed ? 'ok' : 'bad'}">${passed ? 'Passed' : 'Failed'}</span></div></div><div class="vf-stats"><span class="pill mut">${Number(run.distinct_states || 0)} distinct</span><span class="pill mut">${Number(run.states_generated || 0)} generated</span><span class="pill mut">${Number(run.arrow_count || 0)} arrows</span><span class="pill ${errors === 0 ? 'ok' : 'bad'}">${errors} errors</span>${vfRunnerPill(runner, rec.runner_role)}${vfCommitPill(sha, headSha)}</div>${traceHtml}${svgHtml}${reportHtml}${rawHtml}</div>`;
  }).join('');
  return `<div class="vf-group"><div class="vf-group-title">Formal Verification &amp; Statecharts</div>${cards}</div>`;
}

function renderBlastRadiusGroup(records, headSha) {
  const rows = [];
  for (const rec of records) {
    for (const p of ((rec.detail && Array.isArray(rec.detail.proofs)) ? rec.detail.proofs : [])) {
      if (!p) continue;
      const ok = Number(p.exit_code) === 0;
      rows.push(`<div class="vf-proof-row"><div class="vf-proof-top"><span class="pill acc">Step ${Number(p.proof_step || 4)}</span><strong class="vf-proof-surface">${vfEsc(p.surface || '')}</strong><span class="pill ${ok ? 'ok' : 'bad'}">exit ${vfEsc(p.exit_code)}</span>${vfRunnerPill(p.verifier || rec.runner, p.role || rec.runner_role)}${vfCommitPill(p.commit_sha || rec.commit_sha, headSha)}</div><div class="vf-proof-fact">${vfEsc(p.safety_fact || '')}</div><div class="vf-proof-cmd"><code>${vfEsc(p.command || '')}</code></div><div class="vf-proof-obs">${vfEsc(p.observed || '')}</div></div>`);
    }
  }
  return rows.length ? `<div class="vf-group"><div class="vf-group-title">Step-4 Blast-Radius Safety Proofs</div><div class="vf-proof-table">${rows.join('')}</div></div>` : '';
}

function renderPackProofsGroup(records, headSha) {
  const cards = records.map(rec => {
    const pack = (rec.detail && rec.detail.run) || rec, leaked = Number(pack.leaked_processes || 0);
    const items = Array.isArray(pack.features) && pack.features.length ? pack.features : (Array.isArray(pack.steps) ? pack.steps : []);
    const itemsHtml = items.length ? `<div class="vf-feature-list">${items.map(f => `<div class="vf-feature-row"><span class="vf-mono">${vfEsc(f.id || f.name || f.slug || '')}</span><span class="pill ${f.passed ? 'ok' : 'bad'}">${f.passed ? 'Pass' : 'Fail'}</span><span class="pill mut">${Number(f.checks || 0)} checks</span>${f.detail ? `<span class="vf-feature-detail">${vfEsc(f.detail)}</span>` : ''}</div>`).join('')}</div>` : '';
    return `<div class="vf-pack-card"><div class="vf-head"><div class="vf-head-title"><span class="vf-mono">${vfEsc(pack.pack_name || 'pack')}</span><span class="pill mut">${vfEsc(pack.target || 'all')}</span></div><span class="pill ${pack.passed ? 'ok' : 'bad'}">${pack.passed ? 'Passed' : 'Failed'}</span></div><div class="vf-stats"><span class="pill ${pack.doctor_passed ? 'ok' : 'bad'}">${pack.doctor_passed ? 'Doctor OK' : 'Doctor Failed'}</span><span class="pill ${pack.teardown_clean ? 'ok' : 'bad'}">${pack.teardown_clean ? 'Teardown Clean' : 'Teardown Dirty'}</span><span class="pill ${pack.git_clean ? 'ok' : 'bad'}">${pack.git_clean ? 'Git Clean' : 'Git Dirty'}</span><span class="pill ${leaked === 0 ? 'ok' : 'bad'}">${leaked} Leaked Processes</span>${vfRunnerPill(pack.runner || rec.runner, rec.runner_role)}${vfCommitPill(pack.head_sha || rec.commit_sha, headSha)}</div>${pack.evidence_dir ? `<div class="vf-dim">Evidence: <code class="vf-mono">${vfEsc(pack.evidence_dir)}</code></div>` : ''}${itemsHtml}</div>`;
  }).join('');
  return `<div class="vf-group"><div class="vf-group-title">Verification Packs</div>${cards}</div>`;
}

function renderBenchmarkProofsGroup(records, headSha) {
  const cards = records.map(rec => {
    const run = (rec.detail && rec.detail.run) || rec;
    const trials = Number(run.trials || 0), errors = Number(run.errors || 0), leaked = Number(run.leaked_processes || 0);
    const regressed = Boolean(run.regressed);
    const statusLabel = regressed ? 'Regressed' : (run.passed ? 'Passed' : 'Failed');
    const statusCls = regressed ? 'bad' : (run.passed ? 'ok' : 'bad');
    const metrics = Array.isArray(run.metrics) ? run.metrics.filter(Boolean) : [];
    const metricsHtml = metrics.length ? `<div class="vf-bench-metrics">${metrics.map(m => {
      const unit = String(m.unit || '').trim();
      const medText = `${vfFmtNum(m.median)}${unit ? ` ${unit}` : ''}`;
      const spreadText = `${vfFmtNum(m.min)}..${vfFmtNum(m.max)} · p95 ${vfFmtNum(m.p95)} · CV ${vfFmtNum(m.cv_pct)}%`;
      let deltaHtml = '';
      if (m.delta_pct != null && Number.isFinite(Number(m.delta_pct))) {
        const d = Number(m.delta_pct);
        const sign = d > 0 ? '+' : '';
        const improved = m.lower_is_better ? d < 0 : d > 0;
        const deltaCls = m.regressed ? 'bad' : (improved ? 'ok' : 'mut');
        const baseText = m.baseline_median != null && Number.isFinite(Number(m.baseline_median))
          ? ` vs ${vfFmtNum(m.baseline_median)}${unit ? ` ${unit}` : ''}`
          : '';
        const titleText = m.max_regression_pct != null ? `Max regression: ${vfFmtNum(m.max_regression_pct)}%` : '';
        deltaHtml = `<span class="pill ${deltaCls} vf-mono"${titleText ? ` title="${vfEsc(titleText)}"` : ''}>${vfEsc(`${sign}${vfFmtNum(d)}%${baseText}`)}</span>`;
      }
      const errPill = Number(m.errors || 0) > 0 ? `<span class="pill bad">${Number(m.errors)} errors</span>` : '';
      return `<div class="vf-bench-metric"><span class="vf-bench-metric-name vf-mono">${vfEsc(m.name || 'metric')}</span><span class="vf-bench-metric-val vf-mono">${vfEsc(medText)}</span><span class="vf-bench-metric-spread vf-mono">${vfEsc(spreadText)}</span>${deltaHtml}${errPill}</div>`;
    }).join('')}</div>` : '';
    const exp = run.explain && typeof run.explain === 'object' ? run.explain : null;
    const explainRows = [];
    if (exp) {
      if (exp.workload) explainRows.push(`<div class="vf-explain-row"><span class="vf-explain-key">Workload</span><span class="vf-explain-val">${vfEsc(exp.workload)}</span></div>`);
      if (exp.dominant_limiter) explainRows.push(`<div class="vf-explain-row"><span class="vf-explain-key">Dominant Limiter</span><span class="vf-explain-val">${vfEsc(exp.dominant_limiter)}</span></div>`);
      if (exp.measurement_hygiene) explainRows.push(`<div class="vf-explain-row"><span class="vf-explain-key">Measurement Hygiene</span><span class="vf-explain-val">${vfEsc(exp.measurement_hygiene)}</span></div>`);
    }
    const explainHtml = explainRows.length ? `<div class="vf-explain-box"><div class="vf-explain-title">Explain the Number</div>${explainRows.join('')}</div>` : '';
    const summaryHtml = run.summary ? `<div class="vf-proof-fact">${vfEsc(run.summary)}</div>` : '';
    const evidenceHtml = run.evidence_dir ? `<div class="vf-dim">Evidence: <code class="vf-mono">${vfEsc(run.evidence_dir)}</code></div>` : '';
    return `<div class="vf-bench-card"><div class="vf-head"><div class="vf-head-title"><span class="vf-mono">${vfEsc(run.bench_name || 'benchmark')}</span></div><span class="pill ${statusCls}">${statusLabel}</span></div><div class="vf-stats"><span class="pill ${trials >= 5 ? 'mut' : 'warn'}">${trials} trials</span><span class="pill ${errors === 0 ? 'ok' : 'bad'}">${errors} errors</span><span class="pill ${run.teardown_clean ? 'ok' : 'bad'}">${run.teardown_clean ? 'Teardown Clean' : 'Teardown Dirty'}</span><span class="pill ${run.git_clean ? 'ok' : 'bad'}">${run.git_clean ? 'Git Clean' : 'Git Dirty'}</span><span class="pill ${leaked === 0 ? 'ok' : 'bad'}">${leaked} Leaked Processes</span>${vfRunnerPill(run.runner || rec.runner, rec.runner_role)}${vfCommitPill(run.head_sha || rec.commit_sha, headSha)}</div>${summaryHtml}${metricsHtml}${explainHtml}${evidenceHtml}</div>`;
  }).join('');
  return `<div class="vf-group"><div class="vf-group-title">Performance Benchmarks</div>${cards}</div>`;
}

function renderVisualProofsGroup(records, postShots, headSha) {
  const cards = [], usedUrls = new Set();
  const findShot = rawPath => {
    const clean = String(rawPath || '').trim();
    if (!clean) return null;
    if (clean.startsWith('/runs/') || clean.startsWith('/api/')) return { url: clean, caption: clean };
    return postShots.find(s => s.url && (s.path === clean || clean.endsWith(s.path) || s.path.endsWith(clean))) || null;
  };
  for (const rec of records) {
    const meta = [vfRunnerPill(rec.runner, rec.runner_role), vfCommitPill(rec.commit_sha, headSha)].filter(Boolean).join('');
    for (const rawPath of ((rec.detail && Array.isArray(rec.detail.screenshots)) ? rec.detail.screenshots : [])) {
      const m = findShot(rawPath);
      if (m && m.url) {
        usedUrls.add(m.url);
        const cap = m.caption || rawPath;
        cards.push(`<div class="shot-card"><img src="${vfEsc(m.url)}" alt="${vfEsc(cap)}" data-open-lightbox="${vfEsc(m.url)}" data-att-name="${vfEsc(cap)}" style="cursor:pointer"><div class="shot-cap">${vfEsc(cap)}</div>${meta ? `<div class="vf-shot-meta">${meta}</div>` : ''}</div>`);
      } else {
        cards.push(`<div class="vf-shot-chip"><span class="vf-mono">${vfEsc(rawPath)}</span><div class="vf-badges">${meta}</div></div>`);
      }
    }
  }
  for (const s of postShots) {
    if (s.url && !usedUrls.has(s.url)) cards.push(`<div class="shot-card"><img src="${vfEsc(s.url)}" alt="${vfEsc(s.caption)}" data-open-lightbox="${vfEsc(s.url)}" data-att-name="${vfEsc(s.caption)}" style="cursor:pointer"><div class="shot-cap">#${vfEsc(s.seq)} @${vfEsc(s.sender)}: ${vfEsc(s.caption)}</div></div>`);
  }
  return cards.length ? `<div class="vf-group"><div class="vf-group-title">Visual QA Screenshots</div><div class="shots-grid">${cards.join('')}</div></div>` : '';
}

function renderLedgerProofsGroup(records, headSha) {
  const rows = records.map(rec => {
    const d = rec.detail || {}, extras = [];
    if (d.mode) extras.push(`<span class="pill mut">${vfEsc(d.mode)}</span>`);
    if (d.spec_id) extras.push(`<span class="pill mut vf-mono">${vfEsc(d.spec_id)}</span>`);
    if (d.kill_rate_pct != null) extras.push(`<span class="pill mut">${Number(d.kill_rate_pct)}% killed</span>`);
    if (d.builder) extras.push(`<span class="pill mut">builder @${vfEsc(d.builder)}</span>`);
    if (d.ticket) extras.push(`<span class="pill mut">${vfEsc(d.ticket)}</span>`);
    const cmdHtml = d.command ? `<div class="vf-proof-cmd"><code>${vfEsc(d.command)}</code></div>` : '';
    return `<div class="vf-ledger-row"><div class="vf-proof-top"><span class="pill acc">${vfEsc(VF_PROOF_KIND_LABEL[rec.kind] || rec.kind || 'Proof')}</span><span class="pill ${rec.passed ? 'ok' : 'bad'}">${rec.passed ? 'Pass' : 'Fail'}</span>${extras.join('')}${vfRunnerPill(rec.runner, rec.runner_role)}${vfCommitPill(rec.commit_sha, headSha)}</div>${rec.summary ? `<div class="vf-proof-fact">${vfEsc(rec.summary)}</div>` : ''}${cmdHtml}</div>`;
  }).join('');
  return `<div class="vf-group"><div class="vf-group-title">Recorded Proof Ledger</div><div class="vf-proof-table">${rows}</div></div>`;
}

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

function renderVerificationSection(board, opts) {
  if (!board) return '';
  const gate = board.completion_gate || null;
  const headSha = String(board.head_sha || (gate && gate.head_sha) || '').trim(), shortHead = vfShortSha(headSha);
  const obligations = vfPickArray(board.obligations, gate && gate.obligations);
  const proofs = vfCollectUnifiedProofs(board), postShots = vfCollectPostScreenshots(board, opts);
  const formalProofs = proofs.filter(r => r.kind === 'formal_model');
  const blastProofs = proofs.filter(r => r.kind === 'blast_radius');
  const packProofs = proofs.filter(r => r.kind === 'verification_pack');
  const benchProofs = proofs.filter(r => r.kind === 'benchmark');
  const visualProofs = proofs.filter(r => r.kind === 'visual_qa');
  const otherProofs = proofs.filter(r => !['formal_model', 'blast_radius', 'verification_pack', 'benchmark', 'visual_qa'].includes(r.kind));
  const hasCouncil = vfHasCouncilData(board.council);
  const hasJev = vfHasJevData(board.jev);
  if (!obligations.length && !proofs.length && !postShots.length && !hasCouncil && !hasJev) return '';

  const badges = [];
  if (shortHead) badges.push(`<span class="pill mut vf-mono" title="Current HEAD ${vfEsc(headSha)}">HEAD ${vfEsc(shortHead)}</span>`);
  if (board.proof_tier) {
    const tierShort = typeof getPddGuide === 'function' ? getPddGuide(board.proof_tier).short : board.proof_tier;
    badges.push(`<span class="pill acc">${vfEsc(tierShort)}</span>`);
  }
  if (obligations.length) {
    const met = obligations.filter(o => o.status === 'pass' || o.status === 'not_required').length;
    const allMet = gate ? Boolean(gate.passed) : met === obligations.length;
    badges.push(`<span class="pill ${allMet ? 'ok' : 'acc'}">${allMet ? 'All Met' : `${met}/${obligations.length} met`}</span>`);
  }
  if (proofs.length) badges.push(`<span class="pill mut">${proofs.length} proof${proofs.length === 1 ? '' : 's'}</span>`);

  const parts = [
    obligations.length ? renderObligationsGroup(obligations, headSha, gate) : '',
    hasCouncil ? renderCouncilScorecardGroup(board.council, headSha) : '',
    hasJev ? renderJevReceiptsGroup(board.jev) : '',
    formalProofs.length ? renderFormalProofsGroup(formalProofs, headSha) : '',
    blastProofs.length ? renderBlastRadiusGroup(blastProofs, headSha) : '',
    packProofs.length ? renderPackProofsGroup(packProofs, headSha) : '',
    benchProofs.length ? renderBenchmarkProofsGroup(benchProofs, headSha) : '',
    (visualProofs.length || postShots.length) ? renderVisualProofsGroup(visualProofs, postShots, headSha) : '',
    otherProofs.length ? renderLedgerProofsGroup(otherProofs, headSha) : ''
  ].filter(Boolean).join('');
  return `<div class="section-card vf-card" data-vf-panel="1"><div class="section-head"><span class="section-title">Obligations &amp; Proof Ledger</span><div class="vf-badges">${badges.join('')}</div></div>${parts}</div>`;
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
        await navigator.clipboard.writeText(mmd); copied = true;
      }
    } catch (_) {}
    if (!copied && typeof document !== 'undefined' && document.body && typeof document.createElement === 'function') {
      try {
        const ta = document.createElement('textarea');
        ta.value = mmd; document.body.appendChild(ta);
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
