// =========================================================
// REPO WORKSPACE -> GITHUB TAB (PR & ISSUE DETAIL PANES)
// =========================================================
async function loadGitHubPrDetail(repoId, number) {
  if (!repoId || !number) return;
  ghTabState.selectedPrNumber = number;
  const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/github/pulls/${encodeURIComponent(number)}`);
  if (r && r.ok) {
    ghTabState.selectedPrDetail = await r.json();
    renderGitHubTab();
  } else if (r) {
    toast(await readApiErr(r, `Failed to load PR #${number}`), 'err');
  }
}

async function loadGitHubIssueDetail(repoId, number) {
  if (!repoId || !number) return;
  ghTabState.selectedIssueNumber = number;
  const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/github/issues/${encodeURIComponent(number)}`);
  if (r && r.ok) {
    ghTabState.selectedIssueDetail = await r.json();
    renderGitHubTab();
  } else if (r) {
    toast(await readApiErr(r, `Failed to load issue #${number}`), 'err');
  }
}

function renderUnifiedPatchHtml(patch) {
  if (!patch) return '<div style="padding:8px 10px;color:var(--mut);font-size:11.5px">No patch preview</div>';
  const lines = String(patch).split('\n').slice(0, 160).map(line => {
    const cls = line.startsWith('@@') ? 'gh-patch-hunk' : line.startsWith('+') ? 'gh-patch-add' : line.startsWith('-') ? 'gh-patch-del' : '';
    return cls ? `<span class="${cls}">${esc(line)}</span>` : esc(line);
  });
  return `<pre class="gh-patch">${lines.join('\n')}</pre>`;
}

