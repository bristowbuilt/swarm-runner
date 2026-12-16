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

function DecisionCardView(props: { entry: HubDecisionEntry; onDone: () => void; onOpenRun: (runId: string) => void }) {
  const { card, created_at_utc, resolved_at_utc } = props.entry;
  const [choice, setChoice] = useState(card.options[0] ?? "");
  const [note, setNote] = useState("");
  const [cost, setCost] = useState("");
  const [turns, setTurns] = useState("");
  const [busy, error, run] = useAction();
  const pending = card.status === "pending";
  const isBudget = card.kind === "budget_pause";
  const costN = optNum(cost);
  const turnsN = optNum(turns);
  const invalid =
    (costN !== null && (!Number.isFinite(costN) || costN <= 0)) ||
    (turnsN !== null && (!Number.isInteger(turnsN) || turnsN <= 0));
  // The Hub refuses a budget approval that raises nothing (it would only pause again).
  const noRaise = isBudget && costN === null && turnsN === null;

  const resolve = (approved: boolean) =>
    run(() =>
      api.resolveDecision(card.run_id, card.id, {
        approved,
        choice: card.options.length ? choice : null,
        note: note.trim() || null,
        ...(isBudget && approved ? { new_max_cost_usd: costN, new_max_turns_per_worker: turnsN } : {}),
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
          {card.options.length > 0 && (
            <label>
              Choice
              <select value={choice} onChange={(e) => setChoice(e.target.value)}>
                {card.options.map((o) => (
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
          <label>
            Note (optional)
            <input value={note} onChange={(e) => setNote(e.target.value)} />
          </label>
          {invalid && <div className="error">Limits must be positive numbers (turns: whole number).</div>}
          {noRaise && !invalid && (
            <p className="muted">To approve, raise the spending cap above what was spent, or the turn limit.</p>
          )}
          <div className="row">
            <button className="primary" disabled={busy || invalid || noRaise} onClick={() => resolve(true)}>
              Approve
            </button>
            <button className="danger" disabled={busy} onClick={() => resolve(false)}>
              Reject
            </button>
          </div>
          <ErrorLine error={error} />
        </div>
      )}
    </div>
  );
}
