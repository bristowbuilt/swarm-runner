import { useEffect, useMemo, useState } from "react";
import { api, connectEvents, errMsg, HubError, onUnauthorized, type WsStatus } from "./api";
import { Babysit } from "./Babysit";
import { Decisions } from "./Decisions";
import { Doctor } from "./Doctor";
import { Runs } from "./Runs";
import type { HubRepoEntry } from "./types";
import { Badge, createLiveBus, ErrorLine, useAction, useLive } from "./ui";

type Tab = "runs" | "decisions" | "babysit" | "doctor";
const TABS: [Tab, string][] = [
  ["runs", "Runs"],
  ["decisions", "Decisions"],
  ["babysit", "PR Babysit"],
  ["doctor", "Doctor & GC"],
];

interface NavTarget {
  repo_id?: string;
  tab?: string;
  run_id?: string | null;
}

declare global {
  interface Window {
    __TAURI__?: {
      core?: { invoke?: <T>(cmd: string, args?: unknown) => Promise<T> };
      event?: { listen?: (name: string, cb: (e: { payload: unknown }) => void) => Promise<() => void> };
    };
    __swarmDesktopNavigate?: (target: unknown) => void;
  }
}

const tabFor = (t: string | undefined): Tab => {
  const s = (t ?? "").toLowerCase();
  if (s.includes("decision")) return "decisions";
  if (s.includes("babysit") || s === "pr") return "babysit";
  if (s.includes("doctor") || s.includes("gc")) return "doctor";
  return "runs";
};

/** `#desktop?repo=<id>&run=<id>`: the desktop shell's deep link, read once on load. */
function initialTarget(): { repo: string | null; run: string | null } {
  const hash = window.location.hash;
  if (!hash.startsWith("#desktop?")) return { repo: null, run: null };
  const params = new URLSearchParams(hash.slice("#desktop?".length));
  return { repo: params.get("repo"), run: params.get("run") };
}

