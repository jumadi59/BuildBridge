import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { AlertCircle, LoaderCircle, type LucideIcon } from "lucide-react";
import { classify } from "./api";
import { isActive, scrub } from "./format";

export function useErr() {
  const [error, setError] = useState<string | null>(null);
  const run = useCallback(async <T,>(f: () => Promise<T>): Promise<T | undefined> => {
    try {
      const value = await f();
      setError(null);
      return value;
    } catch (e) {
      setError(String(e));
      return undefined;
    }
  }, []);
  return { error, run };
}

export function Banner({ error }: { error: string | null }) {
  if (!error) return null;
  const kind = classify(error);
  const message =
    kind === "offline"
      ? "Worker unreachable. Check your network and make sure the agent is running."
      : kind === "auth"
        ? "This device is no longer authorized. Pair it again in Pairing."
        : scrub(error);
  return (
    <div role="alert" className="alert">
      <AlertCircle size={17} />
      {message}
    </div>
  );
}

// Never overlap requests: in particular, two readers of the same event cursor duplicate log lines.
export function usePoll(fn: () => Promise<void>, delay: number) {
  const latest = useRef(fn);
  latest.current = fn;
  useEffect(() => {
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    async function tick() {
      try {
        await latest.current();
      } finally {
        if (!stopped) timer = setTimeout(tick, delay);
      }
    }
    timer = setTimeout(tick, 0);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [delay]);
}

export function Heading({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <div className="row heading">
      <h1>{title}</h1>
      <div className="actions">{children}</div>
    </div>
  );
}
export function Loading() {
  return (
    <div role="status" className="loading">
      <LoaderCircle className="spin" />
      Loading…
    </div>
  );
}
export function Status({ value }: { value: string }) {
  const state = value.toUpperCase();
  const color = ["READY", "ONLINE", "COMPLETED", "PASS", "TESTFLIGHT_READY"].includes(state)
    ? "green"
    : ["FAILED", "INTERRUPTED", "FAIL", "ERROR", "AUTH"].includes(state)
      ? "red"
      : ["NEEDS_ACTION", "OFFLINE", "WARN", "QUEUED"].includes(state)
        ? "amber"
        : isActive(state)
          ? "blue"
          : "";
  return <span className={"status " + color}>{value.toLowerCase().replaceAll("_", " ")}</span>;
}
export function Empty({
  icon: Icon,
  title,
  children,
}: {
  icon: LucideIcon;
  title: string;
  children?: ReactNode;
}) {
  return (
    <div className="empty">
      <Icon size={28} />
      <b>{title}</b>
      {children}
    </div>
  );
}
export function Metric({
  icon: Icon,
  label,
  value,
  tone = "",
}: {
  icon: LucideIcon;
  label: string;
  value: ReactNode;
  tone?: string;
}) {
  return (
    <div className="metric">
      <span className={"tile " + tone}>
        <Icon size={19} />
      </span>
      <div>
        <span>{label}</span>
        <strong>{value}</strong>
      </div>
    </div>
  );
}
export function Search({
  value,
  set,
  placeholder,
}: {
  value: string;
  set: (v: string) => void;
  placeholder: string;
}) {
  return (
    <input
      className="search"
      type="search"
      placeholder={placeholder}
      aria-label={placeholder}
      value={value}
      onChange={(e) => set(e.target.value)}
    />
  );
}
