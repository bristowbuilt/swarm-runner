import type {
  ApplyResult,
  DoctorResponse,
  DomainEvent,
  GcReport,
  Health,
  HubDecisionEntry,
  HubRepoEntry,
  HubRunEntry,
  LaunchRunResponse,
  PrBabysitterRecord,
  PullRequestInfo,
  ResolveDecisionBody,
  Rigour,
  RunSnapshotResponse,
} from "./types";

export class HubError extends Error {
  constructor(
    message: string,
    readonly status: number,
    readonly code: string,
  ) {
    super(message);
  }
}

export const isUnauthorizedError = (e: unknown) => e instanceof HubError && e.status === 401;

let unauthorized: (() => void) | null = null;
/** Called whenever the Hub answers 401 (no or wrong Hub token). */
export function onUnauthorized(fn: (() => void) | null) {
  unauthorized = fn;
}

async function req<T>(method: string, path: string, body?: unknown): Promise<T> {
  const res = await fetch(path, {
    method,
    credentials: "same-origin",
    headers: body === undefined ? undefined : { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (res.status === 401) unauthorized?.();
  const text = await res.text();
  let data: unknown = null;
  try {
    data = text ? JSON.parse(text) : null;
  } catch {
    // non-JSON body; fall through to the status check
  }
  if (!res.ok) {
    const e = (data ?? {}) as { error?: string; code?: string };
    throw new HubError(e.error ?? (text || res.statusText), res.status, e.code ?? `http_${res.status}`);
  }
  return data as T;
}

const q = (params: Record<string, string | undefined>) => {
  const s = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) if (v) s.set(k, v);
  const out = s.toString();
  return out ? `?${out}` : "";
};
const enc = encodeURIComponent;
type Ok = { ok: true };

export const api = {
  health: () => req<Health>("GET", "/health"),
  /** Swaps the Hub token (`<hub_home>/hub.token`) for the Hub's HttpOnly session cookie. */
  authWithToken: (token: string) => req<Ok>("POST", "/auth", { token: token.trim() }),

  listRepos: () => req<{ repos: HubRepoEntry[] }>("GET", "/api/repos"),
  addRepo: (path: string, name?: string | null) => req<HubRepoEntry>("POST", "/api/repos", { path, name: name ?? null }),
  patchRepo: (
    id: string,
    body: {
      github_enabled?: boolean;
      auto_land_pr?: boolean;
      auto_babysit_pr?: boolean;
      default_base_branch?: string;
    },
  ) => req<HubRepoEntry>("PATCH", `/api/repos/${enc(id)}`, body),
  deleteRepo: (id: string) => req<{ deleted: true }>("DELETE", `/api/repos/${enc(id)}`),

  listRuns: (repo_id?: string) => req<{ runs: HubRunEntry[] }>("GET", `/api/runs${q({ repo_id })}`),
  createRun: (body: {
    repo_id: string;
    title: string;
    goal: string;
    rigour: Rigour;
    max_cost_usd?: number | null;
    opt_in_flags?: string[];
  }) => req<LaunchRunResponse>("POST", "/api/runs", body),
  snapshot: (id: string) => req<RunSnapshotResponse>("GET", `/api/runs/${enc(id)}/snapshot`),
  runAction: (id: string, action: "pause" | "resume" | "cancel") => req<Ok>("POST", `/api/runs/${enc(id)}/${action}`),
  apply: (id: string) => req<ApplyResult>("POST", `/api/runs/${enc(id)}/apply`),
  steer: (id: string, channel: string, message: string) =>
    req<Ok>("POST", `/api/runs/${enc(id)}/steer`, { channel, message }),
  ticketAction: (id: string, ticketId: string, action: "retry" | "cancel") =>
    req<Ok>("POST", `/api/runs/${enc(id)}/tickets/${enc(ticketId)}/${action}`),
  prLand: (id: string, draft?: boolean) => req<PullRequestInfo>("POST", `/api/runs/${enc(id)}/pr-land`, { draft }),

  listDecisions: (run_id?: string) =>
    req<{ decisions: HubDecisionEntry[] }>("GET", `/api/decisions${q({ run_id })}`),
  resolveDecision: (runId: string, cardId: string, body: ResolveDecisionBody) =>
    req<Ok>("POST", `/api/runs/${enc(runId)}/decisions/${enc(cardId)}/resolve`, body),

  listBabysitters: (repo_id?: string) =>
    req<{ babysitters: PrBabysitterRecord[] }>("GET", `/api/pr-babysitters${q({ repo_id })}`),
  startBabysitter: (body: { repo_id: string; pr_number: number; run_id?: string | null; max_fix_rounds?: number }) =>
    req<PrBabysitterRecord>("POST", "/api/pr-babysitters", body),
  stepBabysitter: (id: string) =>
    req<{ action: unknown; record: PrBabysitterRecord }>("POST", `/api/pr-babysitters/${enc(id)}/step`),
  babysitterAction: (id: string, action: "stop" | "restart") =>
    req<PrBabysitterRecord>("POST", `/api/pr-babysitters/${enc(id)}/${action}`),

  gc: (body: { repo_id?: string | null; older_than_days?: number | null; dry_run: boolean }) =>
    req<GcReport>("POST", "/api/gc", body),
  doctor: (repo_id?: string) => req<DoctorResponse>("GET", `/api/doctor${q({ repo_id })}`),
};

export type WsStatus = "connecting" | "open" | "closed";

/**
 * Subscribes to `/ws` with exponential-backoff reconnect. `onEvent(null)` means "events may have
 * been missed, refetch everything": sent on every (re)open and when the Hub reports `lagged`.
 * Returns an unsubscribe function.
 */
export function connectEvents(onEvent: (e: DomainEvent | null) => void, onStatus: (s: WsStatus) => void): () => void {
  let ws: WebSocket | null = null;
  let delay = 500;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let stopped = false;

  const open = () => {
    if (stopped) return;
    onStatus("connecting");
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    ws = new WebSocket(`${proto}//${location.host}/ws`);
    ws.onopen = () => {
      delay = 500;
      onStatus("open");
      onEvent(null);
    };
    ws.onmessage = (m) => {
      try {
        const e = JSON.parse(String(m.data)) as DomainEvent;
        if (e && e.event === "lagged") onEvent(null);
        else if (e && typeof e.event === "string") onEvent(e);
      } catch {
        // ignore malformed frames
      }
    };
    ws.onclose = () => {
      onStatus("closed");
      if (stopped) return;
      timer = setTimeout(open, delay);
      delay = Math.min(delay * 2, 30_000);
    };
    ws.onerror = () => ws?.close();
  };
  open();
  return () => {
    stopped = true;
    clearTimeout(timer);
    ws?.close();
  };
}

export const errMsg = (e: unknown) => (e instanceof Error ? e.message : String(e));
