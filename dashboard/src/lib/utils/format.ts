// Small presentation helpers shared across pages and components.
import type { IconName } from '../components/ui/Icon.svelte';
import { ingestBaseUrl } from '../config/env';
import { localeStore } from '../i18n/locale.svelte';
import { compactFormat, relativeFormat } from '../i18n/formatters';
import { t } from '../i18n';

// --- app types ------------------------------------------------------------

/**
 * Lucide icon name for an app_type, used in switchers and app lists. Lucide has
 * no brand marks, so the mobile platforms share the generic `smartphone` glyph.
 */
export function appTypeIcon(type: string): IconName {
  switch (type) {
    case 'web':
      return 'globe';
    case 'flutter':
    case 'ios':
    case 'android':
    case 'react_native':
      return 'smartphone';
    case 'node':
      return 'server';
    case 'python':
      return 'braces';
    case 'csharp':
      return 'hash';
    default:
      return 'package';
  }
}

/** Human label for an app_type. */
export function appTypeLabel(type: string): string {
  switch (type) {
    case 'web':
      return 'Web';
    case 'flutter':
      return 'Flutter';
    case 'ios':
      return 'iOS';
    case 'android':
      return 'Android';
    case 'react_native':
      return 'React Native';
    case 'node':
      return 'Node.js';
    case 'python':
      return 'Python';
    case 'csharp':
      return 'C#';
    default:
      return type;
  }
}

/** The selectable app types, in menu order. */
export const APP_TYPES: { value: string; label: string }[] = [
  { value: 'web', label: 'Web' },
  { value: 'flutter', label: 'Flutter' },
  { value: 'ios', label: 'iOS' },
  { value: 'android', label: 'Android' },
  { value: 'react_native', label: 'React Native' },
  { value: 'node', label: 'Node.js' },
  { value: 'python', label: 'Python' },
  { value: 'csharp', label: 'C#' },
];

/**
 * Build the ingest DSN for an environment:
 * `http(s)://<public_key>@<ingest_host>/<environment_id>`.
 *
 * The ingest edge authenticates on the key alone and discards this path segment,
 * so the id is documentation rather than routing — but it should name the thing
 * the key actually belongs to.
 */
export function buildDsn(publicKey: string, environmentId: string): string {
  try {
    const u = new URL(ingestBaseUrl);
    return `${u.protocol}//${publicKey}@${u.host}/${environmentId}`;
  } catch {
    // `ingestBaseUrl` failed to parse as a URL, so there is no working DSN to
    // build. This string is not a valid DSN — no SDK can parse it (no scheme,
    // userinfo stuffed into the path) — it exists only so the malformed
    // `INGEST_BASE_URL` / `VITE_INGEST_BASE_URL` value is visible in the UI as
    // a diagnostic, instead of the function throwing or returning nothing.
    return `${ingestBaseUrl}/${publicKey}@${environmentId}`;
  }
}


const RELATIVE_UNITS: Array<[Intl.RelativeTimeFormatUnit, number]> = [
  ['year', 60 * 60 * 24 * 365],
  ['month', 60 * 60 * 24 * 30],
  ['week', 60 * 60 * 24 * 7],
  ['day', 60 * 60 * 24],
  ['hour', 60 * 60],
  ['minute', 60],
  ['second', 1],
];

/**
 * "3 minutes ago", "just now", "in 2 hours" — and their Arabic equivalents.
 *
 * `Intl.RelativeTimeFormat` supplies the wording for every unit in both
 * languages, including Arabic's dual and paucal forms ("قبل يومين", "قبل 3
 * أيام"), so the only string this file owns is the sub-five-second case that
 * `Intl` has no concept of.
 *
 * The formatter is fetched per call rather than hoisted: it is memoized by
 * locale in `i18n/formatters.ts`, so this stays one lookup, while a
 * module-level constant would pin every timestamp to whichever locale was
 * active at import time.
 */