function renderGitHubPullsView() {
  if (!ghTabState.pulls.length) {
    return '<div class="gh-empty-card"><strong>No pull requests</strong><span style="color:var(--mut)">Click + Open PR or Push &amp; PR to create one.</span></div>';
  }
  const listHtml = `<div class="gh-list">${ghTabState.pulls.map(pr => {
    const active = pr.number === ghTabState.selectedPrNumber ? 'active' : '';
    const stateCls = pr.merged ? 'acc' : pr.state === 'open' ? 'ok' : 'mut';
    const stateTxt = pr.merged ? 'merged' : pr.draft ? 'draft' : pr.state;
    return `<button type="button" class="gh-row ${active}" data-gh-select-pr="${esc(pr.number)}">
      <div class="gh-row-top">
        <span class="gh-row-title">#${esc(pr.number)} ${esc(pr.title)}</span>
        <span class="pill ${stateCls}">${esc(stateTxt)}</span>
      </div>
      <div class="gh-row-meta">
        <span class="mono">${esc(pr.head_ref)} → ${esc(pr.base_ref)}</span>
        <span>by ${esc(pr.author)}</span>
        <span>+${esc(pr.additions || 0)}/-${esc(pr.deletions || 0)}</span>
      </div>
    </button>`;
  }).join('')}</div>`;

  const detail = ghTabState.selectedPrDetail;
  if (!detail || !detail.pull || detail.pull.number !== ghTabState.selectedPrNumber) {
    return `<div class="gh-split">${listHtml}<div class="gh-detail-card"><span style="color:var(--mut)">Loading pull request details…</span></div></div>`;
  }
  const pr = detail.pull;
  const ci = detail.ci_rollup || { state: 'none', total: 0, passed: 0, failed: 0, pending: 0 };
  const checks = Array.isArray(detail.checks) ? detail.checks : [];
  const files = Array.isArray(detail.files) ? detail.files : [];
  const comments = Array.isArray(detail.comments) ? detail.comments : [];
  const reviews = Array.isArray(detail.reviews) ? detail.reviews : [];
  const mdHtml = pr.body ? renderMarkdown(pr.body) : '<p style="color:var(--mut)">No description provided.</p>';

  const ciHtml = `<div class="gh-ci-bar">
    <div class="gh-header-left">
      <span class="gh-ci-dot ${esc(ci.state)}"></span>
      <strong>CI: ${esc(ci.state)}</strong>
      <span style="font-size:12px;color:var(--mut)">${ci.passed}/${ci.total} passed · ${ci.failed} failed · ${ci.pending} pending</span>
    </div>
    <span class="mono" style="font-size:11.5px;color:var(--mut)">${esc((pr.head_sha || '').slice(0, 8))}</span>
  </div>
  ${checks.length ? `<div class="gh-checks-list">${checks.map(c => {
    const cVal = c.conclusion || c.status || 'queued';
    const cCls = cVal === 'success' ? 'ok' : (cVal === 'failure' || cVal === 'timed_out' || cVal === 'cancelled') ? 'bad' : 'warn';
    return `<div class="gh-check-row"><span>${esc(c.name)}</span><span class="pill ${cCls}">${esc(cVal)}</span></div>`;
  }).join('')}</div>` : ''}`;

  const filesHtml = files.length ? `<div>
    <div class="gh-section-title">Changed Files (${files.length})</div>
    <div class="gh-files-list">${files.map(f => `<div class="gh-file-card">
      <div class="gh-file-head"><span>${esc(f.filename)}</span><span style="color:var(--mut)">+${esc(f.additions || 0)} / -${esc(f.deletions || 0)}</span></div>
      ${renderUnifiedPatchHtml(f.patch)}
    </div>`).join('')}</div>
  </div>` : '';

  const timelineHtml = `<div>
    <div class="gh-section-title">Reviews &amp; Conversation (${reviews.length + comments.length})</div>
    <div class="gh-timeline">
      ${reviews.map(rv => `<div class="gh-comment-box">
        <div class="gh-row-top"><strong>@${esc(rv.author)}</strong><span class="pill mut">${esc(rv.state)}</span></div>
        ${rv.body ? `<div class="advisor-md">${renderMarkdown(rv.body)}</div>` : ''}
      </div>`).join('')}
      ${comments.map(cm => `<div class="gh-comment-box">
        <div class="gh-row-top"><strong>@${esc(cm.author)}</strong><span style="font-size:11px;color:var(--mut)">${esc(cm.created_at || '')}</span></div>
        <div class="advisor-md">${renderMarkdown(cm.body)}</div>
      </div>`).join('')}
    </div>
  </div>`;

  const actionsHtml = `<div class="gh-review-merge-bar">
    <form id="gh-pr-comment-form" data-pr-num="${esc(pr.number)}" style="display:flex;flex-direction:column;gap:8px">
      <textarea class="textarea" name="body" rows="2" placeholder="Write a comment or review note…"></textarea>
      <div class="gh-header-right">
        <button type="submit" class="btn sm">Comment</button>
        <button type="button" class="btn sm primary" data-gh-review="approve" data-pr-num="${esc(pr.number)}">Approve</button>
        <button type="button" class="btn sm danger" data-gh-review="request_changes" data-pr-num="${esc(pr.number)}">Request Changes</button>
      </div>
    </form>
    ${pr.state === 'open' && !pr.merged ? `<div class="gh-row-top" style="padding-top:8px;border-top:1px solid var(--bd)">
      <div class="gh-header-left">
        <select class="select" id="gh-merge-method" style="width:auto">
          <option value="squash" ${ghTabState.mergeMethod === 'squash' ? 'selected' : ''}>Squash &amp; merge</option>
          <option value="merge" ${ghTabState.mergeMethod === 'merge' ? 'selected' : ''}>Create a merge commit</option>
          <option value="rebase" ${ghTabState.mergeMethod === 'rebase' ? 'selected' : ''}>Rebase &amp; merge</option>
        </select>
        ${ghTabState.confirmMergePr === pr.number
          ? `<button type="button" class="btn danger sm" data-gh-confirm-merge-pr="${esc(pr.number)}">Confirm Merge</button>
             <button type="button" class="btn sm ghost" data-gh-cancel-merge-pr>Cancel</button>`
          : `<button type="button" class="btn primary sm" data-gh-merge-pr="${esc(pr.number)}">Merge</button>`}
      </div>
      <button type="button" class="btn sm" data-gh-toggle-pr-state="${esc(pr.number)}" data-next-state="closed">Close PR</button>
    </div>` : ''}
  </div>`;

  return `<div class="gh-split">${listHtml}<div class="gh-detail-card">
    <div class="gh-detail-head">
      <div>
        <h3 class="gh-detail-title">#${esc(pr.number)} ${esc(pr.title)}</h3>
        <div class="gh-row-meta" style="margin-top:4px">
          <span class="mono">${esc(pr.head_ref)} → ${esc(pr.base_ref)}</span>
          <span>by @${esc(pr.author)}</span>
          ${pr.draft ? '<span class="pill warn">draft</span>' : ''}
          ${pr.merged ? '<span class="pill acc">merged</span>' : `<span class="pill ${pr.state === 'open' ? 'ok' : 'mut'}">${esc(pr.state)}</span>`}
        </div>
      </div>
      <div class="gh-detail-actions">${safeExternalLink(pr.html_url, 'GitHub')}</div>
    </div>
    <div class="gh-body-md advisor-md">${mdHtml}</div>
    ${ciHtml}
    ${filesHtml}
    ${timelineHtml}
    ${actionsHtml}
  </div></div>`;
}