export function App() {
  const [ws, setWs] = useState<WsStatus>("connecting");
  const live = useMemo(createLiveBus, []);
  const [tab, setTab] = useState<Tab>("runs");
  const [repoId, setRepoId] = useState<string | null>(() => initialTarget().repo);
  const [runId, setRunId] = useState<string | null>(() => initialTarget().run);
  const [needsAuth, setNeedsAuth] = useState(false);

  useEffect(() => connectEvents(live.emit, setWs), [live]);
  useEffect(() => {
    onUnauthorized(() => setNeedsAuth(true));
    return () => onUnauthorized(null);
  }, []);

  /** Shows a run and selects its repo in the sidebar. */
  const openRun = (id: string) => {
    setTab("runs");
    setRunId(id);
    api.snapshot(id).then(
      (s) => setRepoId(s.run.repo_id),
      () => undefined,
    );
  };

  const [health, healthErr, reloadHealth] = useLive(api.health, [], live, (e) => e.event === "run_state_changed" || e.event === "run_completed");
  useEffect(() => {
    const t = setInterval(reloadHealth, 15_000);
    return () => clearInterval(t);
  }, [reloadHealth]);
  const [repoData, repoErr, reloadRepos] = useLive(api.listRepos, [], live, () => false);
  const repos = repoData?.repos ?? [];
  const [decData] = useLive(() => api.listDecisions(), [], live, (e) => e.event.startsWith("decision_"));
  const pending = decData?.decisions.filter((d) => d.card.status === "pending").length ?? 0;

  useEffect(() => {
    if (!repoId && repos.length) setRepoId(repos[0].id);
    if (repoId && repoData && !repos.some((r) => r.id === repoId)) setRepoId(repos[0]?.id ?? null);
  }, [repoData, repoId, repos]);

  // Desktop deep-link hook (Tauri shell); absent in a plain browser.
  useEffect(() => {
    const navigate = (raw: unknown) => {
      const t = (raw ?? {}) as NavTarget;
      if (t.repo_id) setRepoId(t.repo_id);
      setTab(tabFor(t.tab));
      setRunId(t.run_id ?? null);
    };
    window.__swarmDesktopNavigate = navigate;
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    window.__TAURI__?.event?.listen?.("swarm:navigate", (e) => navigate(e.payload)).then(
      (u) => (cancelled ? u() : (unlisten = u)),
      () => undefined,
    );
    return () => {
      cancelled = true;
      unlisten?.();
      if (window.__swarmDesktopNavigate === navigate) delete window.__swarmDesktopNavigate;
    };
  }, []);

  const repo = repos.find((r) => r.id === repoId) ?? null;
  const healthy = health?.ok && !healthErr;

  if (needsAuth) return <SignIn />;

  return (
    <div className="shell">
      <aside className="sidebar">
        <div className="brand">Swarm Hub</div>
        <ErrorLine error={repoErr} />
        <RepoList
          repos={repos}
          selected={repoId}
          onSelect={(id) => {
            setRepoId(id);
            setRunId(null);
          }}
          reload={reloadRepos}
        />
        <RegisterRepo onAdded={(r) => (reloadRepos(), setRepoId(r.id))} />
      </aside>
      <main className="main">
        <header className="topbar">
          <nav className="tabs">
            {TABS.map(([id, name]) => (
              <button key={id} className={tab === id ? "active" : ""} onClick={() => setTab(id)}>
                {name}
                {id === "decisions" && pending > 0 && <Badge tone="amber">{pending}</Badge>}
              </button>
            ))}
          </nav>
          <div className="status">
            <Badge tone={healthy ? "green" : "red"}>
              {healthy ? `Hub ${health.version} · ${health.active_runs} active` : "Hub offline"}
            </Badge>
            <Badge tone={ws === "open" ? "green" : ws === "connecting" ? "amber" : "red"}>
              <span className="dot" /> {ws === "open" ? "Live" : ws === "connecting" ? "Connecting" : "Disconnected"}
            </Badge>
          </div>
        </header>
        <section className="content">
          {tab === "runs" &&
            (repo ? (
              <Runs repo={repo} runId={runId} setRunId={setRunId} live={live} />
            ) : (
              <p className="muted">Register a repo to start.</p>
            ))}
          {tab === "decisions" && <Decisions live={live} onOpenRun={openRun} />}
          {tab === "babysit" &&
            (repo ? <Babysit repo={repo} live={live} /> : <p className="muted">Select a repo.</p>)}
          {tab === "doctor" && <Doctor repo={repo} />}
        </section>
      </main>
    </div>
  );
}

function RepoList(props: {
  repos: HubRepoEntry[];
  selected: string | null;
  onSelect: (id: string) => void;
  reload: () => void;
}) {
  const [busy, error, run] = useAction();
  const patchRepo = (
    id: string,
    body: {
      github_enabled?: boolean;
      auto_land_pr?: boolean;
      auto_babysit_pr?: boolean;
      default_base_branch?: string;
    },
  ) => run(() => api.patchRepo(id, body)).then((ok) => ok && props.reload());
  return (
    <div className="repos">
      <ErrorLine error={error} />
      {props.repos.map((r) => (
        <div key={r.id} className={`repo ${r.id === props.selected ? "active" : ""}`}>
          <button className="repo-name" onClick={() => props.onSelect(r.id)} title={r.path}>
            {r.name}
            <small>{r.default_base_branch}</small>
          </button>
          <div className="repo-actions">
            <label title="Allow opening GitHub pull requests for this repo">
              <input
                type="checkbox"
                checked={r.github_enabled}
                disabled={busy}
                onChange={(e) =>
                  patchRepo(
                    r.id,
                    e.target.checked
                      ? { github_enabled: true }
                      : { github_enabled: false, auto_land_pr: false, auto_babysit_pr: false },
                  )
                }
              />
              GitHub PRs
            </label>
            <button
              className="link danger"
              disabled={busy}
              onClick={() => {
                if (!confirm(`Remove ${r.name} from the Hub? Files on disk are not touched.`)) return;
                run(async () => {
                  try {
                    await api.deleteRepo(r.id);
                  } catch (e) {
                    if (e instanceof HubError && e.status === 409) throw new Error(`Can't remove ${r.name}: ${e.message}`);
                    throw e;
                  }
                }).then((ok) => ok && props.reload());
              }}
            >
              Remove
            </button>
          </div>
          {r.github_enabled && (
            <div className="repo-actions">
              <label title="Automatically open a GitHub pull request when a run completes">
                <input
                  type="checkbox"
                  checked={r.auto_land_pr}
                  disabled={busy}
                  onChange={(e) =>
                    patchRepo(
                      r.id,
                      e.target.checked
                        ? { auto_land_pr: true, auto_babysit_pr: false }
                        : { auto_land_pr: false, auto_babysit_pr: false },
                    )
                  }
                />
                Auto-land
              </label>
              <label title="Automatically start a PR babysitter after auto-landing">
                <input
                  type="checkbox"
                  checked={r.auto_land_pr && r.auto_babysit_pr}
                  disabled={busy || !r.auto_land_pr}
                  onChange={(e) =>
                    patchRepo(r.id, {
                      auto_land_pr: r.auto_land_pr,
                      auto_babysit_pr: e.target.checked,
                    })
                  }
                />
                Auto-babysit
              </label>
            </div>
          )}
        </div>
      ))}
    </div>
  );
}

