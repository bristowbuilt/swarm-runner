import { useEffect, useRef, useState } from "react";
import { api } from "./api";
import { formatModelFamily, type CouncilRound, type ProofKind, type RunSnapshotResponse } from "./types";
import { Badge, ErrorLine, StateBadge, label, num, short, usd, useAction, when } from "./ui";

type TabProps = { data: RunSnapshotResponse; reload: () => void };

const TICKET_DONE = new Set(["merged", "cancelled"]);

export function TicketsTab({ data, reload }: TabProps) {
  const { tickets, specs } = data.snapshot;
  const runId = data.run.id;
  const [busy, error, run] = useAction();
  const byId = new Map(tickets.map((t) => [t.id, t]));
  if (!tickets.length) return <p className="muted">No tickets planned yet.</p>;
  return (
    <div>
      <ErrorLine error={error} />
      <table>
        <thead>
          <tr>
            <th>Ticket</th>
            <th>State</th>
            <th>Depends on</th>
            <th>Owned paths</th>
            <th>Revisions</th>
            <th>Spec</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {tickets.map((t) => {
            const spec = specs.filter((s) => s.ticket_id === t.id).sort((a, b) => b.version - a.version)[0];
            return (
              <tr key={t.id}>
                <td>
                  <strong>{t.title}</strong>
                  <div className="muted mono">{t.id}</div>
                  <div className="muted">{t.goal}</div>
                  {t.acceptance_scenarios.length > 0 && (
                    <ul className="muted small">
                      {t.acceptance_scenarios.map((scenario, i) => (
                        <li key={`${i}-${scenario}`}>{scenario}</li>
                      ))}
                    </ul>
                  )}
                </td>
                <td>
                  <StateBadge state={t.state} />
                </td>
                <td>
                  {t.depends_on.length === 0 && <span className="muted">—</span>}
                  {t.depends_on.map((d) => {
                    const dep = byId.get(d);
                    return (
                      <div key={d}>
                        <span className="mono">{d}</span>{" "}
                        {dep && <Badge tone={dep.state === "merged" ? "green" : "grey"}>{label(dep.state)}</Badge>}
                      </div>
                    );
                  })}
                </td>
                <td className="mono small">
                  {t.owned_paths.map((p) => (
                    <div key={p}>{p}</div>
                  ))}
                </td>
                <td>{t.revision_count}</td>
                <td>{spec ? `v${spec.version} ${spec.state}` : "—"}</td>
                <td className="nowrap">
                  <button
                    disabled={busy || t.state === "merged"}
                    onClick={() => run(() => api.ticketAction(runId, t.id, "retry")).then(reload)}
                  >
                    Retry
                  </button>
                  <button
                    className="danger"
                    disabled={busy || TICKET_DONE.has(t.state)}
                    onClick={() =>
                      confirm(`Cancel ticket "${t.title}"?`) &&
                      run(() => api.ticketAction(runId, t.id, "cancel")).then(reload)
                    }
                  >
                    Cancel
                  </button>
                </td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

export function BoardTab({ data, reload }: TabProps) {
  const [channel, setChannel] = useState("all");
  const [message, setMessage] = useState("");
  const [busy, error, run] = useAction();
  const feed = useRef<HTMLDivElement>(null);
  const messages = [...data.messages].sort((a, b) => a.seq - b.seq);
  const last = messages.at(-1)?.seq;
  useEffect(() => {
    feed.current?.scrollTo({ top: feed.current.scrollHeight });
  }, [last]);

  return (
    <div>
      <div className="feed" ref={feed}>
        {messages.length === 0 && <p className="muted">No messages yet.</p>}
        {messages.map((m) => (
          <div key={m.seq} className="msg">
            <div className="msg-meta">
              <strong>{m.sender}</strong> <Badge>#{m.channel}</Badge> <span className="muted">{when(m.created_at_utc)}</span>
            </div>
            <div className="msg-body">{m.body}</div>
          </div>
        ))}
      </div>
      <form
        className="composer"
        onSubmit={(e) => {
          e.preventDefault();
          run(() => api.steer(data.run.id, channel, message.trim())).then((ok) => {
            if (ok) setMessage("");
            reload();
          });
        }}
      >
        <select value={channel} onChange={(e) => setChannel(e.target.value)}>
          <option value="all">Everyone</option>
          {data.members
            .filter((m) => m.state !== "retired")
            .map((m) => (
              <option key={m.name} value={m.name}>
                {m.name}
              </option>
            ))}
        </select>
        <input placeholder="Steer the team…" value={message} onChange={(e) => setMessage(e.target.value)} />
        <button className="primary" disabled={busy || !message.trim()}>
          Send
        </button>
      </form>
      <ErrorLine error={error} />
    </div>
  );
}

const kindName = (k: ProofKind) => (typeof k === "string" ? label(k) : `project check: ${k.project_check}`);
const SEV_TONE = { P0: "red", P1: "amber", P2: "grey" } as const;

export function ProofsTab({ data }: { data: RunSnapshotResponse }) {
  const { proofs, council } = data.snapshot;
  // Current round first, then history (deduped by id).
  const rounds: CouncilRound[] = [];
  for (const r of [council, ...[...data.council_rounds].reverse()]) if (r && !rounds.some((x) => x.id === r.id)) rounds.push(r);

  return (
    <div>
      <h3>Proofs</h3>
      {proofs.length === 0 ? (
        <p className="muted">No proofs recorded yet.</p>
      ) : (
        <table>
          <thead>
            <tr>
              <th>Result</th>
              <th>Kind</th>
              <th>Ticket</th>
              <th>Commit</th>
              <th>By</th>
              <th>Summary</th>
              <th>When</th>
            </tr>
          </thead>
          <tbody>
            {proofs.map((p, i) => (
              <tr key={i}>
                <td>
                  <Badge
                    tone={
                      p.passed
                        ? "green"
                        : p.inherited_from_baseline
                          ? "amber"
                          : p.status === "failed"
                            ? "red"
                            : "amber"
                    }
                  >
                    {p.passed
                      ? "pass"
                      : p.inherited_from_baseline
                        ? "inherited"
                        : p.status === "failed"
                          ? "fail"
                          : p.status.replace("_", " ")}
                  </Badge>
                </td>
                <td>{kindName(p.kind)}</td>
                <td className="mono">{p.ticket_id ?? "run"}</td>
                <td className="mono">{short(p.commit_sha)}</td>
                <td>{p.actor}</td>
                <td>{p.summary}</td>
                <td>{when(p.created_at_utc)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      <h3>Blind review council</h3>
      {rounds.length === 0 && <p className="muted">No council round yet.</p>}
      {rounds.map((r) => (
        <div key={r.id} className="card">
          <div className="row">
            <StateBadge state={r.status} />
            <span>
              Fix round {r.fix_round} / {r.max_fix_rounds}
            </span>
            <span className="muted" title={r.expected_judges.map(([m, f]) => `${m} (${formatModelFamily(f)})`).join(", ")}>
              judges {r.submitted_judges.length}/{r.expected_judges.length}
            </span>
            <span className="muted mono">head {short(r.head_sha)}</span>
            {r.degraded_single_family && <Badge tone="amber">single family</Badge>}
            {r.status === "passed" && r.findings.some((f) => f.audit_verdict === "confirmed" && f.severity !== "P2") && (
              <Badge tone="amber">passed with known issues</Badge>
            )}
          </div>
          {r.findings.length === 0 ? (
            <p className="muted">No findings.</p>
          ) : (
            <table>
              <thead>
                <tr>
                  <th>Sev</th>
                  <th>Finding</th>
                  <th>File</th>
                  <th>Judge</th>
                  <th>Audit</th>
                </tr>
              </thead>
              <tbody>
                {r.findings.map((f) => (
                  <tr key={f.id}>
                    <td>
                      <Badge tone={SEV_TONE[f.severity]}>{f.severity}</Badge>
                    </td>
                    <td>{f.summary}</td>
                    <td className="mono small">{f.file_path ?? "—"}</td>
                    <td>
                      {f.judge_member} <span className="muted">({formatModelFamily(f.judge_family)})</span>
                    </td>
                    <td>
                      {f.audit_verdict ? (
                        <Badge tone={f.audit_verdict === "confirmed" ? "red" : "grey"}>{label(f.audit_verdict)}</Badge>
                      ) : (
                        <span className="muted">pending</span>
                      )}
                      {f.audit_note && <div className="small">{f.audit_note}</div>}
                      {f.auditor && <div className="muted small">by {f.auditor}</div>}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </div>
      ))}
    </div>
  );
}

export function MembersTab({ data }: { data: RunSnapshotResponse }) {
  return (
    <div>
      <h3>Members</h3>
      <table>
        <thead>
          <tr>
            <th>Name</th>
            <th>Role</th>
            <th>State</th>
            <th>Ticket</th>
            <th>Model</th>
            <th>Turns</th>
          </tr>
        </thead>
        <tbody>
          {data.members.map((m) => (
            <tr key={m.name}>
              <td>
                {m.name} {m.blinded && <Badge tone="violet">blinded</Badge>}
              </td>
              <td>
                {label(m.role)}
                {m.lens && <span className="muted"> · {label(m.lens)}</span>}
              </td>
              <td>
                <StateBadge state={m.state} />
              </td>
              <td className="mono">{m.ticket_id ?? "—"}</td>
              <td>
                {m.provider} / {m.model}
              </td>
              <td>
                {m.turns_used} / {data.snapshot.budget.max_turns_per_worker}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      <h3>Turn usage</h3>
      {data.turn_usage.length === 0 ? (
        <p className="muted">No turns recorded yet.</p>
      ) : (
        <table>
          <thead>
            <tr>
              <th>When</th>
              <th>Member</th>
              <th>Ticket</th>
              <th>Model</th>
              <th>Tokens in/out</th>
              <th>Cost</th>
              <th>Outcome</th>
            </tr>
          </thead>
          <tbody>
            {[...data.turn_usage].reverse().map((u, i) => (
              <tr key={i}>
                <td>{when(u.created_at_utc)}</td>
                <td>{u.member}</td>
                <td className="mono">{u.ticket_id ?? "—"}</td>
                <td>
                  {u.provider} / {u.model}
                </td>
                <td>
                  {num(u.usage.input_tokens)} / {num(u.usage.output_tokens)}
                </td>
                <td>{usd(u.usage.cost_usd)}</td>
                <td>
                  {typeof u.outcome === "string" ? (
                    label(u.outcome)
                  ) : (
                    <span className="error-text">failed: {u.outcome.failed}</span>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  );
}