export function relativeTime(input: string | number | Date | null | undefined): string {
  if (input === null || input === undefined) return '—';
  const then = new Date(input).getTime();
  if (Number.isNaN(then)) return '—';
  const diffSeconds = (then - Date.now()) / 1000;
  const abs = Math.abs(diffSeconds);
  if (abs < 5) return t('time.justNow');
  const rtf = relativeFormat(localeStore.locale);
  for (const [unit, secs] of RELATIVE_UNITS) {
    if (abs >= secs || unit === 'second') {
      return rtf.format(Math.round(diffSeconds / secs), unit);
    }
  }
  return t('time.justNow');
}

/** Absolute, human date-time for tooltips / detail rows. */
export function formatDateTime(input: string | number | Date | null | undefined): string {
  if (input === null || input === undefined) return '—';
  const d = new Date(input);
  if (Number.isNaN(d.getTime())) return '—';
  // The active locale, not the browser's — see `absolute()` below.
  return d.toLocaleString(localeStore.tag, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
  });
}

/**
 * Absolute date-time down to the second — for rows where the exact instant is
 * the point, like an issue's occurrence list.
 *
 * Deliberately NOT folded into `formatDateTime`: that one backs the summary
 * fields ("First seen", "Last seen") and a dozen tooltips, where a trailing
 * `:07` is noise. Two call sites with genuinely different precision needs.
 */
export function formatDateTimeSeconds(input: string | number | Date | null | undefined): string {
  return absolute(input, {});
}

/**
 * Same instant, plus the viewer's timezone — tooltip-only, where there is room
 * to spell out which clock the column is showing before someone lines these
 * timestamps up against a server log.
 */
export function formatDateTimeZone(input: string | number | Date | null | undefined): string {
  return absolute(input, { timeZoneName: 'short' });
}

/**
 * `yyyy-MM-DD HH:mm:ss` in the viewer's local time — the absolute half of the
 * TimeValue toggle.
 *
 * Deliberately NOT `toLocaleString`: the other three absolute formatters here
 * are locale-formatted ("Aug 6, 2026, 02:15:07 PM"), which is right for prose
 * but wrong for a value someone is lining up against a log line. This one is
 * fixed-width and sortable, so a column of them reads as a column.
 *
 * Local rather than UTC because `relativeTime` and `formatDateTime` are both
 * local: toggling changes precision, never the instant's apparent value.
 */
export function formatTimestamp(input: string | number | Date | null | undefined): string {
  if (input === null || input === undefined) return '—';
  const d = new Date(input);
  if (Number.isNaN(d.getTime())) return '—';
  const p = (n: number) => String(n).padStart(2, '0');
  return (
    `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ` +
    `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`
  );
}

function absolute(
  input: string | number | Date | null | undefined,
  extra: Intl.DateTimeFormatOptions,
): string {
  if (input === null || input === undefined) return '—';
  const d = new Date(input);
  if (Number.isNaN(d.getTime())) return '—';
  // The active locale's tag, not `undefined` (the browser's). The UI language
  // is the user's explicit choice; the browser's is a default they may never
  // have seen. Arabic resolves through `ar-u-nu-latn`, so month names localise
  // while the digits stay Western.
  return d.toLocaleString(localeStore.tag, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    ...extra,
  });
}

export function formatTime(input: string | number | Date | null | undefined): string {
  if (input === null || input === undefined) return '—';
  const d = new Date(input);
  if (Number.isNaN(d.getTime())) return '—';
  return d.toLocaleTimeString(localeStore.tag, {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
  });
}

/**
 * Compact number: 1_234 -> "1.2k", or "1.2 ألف" in Arabic.
 *
 * Constructing an `Intl.NumberFormat` is the expensive part — it resolves
 * locale data — while `.format()` on an existing one is cheap, and this runs
 * once per numeric cell, so a 50-row table used to build fifty formatters and
 * throw them all away. The instance was hoisted to module scope to fix that,
 * which was sound only while the locale was a hardcoded `'en'`.
 *
 * It now comes from the locale-keyed cache in `i18n/formatters.ts` instead:
 * same single construction per language, but a language switch actually
 * reaches the numbers rather than leaving them in whichever locale was active
 * when this module first loaded.
 */