function RegisterRepo({ onAdded }: { onAdded: (r: HubRepoEntry) => void }) {
  const [path, setPath] = useState("");
  const [name, setName] = useState("");
  const [busy, error, run, setError] = useAction();
  const invoke = window.__TAURI__?.core?.invoke;

  const add = (p: string) =>
    run(async () => {
      const r = await api.addRepo(p.trim(), name.trim() || null);
      setPath("");
      setName("");
      onAdded(r);
    });

  const browse = async () => {
    try {
      const picked = await invoke!<string | null>("pick_repo_folder");
      if (picked) setPath(picked);
    } catch (e) {
      setError(`Folder picker failed: ${String(e)}`);
    }
  };

  return (
    <form
      className="register"
      onSubmit={(e) => {
        e.preventDefault();
        if (path.trim()) add(path);
      }}
    >
      <div className="label">Register repo</div>
      <div className="row">
        <input placeholder="/path/to/repo" value={path} onChange={(e) => setPath(e.target.value)} />
        {invoke && (
          <button type="button" onClick={browse}>
            Browse…
          </button>
        )}
      </div>
      <input placeholder="Name (optional)" value={name} onChange={(e) => setName(e.target.value)} />
      <button className="primary" disabled={busy || !path.trim()}>
        Add repo
      </button>
      <ErrorLine error={error} />
    </form>
  );
}

/** Shown when the Hub answers 401: trade the Hub token for its session cookie, then reload. */
function SignIn() {
  const [token, setToken] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const submit = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.authWithToken(token);
      window.location.reload();
    } catch (e) {
      setError(e instanceof HubError && e.status === 401 ? "That token is not this Hub's." : errMsg(e));
      setBusy(false);
    }
  };
  return (
    <div className="modal-backdrop">
      <form
        className="modal"
        onSubmit={(e) => {
          e.preventDefault();
          if (token.trim()) submit();
        }}
      >
        <h2>Sign in to the Hub</h2>
        <p>
          Paste the Hub token from <code>&lt;hub_home&gt;/hub.token</code> (by default{" "}
          <code>~/.swarm-runner/hub.token</code>), or open the <code>/auth?token=…</code> link that{" "}
          <code>swarm-runner hub</code> printed.
        </p>
        <input autoFocus placeholder="Hub token" value={token} onChange={(e) => setToken(e.target.value)} />
        <ErrorLine error={error} />
        <div className="row end">
          <button className="primary" disabled={busy || !token.trim()}>
            Sign in
          </button>
        </div>
      </form>
    </div>
  );
}
