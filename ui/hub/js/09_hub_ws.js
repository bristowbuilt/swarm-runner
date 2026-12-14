async function submitInterviewFromDrawer(repoId, cardId, useRecommended) {
  if (!repoId || !cardId) return;
  const payload = useRecommended
    ? { use_recommended: true }
    : {
        answers: Object.entries(interviewDrafts[cardId] || {}).map(([question_id, v]) => ({
          question_id,
          selected: v.selected || [],
          custom_note: (v.custom_note || '').trim() || null
        })),
        use_recommended: false
      };
  const r = await apiFetch(`/api/repos/${encodeURIComponent(repoId)}/interviews/${encodeURIComponent(cardId)}/submit`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(payload)
  });
  if (r && r.ok) {
    delete interviewDrafts[cardId];
    closePlanDrawer();
    liveStream = { text: '', steps: [] };
    toast('Answers submitted — Advisor drafting brief');
    await loadBoardCards();
    if (viewMode === 'repo' && selectedRepoId === repoId) await loadRepoState(repoId);
  } else if (r) {
    toast((await r.text()).trim() || `Submit failed (HTTP ${r.status})`, 'err');
  }
}

$('plan-drawer').addEventListener('click', async e => {
  if (e.target === $('plan-drawer') || e.target.closest('[data-close-plan-drawer]')) {
    closePlanDrawer();
    return;
  }
  const openChat = e.target.closest('[data-open-advisor-chat]');
  if (openChat) {
    const repoId = openChat.dataset.openAdvisorChat;
    closePlanDrawer();
    setViewMode('repo');
    await loadRepoState(repoId, { forceTab: 'advisor' });
    return;
  }
  const modeBtn = e.target.closest('[data-brief-mode]');
  if (modeBtn) {
    planDrawer.mode = modeBtn.dataset.briefMode === 'edit' ? 'edit' : 'preview';
    renderPlanDrawer();
    return;
  }
  const rmDec = e.target.closest('[data-remove-decision]');
  if (rmDec) {
    const bid = rmDec.dataset.briefFor;
    const idx = Number(rmDec.dataset.removeDecision);
    const d = briefDrafts[bid];
    if (d && Array.isArray(d.locked_decisions)) {
      d.locked_decisions.splice(idx, 1);
      d.dirty = true;
      renderPlanDrawer();
    }
    return;
  }
  if (e.target.closest('#plan-add-decision-btn')) {
    const inp = $('plan-add-decision-input');
    const val = inp ? inp.value.trim() : '';
    const d = planDrawer.id ? briefDrafts[planDrawer.id] : null;
    if (val && d) {
      d.locked_decisions = [...(d.locked_decisions || []), val];
      d.dirty = true;
      renderPlanDrawer();
    }
    return;
  }
  const saveBtn = e.target.closest('[data-save-brief]');
  if (saveBtn) {
    await savePlanBriefEdits(planDrawer.repoId, saveBtn.dataset.saveBrief);
    return;
  }
  const launchBtn = e.target.closest('[data-launch-brief]');
  if (launchBtn) {
    await launchBriefFromAction(planDrawer.repoId, launchBtn.dataset.launchBrief);
    return;
  }
  const dismissBtn = e.target.closest('[data-dismiss-brief]');
  if (dismissBtn) {
    await dismissBriefFromAction(planDrawer.repoId, dismissBtn.dataset.dismissBrief);
    return;
  }
  const opt = e.target.closest('[data-int-opt]');
  if (opt) {
    const cid = opt.dataset.intOpt, qid = opt.dataset.qid, label = opt.dataset.label, multi = opt.dataset.multi === '1';
    const d = interviewDrafts[cid] && interviewDrafts[cid][qid];
    if (d) {
      d.selected = multi
        ? (d.selected.includes(label) ? d.selected.filter(x => x !== label) : [...d.selected, label])
        : [label];
      renderPlanDrawer();
    }
    return;
  }
  const subInt = e.target.closest('[data-submit-interview]');
  if (subInt) {
    await submitInterviewFromDrawer(planDrawer.repoId, subInt.dataset.submitInterview, false);
    return;
  }
  const recInt = e.target.closest('[data-recommend-interview]');
  if (recInt) {
    await submitInterviewFromDrawer(planDrawer.repoId, recInt.dataset.recommendInterview, true);
    return;
  }
  const dismissInt = e.target.closest('[data-dismiss-interview]');
  if (dismissInt) {
    await dismissInterviewFromAction(planDrawer.repoId, dismissInt.dataset.dismissInterview);
  }
});

