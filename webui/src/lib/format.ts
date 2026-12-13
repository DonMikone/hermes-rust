// Display formatters. Timestamps from the backend are epoch seconds (state.db) or ISO strings (cron).
import type { Lang } from "./i18n";

const locale = (lang: Lang) => (lang === "de" ? "de-DE" : "en-US");

export function formatNumber(n: number, lang: Lang): string {
  return new Intl.NumberFormat(locale(lang)).format(n);
}

/** 950 → "950", 12_345 → "12.3K", 4_200_000 → "4.2M". */
export function formatTokens(n: number, lang: Lang): string {
  return new Intl.NumberFormat(locale(lang), { notation: "compact", maximumFractionDigits: 1 }).format(n);
}

export function formatBytes(bytes: number, lang: Lang): string {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let i = 0;
  while (Math.abs(value) >= 1024 && i < units.length - 1) {
    value /= 1024;
    i++;
  }
  const digits = i === 0 ? 0 : 1;
  return `${new Intl.NumberFormat(locale(lang), { maximumFractionDigits: digits, minimumFractionDigits: digits }).format(value)} ${units[i]}`;
}

export function formatCost(usd: number, lang: Lang): string {
  return new Intl.NumberFormat(locale(lang), {
    style: "currency",
    currency: "USD",
    maximumFractionDigits: usd > 0 && usd < 0.01 ? 4 : 2,
  }).format(usd);
}

function toMillis(t: number | string): number {
  return typeof t === "number" ? t * 1000 : Date.parse(t);
}

export function formatDateTime(t: number | string | null | undefined, lang: Lang): string {
  if (t === null || t === undefined || t === "") return "—";
  const ms = toMillis(t);
  if (Number.isNaN(ms)) return String(t);
  return new Intl.DateTimeFormat(locale(lang), { dateStyle: "medium", timeStyle: "short" }).format(ms);
}

/** "5 minutes ago" / "in 2 hours", largest fitting unit. */
export function formatRelative(t: number | string | null | undefined, lang: Lang, now = Date.now()): string {
  if (t === null || t === undefined || t === "") return "—";
  const ms = toMillis(t);
  if (Number.isNaN(ms)) return String(t);
  const seconds = Math.round((ms - now) / 1000);
  const rtf = new Intl.RelativeTimeFormat(locale(lang), { numeric: "auto" });
  const steps: Array<[Intl.RelativeTimeFormatUnit, number]> = [
    ["year", 31_536_000],
    ["month", 2_592_000],
    ["week", 604_800],
    ["day", 86_400],
    ["hour", 3_600],
    ["minute", 60],
  ];
  for (const [unit, size] of steps) {
    if (Math.abs(seconds) >= size) return rtf.format(Math.trunc(seconds / size), unit);
  }
  return rtf.format(seconds, "second");
}

/** 0.42 → "420 ms", 75 → "1m 15s", 3_700 → "1h 1m". */
export function formatDuration(seconds: number): string {
  if (seconds < 1) return `${Math.round(seconds * 1000)} ms`;
  if (seconds < 60) return `${Number(seconds.toFixed(1))}s`;
  const s = Math.round(seconds);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  return h ? `${h}h ${m}m` : `${m}m ${s % 60}s`;
}

export type LogLevel = "error" | "warning" | "info" | "debug";

// upstream web/src/lib/log-classify.ts: the hermes_logging level token at the line head wins, so
// payload text ("parse_errors=0", "errors.log") cannot paint an INFO line red.
const LEVEL_TOKEN_RE = /^\d{4}-\d{2}-\d{2}[ T][\d:,.]+\s+(DEBUG|INFO|WARNING|WARN|ERROR|CRITICAL|FATAL)\b/;

export function classifyLogLine(line: string): LogLevel {
  const token = LEVEL_TOKEN_RE.exec(line)?.[1];
  if (token) {
    if (token === "ERROR" || token === "CRITICAL" || token === "FATAL") return "error";
    if (token === "WARNING" || token === "WARN") return "warning";
    return token === "DEBUG" ? "debug" : "info";
  }
  const upper = line.toUpperCase();
  if (/\b(ERROR|CRITICAL|FATAL)\b/.test(upper) || upper.startsWith("TRACEBACK (")) return "error";
  if (/\b(WARNING|WARN)\b/.test(upper)) return "warning";
  return /\bDEBUG\b/.test(upper) ? "debug" : "info";
}

/** `u` when it is an absolute http(s) URL, else null (never open `javascript:` and friends). */
export function webUrl(u: string): string | null {
  try {
    const p = new URL(u).protocol;
    return p === "https:" || p === "http:" ? u : null;
  } catch {
    return null;
  }
}
