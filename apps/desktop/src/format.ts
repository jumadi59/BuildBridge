export function bytes(n: number | null | undefined): string {
  if (n == null) return "unknown";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let v = n, i = 0;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

const ACTIVE = new Set(["RECEIVING", "QUEUED", "PREFLIGHT", "PREPARING", "BUILDING", "PACKAGING", "ARTIFACTS_READY", "UPLOADING", "APPLE_PROCESSING", "DISTRIBUTING"]);
export const isTerminal = (state: string) =>
  ["COMPLETED", "FAILED", "CANCELLED", "INTERRUPTED", "TESTFLIGHT_READY"].includes(state);
export const isActive = (state: string) => ACTIVE.has(state);

/** Never render anything that looks like a secret even if a log line contains it. */
export function scrub(line: string): string {
  return line
    .replace(/-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(-----END [A-Z ]*PRIVATE KEY-----|$)/g, "[redacted key]")
    .replace(/(token|secret|password|authorization)(["'\s:=]+)([A-Za-z0-9._\-+/=]{8,})/gi, "$1$2[redacted]");
}
