import { useState } from "react";
import { api } from "./api";
import type { HubDecisionEntry } from "./types";
import { Badge, ErrorLine, StateBadge, label, useAction, useLive, when, type LiveBus } from "./ui";

export function Decisions(props: { live: LiveBus; onOpenRun: (runId: string) => void }) {
  const [data, error, reload] = useLive(
    () => api.listDecisions(),
    [],
    props.live,
    (e) => e.event.startsWith("decision_"),
  );
  const all = [...(data?.decisions ?? [])].sort((a, b) => b.created_at_utc.localeCompare(a.created_at_utc));
  const pending = all.filter((d) => d.card.status === "pending");
  const resolved = all.filter((d) => d.card.status !== "pending");

  return (
    <div>
      <h2>Decisions</h2>
      <ErrorLine error={error} />
      <h3>Waiting on you ({pending.length})</h3>
      {data && pending.length === 0 && <p className="muted">Nothing needs a decision.</p>}
      {pending.map((d) => (
        <DecisionCardView key={d.card.id} entry={d} onDone={reload} onOpenRun={props.onOpenRun} />
      ))}
      <h3>Resolved</h3>
      {data && resolved.length === 0 && <p className="muted">No resolved decisions.</p>}
      {resolved.map((d) => (
        <DecisionCardView key={d.card.id} entry={d} onDone={reload} onOpenRun={props.onOpenRun} />
      ))}
    </div>
  );
}

const optNum = (s: string) => (s.trim() === "" ? null : Number(s));
const isCancelOption = (o: string) => {
  const norm = o.trim().toLowerCase();
  return norm === "cancel" || norm === "cancel run" || norm === "cancel_run";
};

