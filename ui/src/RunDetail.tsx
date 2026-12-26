import { useState } from "react";
import { api } from "./api";
import { BoardTab, MembersTab, ProofsTab, TicketsTab } from "./RunTabs";
import type { ApplyResult, HubRepoEntry, PullRequestInfo, RunState } from "./types";
import { Badge, ErrorLine, StateBadge, label, num, short, usd, useAction, useLive, when, type LiveBus } from "./ui";

type SubTab = "tickets" | "board" | "proofs" | "members";
const SUBTABS: [SubTab, string][] = [
  ["tickets", "Tickets"],
  ["board", "Board & Steer"],
  ["proofs", "Proofs & Council"],
  ["members", "Members & Usage"],
];
const ACTIVE: RunState[] = ["planning", "running", "final_verification", "blind_council"];

export function RunDetail(props: { runId: string; repo: HubRepoEntry; onBack: () => void; live: LiveBus }) {
  const { runId, repo, live } = props;
  const [sub, setSub] = useState<SubTab>("tickets");
  const [data, loadErr, reload] = useLive(() => api.snapshot(runId), [runId], live, (e) => e.run_id === runId);
  const [busy, actErr, act] = useAction();
  const [applied, setApplied] = useState<ApplyResult | null>(null);
  const [pr, setPr] = useState<PullRequestInfo | null>(null);

  if (!data) {
    return (
      <div>
        <button className="link" onClick={props.onBack}>
          ← All runs
        </button>
        <ErrorLine error={loadErr} />
        {!loadErr && <p className="muted">Loading run…</p>}
      </div>
    );
  }

  const { run, snapshot } = data;
  const state = run.state;
  const done = state === "completed" || state === "cancelled";
  const degraded =
    !!snapshot.council?.degraded_single_family || data.council_rounds.some((r) => r.degraded_single_family);
  const spent = snapshot.usage.cost_usd ?? run.total_cost_usd;
  const cap = snapshot.budget.max_cost_usd ?? run.max_cost_usd;
  const pct = spent != null && cap ? Math.min(100, (spent / cap) * 100) : null;
  const blocked = data.delivery?.state === "blocked";
  const doAct = (fn: () => Promise<unknown>) => act(fn).then(reload);

  return (
    <div>
      <button className="link" onClick={props.onBack}>
        ← All runs
      </button>
      <div className="run-head">
        <div>
          <h2>{run.title}</h2>
          <div className="row">
            <StateBadge state={state} />
            <Badge tone="violet">rigor: {run.rigour}</Badge>
            {snapshot.pause_reason && <Badge tone="amber">{label(snapshot.pause_reason)}</Badge>}
            <span className="muted mono">
              {run.run_branch} · base {run.base_branch}@{short(run.base_sha)}
            </span>
          </div>
          <p className="goal">{run.goal}</p>
        </div>
        <div className="meter">
          <div className="meter-value">
            {usd(spent)} <span className="muted">/ {cap == null ? "no cap" : usd(cap)}</span>
          </div>
          {pct != null && (
            <div className="bar">
              <div className={pct >= 90 ? "over" : ""} style={{ width: `${pct}%` }} />
            </div>
          )}
          <div className="muted">
            {num(snapshot.usage.input_tokens || run.total_input_tokens)} in ·{" "}
            {num(snapshot.usage.output_tokens || run.total_output_tokens)} out
          </div>
          {data.budget_notice && <div className="muted small">{data.budget_notice}</div>}
        </div>
      </div>

      {degraded && (
        <div className="banner amber">
          <strong>Single-family blind review.</strong> Only one model family was healthy, so the blind judges were not
          independent. Treat the review as weaker than usual.
        </div>
      )}

      {blocked && (
        <div className="banner amber">
          <strong>Delivery blocked.</strong>{" "}
          {data.delivery?.evidence_gap
            ? `Required evidence is incomplete (${data.delivery.evidence_gap}).`
            : "Resolve the confirmed findings before applying the result or opening a pull request."}
          {!!data.delivery?.blockers.length && <ul>
            {data.delivery?.blockers.map((b) => (
              <li key={`${b.origin_run_id}:${b.round_id}:${b.finding_id}`}>
                {b.severity} <span className="mono">{b.file_path}</span>: {b.summary}
              </li>
            ))}
          </ul>}
        </div>
      )}

      <div className="row actions">
        <button disabled={busy || !ACTIVE.includes(state)} onClick={() => doAct(() => api.runAction(runId, "pause"))}>
          Pause
        </button>
        <button disabled={busy || state !== "paused"} onClick={() => doAct(() => api.runAction(runId, "resume"))}>
          Resume
        </button>
        <button
          className="danger"
          disabled={busy || done}
          onClick={() => confirm("Cancel this run?") && doAct(() => api.runAction(runId, "cancel"))}
        >
          Cancel
        </button>
        <button
          className="primary"
          disabled={busy || state !== "completed" || blocked || !!run.applied_at_utc}
          title={`Merge the run branch into ${run.base_branch} locally`}
          onClick={() => doAct(async () => setApplied(await api.apply(runId)))}
        >
          Apply locally
        </button>
        <button
          disabled={busy || state !== "completed" || blocked || !repo.github_enabled}
          title={repo.github_enabled ? "Push the run branch and open a pull request" : "Turn on GitHub PRs for this repo first"}
          onClick={() => doAct(async () => setPr(await api.prLand(runId)))}
        >
          Open GitHub PR
        </button>
      </div>
      <ErrorLine error={actErr ?? loadErr} />
      {run.applied_at_utc && (
        <div className="banner green">
          Applied {when(run.applied_at_utc)}
          {applied && ` (${label(applied.kind)} ${applied.target_branch} → ${short(applied.head_sha)})`}
        </div>
      )}
      {pr && (
        <div className="banner green">
          PR #{pr.number} {pr.is_draft ? "(draft) " : ""}
          {pr.state}:{" "}
          <a href={pr.url} target="_blank" rel="noreferrer">
            {pr.title}
          </a>
        </div>
      )}

      <nav className="tabs sub">
        {SUBTABS.map(([id, name]) => (
          <button key={id} className={sub === id ? "active" : ""} onClick={() => setSub(id)}>
            {name}
          </button>
        ))}
      </nav>
      {sub === "tickets" && <TicketsTab data={data} reload={reload} />}
      {sub === "board" && <BoardTab data={data} reload={reload} />}
      {sub === "proofs" && <ProofsTab data={data} />}
      {sub === "members" && <MembersTab data={data} />}
    </div>
  );
}
