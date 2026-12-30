export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB", "PB"];
  let value = bytes;
  let idx = 0;
  while (value >= 1024 && idx < units.length - 1) {
    value /= 1024;
    idx++;
  }
  const decimals = idx === 0 ? 0 : value >= 100 ? 1 : 2;
  return `${value.toFixed(decimals)} ${units[idx]}`;
}

/** Always signed, e.g. "+1.20 GB". */
export function formatDelta(bytes: number): string {
  if (bytes === 0) return "0 B";
  return (bytes > 0 ? "+" : "−") + formatBytes(Math.abs(bytes));
}

export function formatCount(count: number): string {
  return count.toLocaleString("en-US");
}

export function formatPercent(pct: number): string {
  if (!Number.isFinite(pct) || pct <= 0) return "0.0%";
  if (pct < 0.1) return "<0.1%";
  return `${pct.toFixed(1)}%`;
}

export function formatMtime(unixMs: number): string {
  if (!unixMs || unixMs <= 0) return "—";
  const d = new Date(unixMs);
  if (Number.isNaN(d.getTime())) return "—";
  return d.toLocaleString(undefined, {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}
