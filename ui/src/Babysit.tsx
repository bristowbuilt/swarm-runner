import { useEffect, useState } from "react";
import { api } from "./api";
import type { DomainEvent, HubRepoEntry } from "./types";
import { ErrorLine, StateBadge, short, useAction, useLive, when } from "./ui";

const LIVE = new Set(["watching", "fixing"]);

export function Babysit(props: { repo: HubRepoEntry; event: DomainEvent | null }) {
  const { repo } = props;
  const [data, loadErr, reload] = useLive(() => api.listBabysitters(repo.id), [repo.id], props.event, () => false);
  const [pr, setPr] = useState("");
  const [rounds, setRounds] = useState("3");
  const [busy, error, run] = useAction();
  const prN = Number(pr);
  const roundsN = Number(rounds);
  const valid = Number.isInteger(prN) && prN > 0 && Number.isInteger(roundsN) && roundsN >= 0;
  const list = data?.babysitters ?? [];
  const anyLive = list.some((b) => LIVE.has(b.state));

  // Babysitter progress is not on the WS stream; poll while any watcher is live.
  useEffect(() => {
    if (!anyLive) return;
    const t = setInterval(reload, 10_000);
    return () => clearInterval(t);
  }, [anyLive, reload]);

  const act = (fn: () => Promise<unknown>) => run(fn).then(reload);

  return (
    <div>
      <h2>PR Babysit · {repo.name}</h2>
      {!repo.github_enabled && <div className="banner amber">GitHub PRs are off for this repo. Turn them on in the sidebar.</div>}
      <form
        className="row"
        onSubmit={(e) => {
          e.preventDefault();
          act(async () => {
            await api.startBabysitter({ repo_id: repo.id, pr_number: prN, max_fix_rounds: roundsN });
            setPr("");
          });
        }}
      >
        <label>
          PR number
          <input inputMode="numeric" value={pr} onChange={(e) => setPr(e.target.value)} placeholder="123" />
        </label>
        <label>
          Max fix rounds
          <input inputMode="numeric" value={rounds} onChange={(e) => setRounds(e.target.value)} />
        </label>
        <button className="primary" disabled={busy || !valid}>
          Start watching
        </button>
      </form>
      <ErrorLine error={error ?? loadErr} />
      {data && list.length === 0 && <p className="muted">No PRs being watched.</p>}
      {list.length > 0 && (
        <table>
          <thead>
            <tr>
              <th>PR</th>
              <th>State</th>
              <th>Fix rounds</th>
              <th>Head</th>
              <th>Base</th>
              <th>Last error</th>
              <th>Updated</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {list.map((b) => (
              <tr key={b.id}>
                <td>#{b.pr_number}</td>
                <td>
                  <StateBadge state={b.state} />
                </td>
                <td>
                  {b.fix_rounds_used} / {b.max_fix_rounds}
                </td>
                <td className="mono">{short(b.head_sha)}</td>
                <td className="mono">{b.base_branch}</td>
                <td className="small">{b.last_error ?? "—"}</td>
                <td>{when(b.updated_at_utc)}</td>
                <td className="nowrap">
                  <button disabled={busy || !LIVE.has(b.state)} onClick={() => act(() => api.stepBabysitter(b.id))}>
                    Step
                  </button>
                  <button disabled={busy || !LIVE.has(b.state)} onClick={() => act(() => api.babysitterAction(b.id, "stop"))}>
                    Stop
                  </button>
                  <button
                    disabled={busy || LIVE.has(b.state) || b.state === "merged"}
                    onClick={() => act(() => api.babysitterAction(b.id, "restart"))}
                  >
                    Restart
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </div>
  );
}
