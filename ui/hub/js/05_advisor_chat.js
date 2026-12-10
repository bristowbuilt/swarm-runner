// =========================================================
// ADVISOR CHAT + LIVE STREAM + COPY CONTROLS + ATTACHMENTS
// =========================================================
const advisorMsgRawByIdx = new Map();

function flashCopyFeedback(btn) {
  if (!btn) return;
  if (!btn.dataset.origLabel) btn.dataset.origLabel = btn.textContent || 'Copy';
  btn.textContent = 'Copied';
  btn.classList.add('copied');
  clearTimeout(btn._copyTimer);
  btn._copyTimer = setTimeout(() => {
    btn.textContent = btn.dataset.origLabel || 'Copy';
    btn.classList.remove('copied');
  }, 1600);
}

async function copyTextToClipboard(text) {
  const value = String(text == null ? '' : text);
  if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
    try {
      await navigator.clipboard.writeText(value);
      return true;
    } catch (_) {}
  }
  try {
    const ta = document.createElement('textarea');
    ta.value = value;
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    if (document.body && typeof document.body.appendChild === 'function') {
      document.body.appendChild(ta);
      if (typeof ta.select === 'function') ta.select();
      const ok = typeof document.execCommand === 'function' && document.execCommand('copy');
      ta.remove();
      return ok;
    }
  } catch (_) {}
  return false;
}

document.addEventListener('click', async e => {
  const codeBtn = e.target && typeof e.target.closest === 'function'
    ? e.target.closest('[data-copy-code]')
    : null;
  if (codeBtn) {
    const wrap = codeBtn.closest('.md-code');
    const codeEl = wrap ? wrap.querySelector('pre code') : null;
    const raw = codeEl ? codeEl.textContent : '';
    await copyTextToClipboard(raw);
    flashCopyFeedback(codeBtn);
    return;
  }
  const msgBtn = e.target && typeof e.target.closest === 'function'
    ? e.target.closest('[data-copy-msg]')
    : null;
  if (msgBtn) {
    const key = msgBtn.dataset.copyMsg;
    const raw = advisorMsgRawByIdx.has(key)
      ? advisorMsgRawByIdx.get(key)
      : (msgBtn.closest('.msg')?.querySelector('.prose')?.textContent || '');
    await copyTextToClipboard(raw);
    flashCopyFeedback(msgBtn);
  }
});