function renderGitHubIssuesView() {
  if (!ghTabState.issues.length) {
    return '<div class="gh-empty-card"><strong>No issues</strong><span style="color:var(--mut)">Click + New Issue to open one directly from swarm-runner.</span></div>';
  }
  const linkByNum = new Map(ghTabState.issueLinks.map(l => [String(l.external_id), l]));
  const listHtml = `<div class="gh-list">${ghTabState.issues.map(iss => {
    const active = iss.number === ghTabState.selectedIssueNumber ? 'active' : '';
    const link = linkByNum.get(String(iss.number));
    return `<button type="button" class="gh-row ${active}" data-gh-select-issue="${esc(iss.number)}">
      <div class="gh-row-top">
        <span class="gh-row-title">#${esc(iss.number)} ${esc(iss.title)}</span>
        <span class="pill ${iss.state === 'open' ? 'ok' : 'mut'}">${esc(iss.state)}</span>
      </div>
      <div class="gh-row-meta">
        <span>by @${esc(iss.author)}</span>
        <span>${esc(iss.comments_count || 0)} comments</span>
        ${(iss.labels || []).map(l => `<span class="pill mut">${esc(l)}</span>`).join('')}
        ${link && link.brief_id ? '<span class="pill acc">brief linked</span>' : ''}
        ${link && link.pr_number ? `<span class="pill ok">PR #${esc(link.pr_number)}</span>` : ''}
      </div>
    </button>`;
  }).join('')}</div>`;

  const detail = ghTabState.selectedIssueDetail;
  if (!detail || !detail.issue || detail.issue.number !== ghTabState.selectedIssueNumber) {
    return `<div class="gh-split">${listHtml}<div class="gh-detail-card"><span style="color:var(--mut)">Loading issue details…</span></div></div>`;
  }
  const iss = detail.issue;
  const comments = Array.isArray(detail.comments) ? detail.comments : [];
  const nextState = iss.state === 'open' ? 'closed' : 'open';
  const mdHtml = iss.body ? renderMarkdown(iss.body) : '<p style="color:var(--mut)">No description provided.</p>';

  return `<div class="gh-split">${listHtml}<div class="gh-detail-card">
    <div class="gh-detail-head">
      <div>
        <h3 class="gh-detail-title">#${esc(iss.number)} ${esc(iss.title)}</h3>
        <div class="gh-row-meta" style="margin-top:4px">
          <span class="pill ${iss.state === 'open' ? 'ok' : 'mut'}">${esc(iss.state)}</span>
          <span>by @${esc(iss.author)}</span>
          ${(iss.labels || []).map(l => `<span class="pill mut">${esc(l)}</span>`).join('')}
        </div>
      </div>
      <div class="gh-detail-actions">
        <button type="button" class="btn primary sm" data-gh-draft-brief="${esc(iss.number)}">Draft Brief</button>
        <button type="button" class="btn sm" data-gh-toggle-issue-state="${esc(iss.number)}" data-next-state="${nextState}">${nextState === 'closed' ? 'Close' : 'Reopen'}</button>
        ${safeExternalLink(iss.html_url, 'GitHub')}
      </div>
    </div>
    <div class="gh-body-md advisor-md">${mdHtml}</div>
    <div>
      <div class="gh-section-title">Comments (${comments.length})</div>
      <div class="gh-timeline">
        ${comments.map(cm => `<div class="gh-comment-box">
          <div class="gh-row-top"><strong>@${esc(cm.author)}</strong><span style="font-size:11px;color:var(--mut)">${esc(cm.created_at || '')}</span></div>
          <div class="advisor-md">${renderMarkdown(cm.body)}</div>
        </div>`).join('') || '<span style="color:var(--mut);font-size:12px">No comments yet.</span>'}
      </div>
    </div>
    <form id="gh-issue-comment-form" data-issue-num="${esc(iss.number)}" style="display:flex;flex-direction:column;gap:8px">
      <textarea class="textarea" name="body" rows="2" placeholder="Add a comment…"></textarea>
      <div class="gh-header-right"><button type="submit" class="btn sm primary">Post Comment</button></div>
    </form>
  </div></div>`;
}

