import type { GraveyardEntry, Source } from "./api";

export function formatTokens(t: number): string {
  return t >= 1000 ? `${Math.round(t / 1000)}k` : String(t);
}

export function formatBytes(b: number): string {
  if (b >= 1e9) return `${(b / 1e9).toFixed(1)} GB`;
  if (b >= 1e6) return `${(b / 1e6).toFixed(1)} MB`;
  if (b >= 1e3) return `${(b / 1e3).toFixed(1)} KB`;
  return `${b} B`;
}

/** "until 14:05" today, "until 3 Dec" later. */
export function formatUntil(iso: string, now: Date, lang: string): string {
  const d = new Date(iso);
  const sameDay = d.toDateString() === now.toDateString();
  return sameDay
    ? d.toLocaleTimeString(lang, { hour: "2-digit", minute: "2-digit" })
    : d.toLocaleDateString(lang, { day: "numeric", month: "short" });
}

/** The newest `n` entries, and how many more there are. */
export function firstOf<T>(items: T[], n: number): { shown: T[]; rest: number } {
  return { shown: items.slice(0, n), rest: Math.max(0, items.length - n) };
}

/** Switched on, switchable and unused: what "switch off unused" takes. */
export function idleSources(sources: Source[]): Source[] {
  return sources.filter((s) => s.enabled && s.toggleable && s.flags.some((f) => f.type === "unused"));
}

/** A switched-off context source reads "meshy · 16k"; anything else keeps its label. */
export function restorableLabel(e: GraveyardEntry): string {
  if (!e.source) return e.label;
  const i = e.label.lastIndexOf(" · ");
  return `${i >= 0 ? e.label.slice(0, i) : e.label} · ${formatTokens(e.source.tokens)}`;
}