function renderAdvisorChat() {
  if (!repoSnap) return;
  const activeEl = document.activeElement;
  if (activeEl && $('chat-feed').contains(activeEl) && (activeEl.tagName === 'TEXTAREA' || activeEl.tagName === 'INPUT')) {
    return;
  }
  const feed = $('chat-feed');
  const prevDetailsOpen = Boolean($('live-advisor-msg')?.querySelector('details.tool-fold')?.open);
  const interviewsById = Object.fromEntries((repoSnap.interviews || []).map(c => [c.id, c]));
  const briefsById = Object.fromEntries((repoSnap.briefs || []).map(b => [b.id, b]));
  const escalationsById = Object.fromEntries((repoSnap.escalations || []).map(e => [e.id, e]));
  const mechanicsById = Object.fromEntries((repoSnap.mechanic_runs || []).map(r => [r.id, r]));
  const msgs = repoSnap.messages || [];
  advisorMsgRawByIdx.clear();

  let html = '';
  if (!msgs.length && !liveStream.text && !liveStream.steps.length) {
    html = `<div class="empty-state">
      <h3>Advisor ready for ${esc(repoSnap.repo.name)}</h3>
      <p>Describe what you want in plain English or paste a screenshot. For <strong>small tweaks</strong>, the Advisor dispatches its <strong>Mechanic</strong> to apply, verify, and safely merge in seconds (with 1-click Undo). For <strong>bigger features or visual iterations</strong>, it prepares a clear Brief Preview before launching your AI team.</p>
      <div class="starter-chips">
        <button type="button" class="starter-chip" data-starter-prompt="Quick tweak with Mechanic: ">Quick tweak (Mechanic)</button>
        <button type="button" class="starter-chip" data-starter-prompt="Let's do a design &amp; UI iteration on ">Design / UI iteration</button>
        <button type="button" class="starter-chip" data-starter-prompt="Help me plan a new feature: ">Plan a new feature</button>
      </div>
    </div>`;
  } else {
    html = msgs.map((m, idx) => {
      if (m.card_type === 'mechanic' && m.card_id && mechanicsById[m.card_id] && typeof renderMechanicCard === 'function') {
        return renderMechanicCard(mechanicsById[m.card_id]);
      }
      if (m.card_type === 'escalation' && m.card_id && escalationsById[m.card_id] && typeof renderAdvisorDecisionCard === 'function') {
        return renderAdvisorDecisionCard(escalationsById[m.card_id], { repoId: (repoSnap.repo && repoSnap.repo.id) || selectedRepoId });
      }
      if (m.kind === 'escalation' && typeof renderAdvisorDecisionCard === 'function') {
        return renderAdvisorDecisionCard(m, { repoId: (repoSnap.repo && repoSnap.repo.id) || selectedRepoId });
      }
      if (m.card_type === 'interview' && m.card_id && interviewsById[m.card_id]) {
        return renderInterviewCard(interviewsById[m.card_id]);
      }
      if (m.card_type === 'brief' && m.card_id && briefsById[m.card_id]) {
        return renderBriefCard(briefsById[m.card_id]);
      }
      advisorMsgRawByIdx.set(String(idx), String(m.content || ''));
      const roleLabel = m.role === 'user' ? 'You' : m.role === 'advisor' ? 'Advisor' : 'System';
      const ts = esc((m.created_at_utc || '').slice(11, 19));
      const copyBtn = m.role === 'advisor'
        ? `<button type="button" class="msg-copy-btn" data-copy-msg="${idx}" title="Copy Markdown">Copy</button>`
        : '';
      const bodyHtml = (m.role === 'advisor' || m.role === 'system')
        ? `<div class="prose">${renderMarkdown(m.content)}</div>`
        : `<div class="prose user-text">${esc(m.content)}</div>`;
      const atts = (m.attachments || []).length
        ? `<div class="msg-atts">${m.attachments.map(a => {
            const url = a.url || `/api/repos/${encodeURIComponent(selectedRepoId)}/advisor/attachments/${encodeURIComponent(a.id)}`;
            return `<button type="button" class="msg-att-btn" data-open-lightbox="${esc(url)}" data-att-name="${esc(a.filename || a.id)}">
              <img class="msg-att-img" src="${esc(url)}" alt="${esc(a.filename || 'photo')}" loading="lazy">
              <span class="msg-att-name">${esc(a.filename || a.id)}</span>
            </button>`;
          }).join('')}</div>`
        : '';
      const jump = m.card_type === 'run_summary' && m.card_id
        ? `<div class="msg-run-jump"><button type="button" class="btn sm" data-open-run="${esc(m.card_id)}">Inspect Run Overview</button></div>`
        : '';
      return `<div class="msg ${esc(m.role)}">
        <div class="msg-meta"><span class="msg-role">${roleLabel}</span><span class="msg-meta-right"><span>${ts}</span>${copyBtn}</span></div>
        ${bodyHtml}${atts}${jump}
      </div>`;
    }).join('');
  }

  if ((repoSnap.attention && repoSnap.attention.advisor_busy) || liveStream.text || liveStream.steps.length) {
    html += `<div class="msg advisor" id="live-advisor-msg">${renderLiveStreamInner()}</div>`;
  }

  feed.innerHTML = html;
  if (typeof wireDecisionCardActions === 'function') {
    wireDecisionCardActions(feed, { getRepoId: () => selectedRepoId });
  }
  if (prevDetailsOpen) {
    const liveDetails = $('live-advisor-msg')?.querySelector('details.tool-fold');
    if (liveDetails) liveDetails.open = true;
  }
  if (autoScrollAdvisor) scrollAdvisorToBottom();
}

function renderToolFoldSummaryHtml() {
  const stepCount = liveStream.steps.length;
  if (!stepCount) return '<strong>Working…</strong>';
  const latest = liveStream.steps[stepCount - 1];
  return `▸ ${esc(latest)} <span class="tool-fold-count">(${stepCount} step${stepCount === 1 ? '' : 's'})</span>`;
}