export function compactNumber(value: number | null | undefined): string {
  if (value === null || value === undefined || Number.isNaN(value)) return '0';
  return compactFormat(localeStore.locale).format(value);
}

// `plural(count, singular)` used to live here, building the plural by
// appending an `s`. Arabic cannot be inflected that way — 1, 2, 3, and 11
// events take four different words, chosen by CLDR plural category — so
// callers now use `tn()` from `../i18n` with a catalogue key that spells out
// all six Arabic forms.

/** Stable-ish hue from an arbitrary string (for avatar / person chips). */
export function hueFromString(value: string): number {
  let hash = 0;
  for (let i = 0; i < value.length; i++) {
    hash = (hash << 5) - hash + value.charCodeAt(i);
    hash |= 0;
  }
  return Math.abs(hash) % 360;
}

/**
 * Initials for an avatar chip.
 *
 * Splits on anything that is not a letter or digit *in any script*, rather
 * than on `[^a-zA-Z0-9]`. The ASCII class stripped every Arabic character, so
 * a user named "محمد العربي" cleaned down to an empty string and rendered as
 * "?" — the placeholder for "unnameable", on a perfectly good name.
 *
 * `toUpperCase` is a no-op for Arabic, which is caseless; it stays for the
 * Latin path.
 */
export function initials(value: string): string {
  const cleaned = value.replace(/[^\p{L}\p{N}]+/gu, ' ').trim();
  if (!cleaned) return '?';
  const parts = cleaned.split(' ');
  if (parts.length === 1) return parts[0].slice(0, 2).toUpperCase();
  return (parts[0][0] + parts[parts.length - 1][0]).toUpperCase();
}

// --- latency & durations ---------------------------------------------------

/** "128 ms", "1.28 s", "<1 ms". For API/screen latencies. */
export function formatMs(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || Number.isNaN(ms)) return '—';
  if (ms < 1) return '<1 ms';
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(2)} s`;
}

export type LatencyTone = 'success' | 'warning' | 'error';

/** Color bucket for a latency in ms. Green < good, amber < ok, else red. */
export function latencyTone(ms: number, good = 1000, ok = 3000): LatencyTone {
  if (ms < good) return 'success';
  if (ms < ok) return 'warning';
  return 'error';
}

/** Human session/transaction duration: "8.4s", "3m 12s", "1h 04m". */
export function formatDuration(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || Number.isNaN(ms) || ms < 0) return '—';
  const s = ms / 1000;
  if (s < 60) return `${s < 10 ? s.toFixed(1) : Math.round(s)}s`;
  const m = Math.floor(s / 60);
  const remS = Math.round(s % 60);
  if (m < 60) return `${m}m ${remS}s`;
  const h = Math.floor(m / 60);
  return `${h}h ${String(m % 60).padStart(2, '0')}m`;
}

/** {@link formatDuration} for spans that can run to weeks: "3d 4h", "12d". */
export function formatSpan(secs: number | null | undefined): string {
  if (secs === null || secs === undefined || Number.isNaN(secs) || secs < 86_400) {
    return formatDuration(secs === null || secs === undefined ? secs : secs * 1000);
  }
  const hours = Math.round(secs / 3600);
  const d = Math.floor(hours / 24);
  return hours % 24 === 0 ? `${d}d` : `${d}d ${hours % 24}h`;
}

/** Milliseconds between two ISO timestamps (end - start). */
export function durationBetween(
  start: string | number | Date,
  end: string | number | Date,
): number {
  return new Date(end).getTime() - new Date(start).getTime();
}

/** "12.3%" from a 0..1 ratio. */
export function formatPercent(value: number | null | undefined, digits = 1): string {
  if (value === null || value === undefined || Number.isNaN(value)) return '—';
  return `${(value * 100).toFixed(digits)}%`;
}