$('plan-drawer').addEventListener('input', e => {
  if (e.target.id === 'plan-revise-input') {
    planDrawer.reviseFeedback = e.target.value;
    return;
  }
  const bf = e.target.closest('[data-brief-field]');
  if (bf) {
    const bid = bf.dataset.briefFor;
    const field = bf.dataset.briefField;
    if (briefDrafts[bid]) {
      briefDrafts[bid][field] = bf.value;
      briefDrafts[bid].dirty = true;
    }
    return;
  }
  const decInput = e.target.closest('[data-decision-idx]');
  if (decInput) {
    const bid = decInput.dataset.briefFor;
    const idx = Number(decInput.dataset.decisionIdx);
    const d = briefDrafts[bid];
    if (d && Array.isArray(d.locked_decisions)) {
      d.locked_decisions[idx] = decInput.value;
      d.dirty = true;
    }
    return;
  }
  const note = e.target.closest('[data-int-note]');
  if (note) {
    const cid = note.dataset.intNote, qid = note.dataset.qid;
    if (interviewDrafts[cid] && interviewDrafts[cid][qid]) {
      interviewDrafts[cid][qid].custom_note = note.value;
    }
  }
});

$('plan-drawer').addEventListener('change', e => {
  const bf = e.target.closest('[data-brief-field]');
  if (bf && bf.tagName === 'SELECT') {
    const bid = bf.dataset.briefFor;
    const field = bf.dataset.briefField;
    if (briefDrafts[bid]) {
      briefDrafts[bid][field] = bf.value;
      briefDrafts[bid].dirty = true;
      renderPlanDrawer();
    }
  }
});

$('plan-drawer').addEventListener('keydown', e => {
  if (e.key === 'Enter' && e.target.id === 'plan-add-decision-input') {
    e.preventDefault();
    const btn = $('plan-add-decision-btn');
    if (btn) btn.click();
  }
});

$('plan-drawer').addEventListener('submit', async e => {
  const form = e.target.closest('#plan-revise-form');
  if (!form || !planDrawer.repoId || !planDrawer.id) return;
  e.preventDefault();
  const inp = $('plan-revise-input');
  await revisePlanBriefWithAdvisor(planDrawer.repoId, planDrawer.id, inp ? inp.value : planDrawer.reviseFeedback);
});

// Hub WebSocket (resilient backoff + wake/online resync)
let hubWs = null;
let hubWsRetryTimer = null;
let hubWsBackoffMs = 1000;
let hubHasConnectedOnce = false;

function scheduleHubReconnect() {
  if (hubWsRetryTimer) return;
  const delay = hubWsBackoffMs;
  hubWsBackoffMs = Math.min(hubWsBackoffMs * 2, 10000);
  hubWsRetryTimer = setTimeout(() => {
    hubWsRetryTimer = null;
    connectWs();
  }, delay);
}

