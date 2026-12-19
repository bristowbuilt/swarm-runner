import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { errMsg } from "./api";
import type { DomainEvent } from "./types";

export const usd = (n: number | null | undefined) => (n == null ? "—" : `$${n.toFixed(2)}`);
export const num = (n: number) => n.toLocaleString();
export const short = (sha: string | null | undefined) => (sha ? sha.slice(0, 8) : "—");
export const when = (iso: string | null | undefined) => (iso ? new Date(iso).toLocaleString() : "—");
export const label = (s: string) => s.replace(/_/g, " ");

export function Badge({ tone = "", children }: { tone?: string; children: ReactNode }) {
  return <span className={`badge ${tone}`}>{children}</span>;
}

const STATE_TONE: Record<string, string> = {
  running: "blue",
  working: "blue",
  watching: "blue",
  fixing: "amber",
  planning: "blue",
  final_verification: "blue",
  blind_council: "violet",
  paused: "amber",
  pending: "amber",
  completed: "green",
  merged: "green",
  approved: "green",
  ready: "green",
  passed: "green",
  cancelled: "grey",
  closed: "grey",
  retired: "grey",
  rejected: "red",
  failed: "red",
  escalated: "red",
};
export const StateBadge = ({ state }: { state: string }) => <Badge tone={STATE_TONE[state] ?? ""}>{label(state)}</Badge>;

export function ErrorLine({ error }: { error: string | null }) {
  return error ? <div className="error">{error}</div> : null;
}

/** Hub events fanned out to every listener, each event once (`null` = refetch everything). */
export interface LiveBus {
  emit: (e: DomainEvent | null) => void;
  subscribe: (fn: (e: DomainEvent | null) => void) => () => void;
}

export function createLiveBus(): LiveBus {
  const listeners = new Set<(e: DomainEvent | null) => void>();
  return {
    emit: (e) => listeners.forEach((fn) => fn(e)),
    subscribe: (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
  };
}

/**
 * Loads data with `load`, reloads when `deps` change, after a reconnect or lag (`null` on the
 * bus) and (throttled) when an event passes `relevant`. Every event is seen, even in bursts.
 * Returns [data, error, reload].
 */
export function useLive<T>(
  load: () => Promise<T>,
  deps: unknown[],
  live: LiveBus | null,
  relevant: (e: DomainEvent) => boolean,
): [T | null, string | null, () => void] {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<string | null>(null);
  const loadRef = useRef(load);
  loadRef.current = load;
  const seq = useRef(0);
  const reload = useCallback(() => {
    const mine = ++seq.current; // drop responses superseded by a newer reload
    loadRef.current().then(
      (d) => {
        if (mine !== seq.current) return;
        setData(d);
        setError(null);
      },
      (e) => mine === seq.current && setError(errMsg(e)),
    );
  }, []);
  useEffect(() => {
    setData(null);
    reload();
  }, deps);
  const relevantRef = useRef(relevant);
  relevantRef.current = relevant;
  const pending = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(
    () =>
      live?.subscribe((e) => {
        // Throttle: one reload per 300ms burst, never starved by a steady event stream.
        if (pending.current || (e !== null && !relevantRef.current(e))) return;
        pending.current = setTimeout(() => {
          pending.current = null;
          reload();
        }, 300);
      }),
    [live, reload],
  );
  useEffect(() => () => clearTimeout(pending.current ?? undefined), []);
  return [data, error, reload];
}

/** Wraps an async action with busy + error state. */
export function useAction(): [boolean, string | null, (fn: () => Promise<unknown>) => Promise<boolean>, (e: string | null) => void] {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const run = useCallback(async (fn: () => Promise<unknown>) => {
    setBusy(true);
    setError(null);
    try {
      await fn();
      return true;
    } catch (e) {
      setError(errMsg(e));
      return false;
    } finally {
      setBusy(false);
    }
  }, []);
  return [busy, error, run, setError];
}