async function handleGitHubDetailClick(e) {
  const selPr = e.target.closest('[data-gh-select-pr]');
  if (selPr) { ghTabState.confirmMergePr = null; await loadGitHubPrDetail(selectedRepoId, Number(selPr.dataset.ghSelectPr)); return; }
  const selIss = e.target.closest('[data-gh-select-issue]');
  if (selIss) { await loadGitHubIssueDetail(selectedRepoId, Number(selIss.dataset.ghSelectIssue)); return; }

  const revBtn = e.target.closest('[data-gh-review]');
  if (revBtn && selectedRepoId) {
    const num = Number(revBtn.dataset.prNum);
    const ev = revBtn.dataset.ghReview;
    const form = $('gh-pr-comment-form');
    const body = form ? (form.querySelector('[name="body"]').value || '').trim() : '';
    if (ev === 'request_changes' && !body) { toast('Please add a review note explaining requested changes', 'err'); return; }
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/pulls/${num}/reviews`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ event: ev, body: body || null })
    });
    if (r && r.ok) {
      if (form) form.querySelector('[name="body"]').value = '';
      toast(ev === 'approve' ? `Approved PR #${num}` : `Requested changes on PR #${num}`);
      await loadGitHubPrDetail(selectedRepoId, num);
    } else if (r) toast(await readApiErr(r, 'Review submission failed'), 'err');
    return;
  }

  const mergeBtn = e.target.closest('[data-gh-merge-pr]');
  if (mergeBtn && selectedRepoId) {
    ghTabState.confirmMergePr = Number(mergeBtn.dataset.ghMergePr);
    renderGitHubTab();
    return;
  }
  if (e.target.closest('[data-gh-cancel-merge-pr]')) {
    ghTabState.confirmMergePr = null;
    renderGitHubTab();
    return;
  }
  const confirmMergeBtn = e.target.closest('[data-gh-confirm-merge-pr]');
  if (confirmMergeBtn && selectedRepoId) {
    const num = Number(confirmMergeBtn.dataset.ghConfirmMergePr);
    ghTabState.confirmMergePr = null;
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/pulls/${num}/merge`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ method: ghTabState.mergeMethod || 'squash' })
    });
    if (r && r.ok) {
      toast(`Merged PR #${num} (${ghTabState.mergeMethod})`);
      await refreshGitHubSubview(selectedRepoId);
    } else if (r) toast(await readApiErr(r, 'Merge failed'), 'err');
    return;
  }

  const prSt = e.target.closest('[data-gh-toggle-pr-state]');
  if (prSt && selectedRepoId) {
    const num = Number(prSt.dataset.ghTogglePrState);
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/pulls/${num}`, {
      method: 'PATCH',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ state: prSt.dataset.nextState })
    });
    if (r && r.ok) { toast(`Updated PR #${num}`); await refreshGitHubSubview(selectedRepoId); }
    else if (r) toast(await readApiErr(r, 'Failed to update PR'), 'err');
    return;
  }

  const issSt = e.target.closest('[data-gh-toggle-issue-state]');
  if (issSt && selectedRepoId) {
    const num = Number(issSt.dataset.ghToggleIssueState);
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/issues/${num}`, {
      method: 'PATCH',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ state: issSt.dataset.nextState })
    });
    if (r && r.ok) { toast(`Issue #${num} ${issSt.dataset.nextState}`); await refreshGitHubSubview(selectedRepoId); }
    else if (r) toast(await readApiErr(r, 'Failed to update issue'), 'err');
    return;
  }

  const draftBtn = e.target.closest('[data-gh-draft-brief]');
  if (draftBtn && selectedRepoId) {
    const num = Number(draftBtn.dataset.ghDraftBrief);
    draftBtn.disabled = true;
    draftBtn.textContent = 'Drafting…';
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/issues/${num}/draft-brief`, {
      method: 'POST'
    });
    if (r && r.ok) {
      toast(`Drafted brief for issue #${num}`);
      await loadRepoState(selectedRepoId, { forceTab: 'advisor' });
    } else if (r) {
      draftBtn.disabled = false;
      draftBtn.textContent = 'Draft Brief';
      toast(await readApiErr(r, 'Failed to draft brief'), 'err');
    }
  }
}

async function handleGitHubDetailSubmit(e) {
  if (e.target.id === 'gh-pr-comment-form' && selectedRepoId) {
    e.preventDefault();
    const num = Number(e.target.dataset.prNum);
    const body = (e.target.querySelector('[name="body"]').value || '').trim();
    if (!body) { toast('Comment body is required', 'err'); return; }
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/pulls/${num}/comments`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ body })
    });
    if (r && r.ok) {
      e.target.querySelector('[name="body"]').value = '';
      toast('Comment posted');
      await loadGitHubPrDetail(selectedRepoId, num);
    } else if (r) toast(await readApiErr(r, 'Failed to post comment'), 'err');
    return;
  }
  if (e.target.id === 'gh-issue-comment-form' && selectedRepoId) {
    e.preventDefault();
    const num = Number(e.target.dataset.issueNum);
    const body = (e.target.querySelector('[name="body"]').value || '').trim();
    if (!body) { toast('Comment body is required', 'err'); return; }
    const r = await apiFetch(`/api/repos/${encodeURIComponent(selectedRepoId)}/github/issues/${num}/comments`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ body })
    });
    if (r && r.ok) {
      e.target.querySelector('[name="body"]').value = '';
      toast('Comment posted');
      await loadGitHubIssueDetail(selectedRepoId, num);
    } else if (r) toast(await readApiErr(r, 'Failed to post comment'), 'err');
  }
}