function connectWs() {
  if (hubWs && (hubWs.readyState === WebSocket.OPEN || hubWs.readyState === WebSocket.CONNECTING)) {
    return;
  }
  if (hubWsRetryTimer) { clearTimeout(hubWsRetryTimer); hubWsRetryTimer = null; }
  const ws = new WebSocket((location.protocol === 'https:' ? 'wss://' : 'ws://') + location.host + '/ws');
  hubWs = ws;
  ws.onopen = async () => {
    if (hubWs !== ws) return;
    const isReconnect = hubHasConnectedOnce;
    hubHasConnectedOnce = true;
    hubWsBackoffMs = 1000;
    $('ws-state').innerHTML = '<span class="dot ok" id="ws-dot"></span> live';
    $('offline-banner').className = 'offline-banner';
    await loadRepos();
    await loadBoardCards();
    if (isReconnect) {
      loadDiagnostics({ silent: true });
      if (viewMode === 'repo' && selectedRepoId) {
        await loadRepoState(selectedRepoId);
      }
    }
  };
  ws.onerror = () => {
    if (hubWs === ws) { try { ws.close(); } catch (_) {} }
  };
  ws.onclose = () => {
    if (hubWs !== ws) return;
    hubWs = null;
    $('ws-state').innerHTML = '<span class="dot bad" id="ws-dot"></span> offline';
    if (!pairingRequired) {
      $('offline-banner').className = 'offline-banner active';
      scheduleHubReconnect();
    }
  };
  ws.onmessage = async m => {
    let ev;
    try { ev = JSON.parse(m.data); } catch (_) { return; }

    if (ev.type === 'advisor_text_delta') {
      if (ev.repo_id === selectedRepoId) {
        liveStream.text += ev.delta;
        if (viewMode === 'repo') patchLiveStreamBubble();
      }
      return;
    }
    if (ev.type === 'advisor_activity') {
      const line = `${ev.kind}: ${ev.summary}`;
      if (ev.repo_id === selectedRepoId) {
        if (liveStream.steps[liveStream.steps.length - 1] !== line) {
          liveStream.steps.push(line);
          if (liveStream.steps.length > 30) liveStream.steps.shift();
        }
        if (viewMode === 'repo') patchLiveStreamBubble();
      }
      if (planDrawer.open && planDrawer.kind === 'brief' && planDrawer.repoId === ev.repo_id) {
        planDrawer.reviseStatus = ev.summary || line;
        patchPlanReviseBanner();
      }
      return;
    }
    if (ev.type === 'advisor_turn_state') {
      const repoEntry = repos.find(r => r.id === ev.repo_id);
      if (repoEntry && repoEntry.attention) {
        repoEntry.attention.advisor_busy = Boolean(ev.busy);
      }
      if (planDrawer.open && planDrawer.kind === 'brief' && planDrawer.repoId === ev.repo_id) {
        planDrawer.revising = Boolean(ev.busy);
        if (!ev.busy) {
          planDrawer.reviseStatus = '';
          if (ev.error) toast(`Revision error: ${ev.error}`, 'err');
        }
        renderPlanDrawer();
      }
      if (ev.repo_id === selectedRepoId) {
        if (!ev.busy) {
          liveStream = { text: '', steps: [] };
          if (viewMode === 'repo') await loadRepoState(selectedRepoId);
          await loadBoardCards();
        } else if (repoSnap) {
          repoSnap.attention.advisor_busy = true;
          renderHeader();
        }
      } else if (!ev.busy) {
        await loadBoardCards();
      }
      return;
    }
    if (ev.type === 'brief_updated' && ev.brief) {
      if (planDrawer.open && planDrawer.kind === 'brief' && planDrawer.repoId === ev.repo_id && planDrawer.id === ev.brief.id) {
        if (ev.brief.status !== 'pending') {
          delete briefDrafts[ev.brief.id];
          closePlanDrawer();
        } else {
          const wasRevising = planDrawer.revising;
          planDrawer.brief = ev.brief;
          resetBriefDraftFromServer(ev.brief);
          renderPlanDrawer();
          if (wasRevising) toast('Brief updated in place by Advisor');
        }
      }
      await loadBoardCards();
      if (viewMode === 'repo' && ev.repo_id === selectedRepoId) {
        await loadRepoState(selectedRepoId);
      }
      return;
    }
    if (ev.type === 'interview_card_updated' && ev.card) {
      if (planDrawer.open && planDrawer.kind === 'interview' && planDrawer.repoId === ev.repo_id && planDrawer.id === ev.card.id) {
        if (ev.card.status !== 'pending') {
          delete interviewDrafts[ev.card.id];
          closePlanDrawer();
        } else {
          planDrawer.interview = ev.card;
          renderPlanDrawer();
        }
      }
      await loadBoardCards();
      if (viewMode === 'repo' && ev.repo_id === selectedRepoId) {
        await loadRepoState(selectedRepoId);
      }
      return;
    }
    if ((ev.type === 'blueprint_created' || ev.type === 'blueprint_updated') && ev.blueprint) {
      if (repoSnap && ev.repo_id === selectedRepoId) {
        const list = Array.isArray(repoSnap.blueprints) ? repoSnap.blueprints.slice() : [];
        const idx = list.findIndex(b => b && b.id === ev.blueprint.id);
        if (idx >= 0) list[idx] = ev.blueprint;
        else list.unshift(ev.blueprint);
        repoSnap.blueprints = list;
        if (repoSnap.attention) {
          repoSnap.attention.pending_blueprints = list.filter(b => b && b.status !== 'materialized' && b.status !== 'dismissed').length;
        }
        if (viewMode === 'repo') {
          renderHeader();
          renderAdvisorChat();
        }
      }
      if (typeof syncOpenBlueprintDrawer === 'function') {
        syncOpenBlueprintDrawer(ev.repo_id, ev.blueprint);
      }
      await loadBoardCards();
      return;
    }
    if (ev.type === 'blueprint_challenge_state') {
      if (repoSnap && ev.repo_id === selectedRepoId && Array.isArray(repoSnap.blueprints)) {
        const idx = repoSnap.blueprints.findIndex(b => b && b.id === ev.blueprint_id);
        if (idx >= 0) {
          const cur = repoSnap.blueprints[idx];
          const nextStatus = ev.busy ? 'challenging' : (cur.status === 'challenging' ? 'draft' : cur.status);
          repoSnap.blueprints[idx] = Object.assign({}, cur, { status: nextStatus });
        }
        if (viewMode === 'repo') renderAdvisorChat();
      }
      if (typeof handleBlueprintChallengeStateWs === 'function') {
        handleBlueprintChallengeStateWs(ev);
      }
      if (!ev.busy) {
        if (ev.error) toast(`Challenge error: ${ev.error}`, 'err');
        await loadBoardCards();
      }
      return;
    }
    if (
      ev.type === 'escalation_created'
      || ev.type === 'escalation_updated'
      || ev.type === 'EscalationCreated'
      || ev.type === 'EscalationUpdated'
    ) {
      if (ev.repo_id && repoSnap && ev.repo_id === selectedRepoId && ev.escalation) {
        const list = Array.isArray(repoSnap.escalations) ? repoSnap.escalations.slice() : [];
        const idx = list.findIndex(x => x && x.id === ev.escalation.id);
        if (idx >= 0) list[idx] = ev.escalation;
        else list.push(ev.escalation);
        repoSnap.escalations = list;
        if (repoSnap.attention) {
          repoSnap.attention.pending_escalations = list.filter(x => x && x.status === 'awaiting_user').length;
          repoSnap.attention.triaging_escalations = list.filter(x => x && x.status === 'pending_advisor').length;
        }
        if (ev.escalation.status !== 'awaiting_user' && typeof clearDecisionDraft === 'function') {
          clearDecisionDraft(ev.escalation.id);
        }
        if (viewMode === 'repo') {
          renderHeader();
          renderBlockerBanner();
          renderAdvisorChat();
        }
      }
      const rr = await apiFetch('/api/repos');
      if (rr && rr.ok) {
        repos = (await rr.json()).repos || [];
        renderRepos();
      }
      await loadBoardCards();
      if (viewMode === 'repo' && ev.repo_id === selectedRepoId) {
        await loadRepoState(selectedRepoId);
      }
      return;
    }
    if (ev.type === 'system_update_progress') {
      handleSystemUpdateProgress(ev);
      return;
    }
    if (ev.type === 'repos_updated') {
      const r = await apiFetch('/api/repos');
      if (r && r.ok) { repos = (await r.json()).repos || []; renderRepos(); }
      await loadBoardCards();
      return;
    }
    if (ev.repo_id) {
      await loadBoardCards();
      if (viewMode === 'repo' && ev.repo_id === selectedRepoId) {
        if (ev.type === 'swarm_status_changed' && ev.status === 'running') {
          selectedRunId = ev.run_id;
        }
        await loadRepoState(selectedRepoId);
      }
    } else if (ev.type === 'memory_updated' && viewMode === 'repo' && selectedRepoId) {
      await loadRepoState(selectedRepoId);
    } else if (ev.type === 'settings_updated') {
      await Promise.all([
        loadModelsSettings(),
        loadSecrets(),
        loadRemoteSettings(),
        loadProviders({ autoOpenIfNoneReady: false })
      ]);
    }
  };
}