function DecisionCardView(props: { entry: HubDecisionEntry; onDone: () => void; onOpenRun: (runId: string) => void }) {
  const { card, created_at_utc, resolved_at_utc } = props.entry;
  const approveOptions = card.options.filter((o) => !isCancelOption(o));
  const [choice, setChoice] = useState(approveOptions[0] ?? "");
  const [note, setNote] = useState("");
  const [cost, setCost] = useState("");
  const [turns, setTurns] = useState("");
  const [provider, setProvider] = useState("");
  const [model, setModel] = useState("");
  const [driver, setDriver] = useState("");
  const [targetMember, setTargetMember] = useState("");
  const [dropJudge, setDropJudge] = useState("");
  const [overrideFamily, setOverrideFamily] = useState(false);
  const [busy, error, run] = useAction();
  const pending = card.status === "pending";
  const effectiveChoice = approveOptions.includes(choice) ? choice : (approveOptions[0] ?? "");
  const isBudget = card.kind === "budget_pause";
  const isReassign = effectiveChoice.trim().toLowerCase().startsWith("reassign");
  const isDropJudge = effectiveChoice.trim().toLowerCase().startsWith("proceed without");
  const costN = optNum(cost);
  const turnsN = optNum(turns);
  const invalid =
    (costN !== null && (!Number.isFinite(costN) || costN <= 0)) ||
    (turnsN !== null && (!Number.isInteger(turnsN) || turnsN <= 0));
  // The Hub refuses a budget approval that raises nothing (it would only pause again).
  const noRaise = isBudget && costN === null && turnsN === null;
  const missingReassign = isReassign && (provider.trim() === "" || model.trim() === "");

  const resolve = (approved: boolean) =>
    run(() =>
      api.resolveDecision(card.run_id, card.id, {
        approved,
        choice: approved ? (approveOptions.length ? effectiveChoice : null) : "Cancel Run",
        note: note.trim() || null,
        ...(isBudget && approved ? { new_max_cost_usd: costN, new_max_turns_per_worker: turnsN } : {}),
        ...(isReassign && approved
          ? {
              reassign: {
                target: targetMember.trim() ? { kind: "member", name: targetMember.trim() } : null,
                driver: driver || null,
                provider: provider.trim(),
                model: model.trim(),
                override_family_rule: overrideFamily,
                reason: note.trim() || null,
              },
            }
          : {}),
        ...(isDropJudge && approved && dropJudge.trim() ? { drop_judge: dropJudge.trim() } : {}),
      }),
    ).then((ok) => ok && props.onDone());

  return (
    <div className={`card ${pending ? "pending" : ""}`}>
      <div className="row">
        <StateBadge state={card.status} />
        <Badge tone="violet">{label(card.kind)}</Badge>
        {card.gate_id && <Badge>{card.gate_id}</Badge>}
        <strong>{card.title}</strong>
        <span className="muted">{when(created_at_utc)}</span>
        <button className="link" onClick={() => props.onOpenRun(card.run_id)}>
          Open run
        </button>
      </div>
      <p className="pre">{card.body}</p>
      {!pending && (
        <p className="muted">
          Resolved {when(resolved_at_utc)}
          {card.resolution_choice && ` · chose "${card.resolution_choice}"`}
          {card.resolution_note && ` · ${card.resolution_note}`}
        </p>
      )}
      {pending && (
        <div className="decide">
          {approveOptions.length > 0 && (
            <label>
              Choice
              <select value={effectiveChoice} onChange={(e) => setChoice(e.target.value)}>
                {approveOptions.map((o) => (
                  <option key={o}>{o}</option>
                ))}
              </select>
            </label>
          )}
          {isBudget && (
            <div className="row">
              <label>
                New spending cap (USD)
                <input inputMode="decimal" placeholder="e.g. 20" value={cost} onChange={(e) => setCost(e.target.value)} />
              </label>
              <label>
                New max turns per worker
                <input inputMode="numeric" placeholder="e.g. 60" value={turns} onChange={(e) => setTurns(e.target.value)} />
              </label>
            </div>
          )}
          {isReassign && (
            <div className="row">
              <label>
                Provider
                <input placeholder="e.g. openai, anthropic" value={provider} onChange={(e) => setProvider(e.target.value)} />
              </label>
              <label>
                Model
                <input placeholder="e.g. gpt-5.4, sonnet" value={model} onChange={(e) => setModel(e.target.value)} />
              </label>
              <label>
                Driver (optional)
                <select value={driver} onChange={(e) => setDriver(e.target.value)}>
                  <option value="">Auto</option>
                  <option value="claude_cli">claude_cli</option>
                  <option value="codex_cli">codex_cli</option>
                  <option value="pi_rpc">pi_rpc</option>
                  <option value="acp">acp</option>
                </select>
              </label>
              <label>
                Target member (optional)
                <input placeholder="infer from card" value={targetMember} onChange={(e) => setTargetMember(e.target.value)} />
              </label>
              <label>
                <input type="checkbox" checked={overrideFamily} onChange={(e) => setOverrideFamily(e.target.checked)} />
                Override family rule
              </label>
            </div>
          )}
          {isDropJudge && (
            <label>
              Drop judge (optional)
              <input placeholder="infer from card, e.g. judge-1-1" value={dropJudge} onChange={(e) => setDropJudge(e.target.value)} />
            </label>
          )}
          <label>
            Note (optional)
            <input value={note} onChange={(e) => setNote(e.target.value)} />
          </label>
          {invalid && <div className="error">Limits must be positive numbers (turns: whole number).</div>}
          {noRaise && !invalid && (
            <p className="muted">To approve, raise the spending cap above what was spent, or the turn limit.</p>
          )}
          {missingReassign && (
            <p className="muted">Enter provider and model to reassign &amp; re-run.</p>
          )}
          <div className="row">
            <button className="primary" disabled={busy || invalid || noRaise || missingReassign} onClick={() => resolve(true)}>
              Approve
            </button>
            <button className="danger" disabled={busy} onClick={() => resolve(false)}>
              Reject (Cancel Run)
            </button>
          </div>
          <ErrorLine error={error} />
        </div>
      )}
    </div>
  );
}