function renderToolFoldListHtml() {
  if (!liveStream.steps.length) return '';
  return liveStream.steps.map(s => `<div>✓ ${esc(s)}</div>`).join('');
}

function renderLiveStreamInner() {
  const proseHtml = liveStream.text ? renderMarkdown(liveStream.text) : '';
  const proseStyle = liveStream.text ? '' : ' style="display:none"';
  return `<div class="msg-meta"><span class="msg-role">Advisor</span><span class="pill acc">streaming</span></div>`
    + `<details class="tool-fold"><summary class="tool-fold-summary">${renderToolFoldSummaryHtml()}</summary><div class="tool-fold-list">${renderToolFoldListHtml()}</div></details>`
    + `<div class="prose live-prose"${proseStyle}>${proseHtml}</div>`;
}

function patchLiveStreamBubble() {
  let el = $('live-advisor-msg');
  if (!el) {
    const empty = $('chat-feed').querySelector('.empty-state');
    if (empty) empty.remove();
    el = document.createElement('div');
    el.className = 'msg advisor';
    el.id = 'live-advisor-msg';
    el.innerHTML = renderLiveStreamInner();
    $('chat-feed').appendChild(el);
    if (autoScrollAdvisor) scrollAdvisorToBottom();
    return;
  }
  const details = el.querySelector('details.tool-fold');
  const summary = details ? details.querySelector('summary') : null;
  const list = details ? details.querySelector('.tool-fold-list') : null;
  const liveProse = el.querySelector('.live-prose');
  if (!details || !summary || !list || !liveProse) {
    el.innerHTML = renderLiveStreamInner();
  } else {
    summary.innerHTML = renderToolFoldSummaryHtml();
    list.innerHTML = renderToolFoldListHtml();
    liveProse.innerHTML = liveStream.text ? renderMarkdown(liveStream.text) : '';
    liveProse.style.display = liveStream.text ? '' : 'none';
  }
  if (autoScrollAdvisor) scrollAdvisorToBottom();
}

function scrollAdvisorToBottom() {
  const sc = $('advisor-scroll');
  sc.scrollTop = sc.scrollHeight;
  $('jump-live-btn').classList.remove('show');
}
$('advisor-scroll').addEventListener('scroll', () => {
  const sc = $('advisor-scroll');
  const nearBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight < 64;
  autoScrollAdvisor = nearBottom;
  $('jump-live-btn').classList.toggle('show', !nearBottom);
});
$('jump-live-btn').onclick = () => { autoScrollAdvisor = true; scrollAdvisorToBottom(); };

function getInterviewDraft(card) {
  if (!interviewDrafts[card.id]) {
    const d = {};
    for (const q of card.questions) {
      const rec = q.options.find(o => o.recommended) || q.options[0];
      d[q.id] = { selected: rec ? [rec.label] : [], custom_note: '' };
    }
    interviewDrafts[card.id] = d;
  }
  return interviewDrafts[card.id];
}

