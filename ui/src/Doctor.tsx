import { useState } from "react";
import { api } from "./api";
import type { GcReport, HubRepoEntry } from "./types";
import { Badge, ErrorLine, useAction, useLive } from "./ui";

export function Doctor({ repo }: { repo: HubRepoEntry | null }) {
  const [doc, docErr, reload] = useLive(() => api.doctor(repo?.id), [repo?.id], null, () => false);
  const [days, setDays] = useState("7");
  const [report, setReport] = useState<{ dry: boolean; r: GcReport } | null>(null);
  const [busy, error, run] = useAction();
  const daysN = days.trim() === "" ? null : Number(days);
  const daysBad = daysN !== null && (!Number.isInteger(daysN) || daysN < 0);

  const gc = (dry_run: boolean) => {
    if (!dry_run && !confirm("Delete old run folders, worktrees and merged branches?")) return;
    run(async () => {
      const r = await api.gc({ repo_id: repo?.id ?? null, older_than_days: daysN, dry_run });
      setReport({ dry: dry_run, r });
    });
  };

  return (
    <div>
      <div className="section-head">
        <h2>Doctor</h2>
        <button onClick={reload}>Re-check</button>
      </div>
      <ErrorLine error={docErr} />
      {doc && (
        <>
          <div className="row">
            <Badge tone={doc.git_ok ? "green" : "red"}>git {doc.git_version ?? "missing"}</Badge>
            <Badge tone="violet">sandbox: {doc.sandbox_backend}</Badge>
            <Badge>{doc.live_runs} live runs</Badge>
            <span className="muted mono">{doc.hub_home}</span>
          </div>
          <table>
            <thead>
              <tr>
                <th>Provider</th>
                <th>Status</th>
                <th>Binary</th>
                <th>Version</th>
                <th>Detail</th>
              </tr>
            </thead>
            <tbody>
              {doc.providers.map((p) => (
                <tr key={p.driver}>
                  <td>{p.driver}</td>
                  <td>
                    <Badge tone={p.available ? "green" : "red"}>{p.available ? "ready" : "unavailable"}</Badge>
                  </td>
                  <td className="mono small">{p.path ?? p.binary}</td>
                  <td>{p.version ?? "—"}</td>
                  <td className="small">{p.detail ?? ""}</td>
                </tr>
              ))}
            </tbody>
          </table>
          {doc.repo_jigs != null && (
            <details>
              <summary>Repo jigs</summary>
              <pre>{JSON.stringify(doc.repo_jigs, null, 2)}</pre>
            </details>
          )}
        </>
      )}

      <h2>Workspace cleanup</h2>
      <p className="muted">
        Removes finished run folders and worktrees{repo ? ` for ${repo.name}` : ""}. Branches with unapplied work are
        kept.
      </p>
      <div className="row">
        <label>
          Older than (days)
          <input inputMode="numeric" value={days} onChange={(e) => setDays(e.target.value)} />
        </label>
        <button disabled={busy || daysBad} onClick={() => gc(true)}>
          Dry run
        </button>
        <button className="danger" disabled={busy || daysBad} onClick={() => gc(false)}>
          Prune
        </button>
      </div>
      <ErrorLine error={error} />
      {report && (
        <div className="card">
          <strong>{report.dry ? "Dry run — nothing deleted" : "Pruned"}</strong> · scanned {report.r.scanned_runs} runs
          <GcList title="Run folders" items={report.r.removed_dirs} />
          <GcList title="Worktrees" items={report.r.pruned_worktrees} />
          <GcList title="Branches deleted" items={report.r.deleted_branches} />
          <GcList title="Branches kept (unapplied work)" items={report.r.kept_branches} />
        </div>
      )}
    </div>
  );
}

function GcList({ title, items }: { title: string; items: string[] }) {
  return (
    <details open={items.length > 0 && items.length <= 10}>
      <summary>
        {title}: {items.length}
      </summary>
      <ul className="mono small">
        {items.map((i) => (
          <li key={i}>{i}</li>
        ))}
      </ul>
    </details>
  );
}
