const UNITS = ["B", "KB", "MB", "GB", "TB"];

export function formatBytes(value: number | string | null): string {
  let n = Number(value ?? NaN);
  if (!Number.isFinite(n)) return "-";
  let unit = 0;
  while (n >= 1024 && unit < UNITS.length - 1) {
    n /= 1024;
    unit += 1;
  }
  return `${n.toFixed(unit === 0 ? 0 : 1)} ${UNITS[unit]}`;
}

export const formatCount = (value: number | string | null) =>
  value === null ? "-" : Number(value).toLocaleString("en-US");

export const formatDate = (ms: number) =>
  new Date(ms).toLocaleString("en-US", { dateStyle: "medium", timeStyle: "short" });

/** Latency with enough precision to tell 0.2 ms from 2 ms. */
export function formatMs(ms: number): string {
  if (ms < 10) return `${ms.toFixed(ms < 1 ? 2 : 1)} ms`;
  return `${Math.round(ms)} ms`;
}