function renderInterviewCard(card) {
  if (card.status === 'submitted') {
    const lines = (card.answers || []).map(a => {
      const q = card.questions.find(x => x.id === a.question_id);
      const val = [...(a.selected || []), ...(a.custom_note ? [`Other: ${a.custom_note}`] : [])].join('; ');
      return `<li><strong>${esc(q ? q.prompt : a.question_id)}</strong>: ${esc(val || '—')}</li>`;
    }).join('');
    return `<div class="card interview" data-card-id="${esc(card.id)}">
      <div class="card-head"><span class="card-title">${esc(card.title)}</span><span class="pill ok">answered</span></div>
      <ul class="decision-list">${lines}</ul>
    </div>`;
  }
  if (card.status === 'dismissed') {
    return `<div class="card" style="opacity:0.55" data-card-id="${esc(card.id)}"><div class="card-head"><span class="card-title">${esc(card.title)}</span><span class="pill mut">dismissed</span></div></div>`;
  }
  const draft = getInterviewDraft(card);
  const qs = card.questions.map((q, idx) => {
    const qd = draft[q.id] || { selected: [], custom_note: '' };
    const opts = q.options.map(o => {
      const sel = qd.selected.includes(o.label);
      return `<button type="button" class="opt-chip ${sel ? 'selected' : ''}"
        data-int-opt="${esc(card.id)}" data-qid="${esc(q.id)}" data-multi="${q.multi_select ? '1' : '0'}" data-label="${esc(o.label)}">
        <span>${esc(o.label)}</span>${o.recommended ? '<span class="opt-rec">Recommended</span>' : ''}
      </button>`;
    }).join('');
    return `<div class="q-block">
      <div class="q-prompt">${idx + 1}. ${esc(q.prompt)}</div>
      <div class="q-opts">${opts}</div>
      <input class="input" placeholder="Other / custom note (optional)" value="${esc(qd.custom_note || '')}" data-int-note="${esc(card.id)}" data-qid="${esc(q.id)}">
    </div>`;
  }).join('');
  return `<div class="card interview" data-card-id="${esc(card.id)}">
    <div class="card-head"><span class="card-title">${esc(card.title)}</span><span class="pill warn">interview</span></div>
    ${qs}
    <div class="card-actions">
      <button type="button" class="btn primary" data-submit-interview="${esc(card.id)}">Submit Answers</button>
      <button type="button" class="btn" data-recommend-interview="${esc(card.id)}">Use Recommended</button>
      <button type="button" class="btn" data-dismiss-interview="${esc(card.id)}">Dismiss</button>
    </div>
  </div>`;
}

function getBriefDraft(brief) {
  if (!briefDrafts[brief.id]) {
    briefDrafts[brief.id] = {
      title: brief.title || '',
      goal: brief.goal || '',
      locked_decisions: Array.isArray(brief.locked_decisions) ? brief.locked_decisions.slice() : [],
      proof_tier: typeof normalizeProofTier === 'function' ? normalizeProofTier(brief.proof_tier) : (brief.proof_tier || 'standard'),
      workflow_mode: brief.workflow_mode || 'standard',
      dirty: false
    };
  }
  return briefDrafts[brief.id];
}

function resetBriefDraftFromServer(brief) {
  if (!brief || !brief.id) return null;
  briefDrafts[brief.id] = {
    title: brief.title || '',
    goal: brief.goal || '',
    locked_decisions: Array.isArray(brief.locked_decisions) ? brief.locked_decisions.slice() : [],
    proof_tier: typeof normalizeProofTier === 'function' ? normalizeProofTier(brief.proof_tier) : (brief.proof_tier || 'standard'),
    workflow_mode: brief.workflow_mode || 'standard',
    dirty: false
  };
  return briefDrafts[brief.id];
}

