import { useState } from "react";
import { api } from "./api";
import { RunDetail } from "./RunDetail";
import type { HubRepoEntry, Rigour } from "./types";
import { Badge, ErrorLine, StateBadge, num, usd, useAction, useLive, when, type LiveBus } from "./ui";

export const RIGOURS: { id: Rigour; name: string; summary: string; gates: string[] }[] = [
  {
    id: "tweak",
    name: "Tweak",
    summary: "A small fix touching at most 8 files.",
    gates: ["One builder in an isolated run copy", "Full project check must pass", "No spec or review step"],
  },
  {
    id: "fast",
    name: "Fast",
    summary: "A well-defined feature or bug fix.",
    gates: ["Every ticket gets an independent diff review", "Full project check on the final result"],
  },
  {
    id: "standard",
    name: "Standard",
    summary: "Batch Council: the default for production work.",
    gates: [
      "Diamond DAG audited by a fast cross-family plan gate",
      "Parallel builders write tests & code, verified by fast checks and merge train",
      "Full project & repo checks on the integrated HEAD",
      "Multi-family blind council (up to 3 families) with trace audit & up to 1 fix round",
    ],
  },
  {
    id: "formal",
    name: "Formal",
    summary: "High-stakes changes with locked specs and formal proofs.",
    gates: [
      "Everything in Standard (Plan Gate + Full Checks + Multi-Family Blind Council, up to 3 fix rounds)",
      "Failing PDD spec tests locked before building + per-ticket cross-family diff review",
      "Mandatory formal model check (TLA+/TLC)",
    ],
  },
];

const OPT_INS = [
  ["benchmark", "Benchmark check"],
  ["visual", "Visual check"],
] as const;

export function Runs(props: {
  repo: HubRepoEntry;
  runId: string | null;
  setRunId: (id: string | null) => void;
  live: LiveBus;
}) {
  const { repo, runId, setRunId, live } = props;
  const [launching, setLaunching] = useState(false);
  const [data, error] = useLive(
    () => api.listRuns(repo.id),
    [repo.id],
    live,
    (e) => e.event === "run_state_changed" || e.event === "run_completed" || e.event === "usage_recorded",
  );

  if (runId) return <RunDetail runId={runId} repo={repo} onBack={() => setRunId(null)} live={live} />;

  const runs = [...(data?.runs ?? [])].sort((a, b) => b.created_at_utc.localeCompare(a.created_at_utc));
  return (
    <div>
      <div className="section-head">
        <h2>Runs · {repo.name}</h2>
        <button className="primary" onClick={() => setLaunching(true)}>
          Launch run
        </button>
      </div>
      <ErrorLine error={error} />
      {data && runs.length === 0 && <p className="muted">No runs yet.</p>}
      {runs.length > 0 && (
        <table>
          <thead>
            <tr>
              <th>Title</th>
              <th>State</th>
              <th>Rigor</th>
              <th>Spend</th>
              <th>Tokens in/out</th>
              <th>Started</th>
            </tr>
          </thead>
          <tbody>
            {runs.map((r) => (
              <tr key={r.id} className="clickable" onClick={() => setRunId(r.id)}>
                <td>{r.title}</td>
                <td>
                  <StateBadge state={r.state} />
                  {r.applied_at_utc && <Badge tone="green">applied</Badge>}
                </td>
                <td>
                  <Badge>{r.rigour}</Badge>
                </td>
                <td>
                  {usd(r.total_cost_usd)} / {usd(r.max_cost_usd)}
                </td>
                <td>
                  {num(r.total_input_tokens)} / {num(r.total_output_tokens)}
                </td>
                <td>{when(r.created_at_utc)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {launching && (
        <LaunchRun
          repo={repo}
          onClose={() => setLaunching(false)}
          onLaunched={(id) => {
            setLaunching(false);
            setRunId(id);
          }}
        />
      )}
    </div>
  );
}

function LaunchRun(props: { repo: HubRepoEntry; onClose: () => void; onLaunched: (runId: string) => void }) {
  const [rigour, setRigour] = useState<Rigour>("standard");
  const [title, setTitle] = useState("");
  const [goal, setGoal] = useState("");
  const [cap, setCap] = useState("");
  const [flags, setFlags] = useState<string[]>([]);
  const [busy, error, run] = useAction();
  const level = RIGOURS.find((r) => r.id === rigour)!;
  const idx = RIGOURS.indexOf(level);
  const capNum = cap.trim() === "" ? null : Number(cap);
  const capBad = capNum !== null && (!Number.isFinite(capNum) || capNum <= 0);

  const submit = () =>
    run(async () => {
      const { run_id } = await api.createRun({
        repo_id: props.repo.id,
        title: title.trim(),
        goal: goal.trim(),
        rigour,
        max_cost_usd: capNum,
        opt_in_flags: flags,
      });
      props.onLaunched(run_id);
    });

  return (
    <div className="modal-backdrop" onClick={props.onClose}>
      <form
        className="modal"
        onClick={(e) => e.stopPropagation()}
        onSubmit={(e) => {
          e.preventDefault();
          submit();
        }}
      >
        <h2>Launch run · {props.repo.name}</h2>
        <label>
          Rigor: <strong>{level.name}</strong>
          <input
            type="range"
            min={0}
            max={RIGOURS.length - 1}
            step={1}
            value={idx}
            onChange={(e) => setRigour(RIGOURS[Number(e.target.value)].id)}
          />
        </label>
        <div className="dial-ticks">
          {RIGOURS.map((r) => (
            <button type="button" key={r.id} className={r.id === rigour ? "active" : ""} onClick={() => setRigour(r.id)}>
              {r.name}
            </button>
          ))}
        </div>
        <div className="dial-summary">
          <p>{level.summary}</p>
          <ul>
            {level.gates.map((g) => (
              <li key={g}>{g}</li>
            ))}
          </ul>
        </div>
        <label>
          Title (optional)
          <input value={title} placeholder="From the goal" onChange={(e) => setTitle(e.target.value)} />
        </label>
        <label>
          Goal
          <textarea rows={5} value={goal} onChange={(e) => setGoal(e.target.value)} required />
        </label>
        <label>
          Spending cap in USD (optional)
          <input inputMode="decimal" placeholder="No cap" value={cap} onChange={(e) => setCap(e.target.value)} />
        </label>
        {capBad && <div className="error">Spending cap must be a positive number.</div>}
        <div className="row">
          {OPT_INS.map(([id, name]) => (
            <label key={id} className="inline">
              <input
                type="checkbox"
                checked={flags.includes(id)}
                onChange={(e) => setFlags(e.target.checked ? [...flags, id] : flags.filter((f) => f !== id))}
              />
              {name}
            </label>
          ))}
        </div>
        <ErrorLine error={error} />
        <div className="row end">
          <button type="button" onClick={props.onClose}>
            Cancel
          </button>
          <button className="primary" disabled={busy || capBad || !goal.trim()}>
            Launch
          </button>
        </div>
      </form>
    </div>
  );
}