function renderBriefCard(brief) {
  const decisions = (brief.locked_decisions || []).length
    ? `<div><div class="field-label">Locked Decisions</div><ul class="decision-list">${brief.locked_decisions.map(d => `<li>${esc(d)}</li>`).join('')}</ul></div>`
    : '';
  if (brief.status === 'launched') {
    return `<div class="card brief" data-brief-id="${esc(brief.id)}">
      <div class="card-head"><span class="card-title">${esc(brief.title)}</span><span class="pill ok">launched</span></div>
      <div class="prose">${renderMarkdown(brief.goal)}</div>
      ${decisions}
      <div class="card-actions"><button type="button" class="btn sm" data-open-run="${esc(brief.launched_run_id || '')}">View Run Overview</button></div>
    </div>`;
  }
  if (brief.status === 'dismissed') {
    return `<div class="card" style="opacity:0.55"><div class="card-head"><span class="card-title">${esc(brief.title)}</span><span class="pill mut">dismissed</span></div></div>`;
  }
  const d = getBriefDraft(brief);
  const tier = typeof normalizeProofTier === 'function' ? normalizeProofTier(d.proof_tier || brief.proof_tier) : (d.proof_tier || brief.proof_tier || 'standard');
  const mode = d.workflow_mode || brief.workflow_mode || 'standard';
  const tierShort = typeof getPddGuide === 'function' ? getPddGuide(tier).short : tier;
  const modeShort = typeof getWorkflowGuide === 'function' ? getWorkflowGuide(mode).short : mode;
  const decCount = Array.isArray(d.locked_decisions) ? d.locked_decisions.length : 0;
  const previewLine = String(d.goal || brief.goal || '')
    .split('\n')
    .map(l => l.replace(/^#+\s*/, '').trim())
    .filter(Boolean)
    .slice(0, 2)
    .join(' · ');
  return `<div class="card brief brief-compact" data-brief-id="${esc(brief.id)}">
    <div class="card-head">
      <div style="min-width:0;flex:1">
        <div class="card-title">${esc(d.title || brief.title)}</div>
        <div style="display:flex;align-items:center;gap:6px;margin-top:4px;flex-wrap:wrap">
          <span class="pill acc">${esc(modeShort)} · ${esc(tierShort)}</span>
          <span class="pill mut">${decCount} decision${decCount === 1 ? '' : 's'}</span>
          ${d.dirty ? '<span class="pill warn">unsaved edits</span>' : ''}
        </div>
      </div>
      <span class="pill ok">ready</span>
    </div>
    ${previewLine ? `<div class="brief-compact-preview">${esc(previewLine)}</div>` : ''}
    <div class="card-actions">
      <button type="button" class="btn primary sm" data-review-brief="${esc(brief.id)}">Review / Revise</button>
      <button type="button" class="btn sm" data-launch-brief="${esc(brief.id)}">Launch Swarm</button>
      <button type="button" class="btn sm ghost" data-dismiss-brief="${esc(brief.id)}">Dismiss</button>
    </div>
  </div>`;
}

// Photo attachments
function replaceFileExt(filename, mimeType) {
  const ext = mimeType === 'image/jpeg' ? 'jpg'
    : mimeType === 'image/webp' ? 'webp'
    : mimeType === 'image/png' ? 'png'
    : mimeType === 'image/gif' ? 'gif'
    : '';
  if (!ext) return filename;
  const base = String(filename || 'photo').replace(/\.[^/.]+$/, '');
  return `${base}.${ext}`;
}

async function maybeCompressImage(file) {
  const fallbackName = file.name || `photo-${Date.now()}.png`;
  if (!file || file.type === 'image/gif' || file.size <= AUTO_COMPRESS_BYTES) {
    return { blob: file, mimeType: file.type, filename: fallbackName, compressed: false };
  }
  if (typeof createImageBitmap !== 'function' || typeof document === 'undefined') {
    return { blob: file, mimeType: file.type, filename: fallbackName, compressed: false };
  }
  let bitmap = null;
  try {
    bitmap = await createImageBitmap(file);
    const scale = Math.min(1, MAX_COMPRESS_DIM / Math.max(bitmap.width || 1, bitmap.height || 1));
    const width = Math.max(1, Math.round((bitmap.width || 1) * scale));
    const height = Math.max(1, Math.round((bitmap.height || 1) * scale));
    const canvas = document.createElement('canvas');
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext('2d');
    if (!ctx) {
      return { blob: file, mimeType: file.type, filename: fallbackName, compressed: false };
    }
    ctx.drawImage(bitmap, 0, 0, width, height);

    const targetMime = file.type === 'image/jpeg' ? 'image/jpeg' : 'image/webp';
    const encode = (mime, quality) => new Promise(resolve => {
      try { canvas.toBlob(b => resolve(b || null), mime, quality); } catch (_) { resolve(null); }
    });

    let best = null;
    for (const quality of [0.85, 0.72, 0.58]) {
      let candidate = await encode(targetMime, quality);
      if (targetMime === 'image/webp' && (!candidate || candidate.type !== 'image/webp')) {
        candidate = await encode('image/jpeg', quality);
      }
      if (candidate && ALLOWED_MIME.has(candidate.type) && (!best || candidate.size < best.size)) {
        best = candidate;
      }
      if (best && best.size <= AUTO_COMPRESS_BYTES) break;
    }

    if (best && best.size > 0 && best.size < file.size) {
      const outMime = best.type;
      const outName = outMime === file.type
        ? (file.name || replaceFileExt(`photo-${Date.now()}`, outMime))
        : replaceFileExt(file.name || `photo-${Date.now()}`, outMime);
      return { blob: best, mimeType: outMime, filename: outName, compressed: true };
    }
  } catch (_) {
    // Fall back to original file when browser decoding or canvas encoding fails.
  } finally {
    if (bitmap && typeof bitmap.close === 'function') {
      try { bitmap.close(); } catch (_) {}
    }
  }
  return { blob: file, mimeType: file.type, filename: fallbackName, compressed: false };
}

async function queueImageFiles(fileList) {
  const files = Array.from(fileList || []);
  for (const f of files) {
    if (pendingAttachments.length >= MAX_ATT) { toast(`Max ${MAX_ATT} photos per message`, 'err'); break; }
    if (!ALLOWED_MIME.has(f.type)) { toast(`Unsupported type ${f.type || 'unknown'} — use PNG, JPEG, WebP, or GIF`, 'err'); continue; }
    if (f.size > MAX_ATT_BYTES) { toast(`${f.name} exceeds 25 MiB limit`, 'err'); continue; }
    const prepared = await maybeCompressImage(f);
    if (prepared.blob.size > MAX_ATT_BYTES) { toast(`${f.name} exceeds 25 MiB limit`, 'err'); continue; }
    const dataUrl = await new Promise((resolve, reject) => {
      const r = new FileReader();
      r.onload = () => resolve(String(r.result || ''));
      r.onerror = () => reject(new Error('read failed'));
      r.readAsDataURL(prepared.blob);
    });
    const base64 = dataUrl.includes(',') ? dataUrl.split(',')[1] : dataUrl;
    pendingAttachments.push({
      filename: prepared.filename,
      mime_type: prepared.mimeType,
      data_base64: base64,
      preview_url: dataUrl,
    });
    if (prepared.compressed) {
      const origMb = (f.size / (1024 * 1024)).toFixed(1);
      const newMb = (prepared.blob.size / (1024 * 1024)).toFixed(1);
      toast(`Compressed ${f.name} (${origMb} MiB → ${newMb} MiB)`);
    }
  }
  renderPendingAttachments();
}

function renderPendingAttachments() {
  const strip = $('att-strip');
  strip.classList.toggle('has-items', pendingAttachments.length > 0);
  strip.innerHTML = pendingAttachments.map((a, idx) => `
    <div class="att-thumb">
      <img src="${esc(a.preview_url)}" alt="${esc(a.filename)}">
      <span class="att-thumb-meta">${esc(a.filename)}</span>
      <button type="button" class="att-remove" data-rm-att="${idx}" title="Remove">×</button>
    </div>`).join('');
}

$('att-btn').onclick = () => $('att-input').click();
$('att-input').onchange = async e => { await queueImageFiles(e.target.files); e.target.value = ''; };
$('att-strip').addEventListener('click', e => {
  const rm = e.target.closest('[data-rm-att]');
  if (rm) { pendingAttachments.splice(Number(rm.dataset.rmAtt), 1); renderPendingAttachments(); }
});
$('advisor-input').addEventListener('paste', async e => {
  const items = e.clipboardData && e.clipboardData.items;
  if (!items) return;
  const imgs = [];
  for (const it of items) {
    if (it.kind === 'file' && ALLOWED_MIME.has(it.type)) {
      const f = it.getAsFile();
      if (f) imgs.push(f);
    }
  }
  if (imgs.length) { e.preventDefault(); await queueImageFiles(imgs); }
});

let dragDepth = 0;
const advPanel = $('panel-advisor');
advPanel.addEventListener('dragenter', e => { e.preventDefault(); dragDepth++; advPanel.classList.add('drag-active'); });
advPanel.addEventListener('dragover', e => { e.preventDefault(); });
advPanel.addEventListener('dragleave', e => { e.preventDefault(); dragDepth = Math.max(0, dragDepth - 1); if (!dragDepth) advPanel.classList.remove('drag-active'); });
advPanel.addEventListener('drop', async e => {
  e.preventDefault();
  dragDepth = 0;
  advPanel.classList.remove('drag-active');
  if (e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files.length) {
    await queueImageFiles(e.dataTransfer.files);
  }
});

function openLightbox(url, name) {
  $('lightbox-img').src = url;
  $('lightbox-name').textContent = name || 'Photo';
  $('lightbox').classList.add('open');
}
$('lightbox-close').onclick = () => $('lightbox').classList.remove('open');
$('lightbox').onclick = e => { if (e.target === $('lightbox')) $('lightbox').classList.remove('open'); };

