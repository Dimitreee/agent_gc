import type { CleanedSummary, RepoBudgetLine, Report, GarbageItem, GraveyardEntry, Source } from "./api";
import { t, type Lang } from "./i18n";

/** Confirmed automatic mode before it could switch sources off: ask again. */
export function needsSwitchOffConsent(r: Pick<Report, "auto_clean_confirmed" | "auto_switch_off_confirmed">): boolean {
  return r.auto_clean_confirmed && !r.auto_switch_off_confirmed;
}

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

/** Switched-off context sources apart from everything else restorable. */
export function splitRestorable(entries: GraveyardEntry[]): { switchedOff: GraveyardEntry[]; other: GraveyardEntry[] } {
  return { switchedOff: entries.filter((e) => e.source), other: entries.filter((e) => !e.source) };
}

/** Anything removed, held, ended or pruned today (switch-offs aside). */
export function cleanedFiles(c: CleanedSummary): boolean {
  return Boolean(c.bytes || c.held || c.processes || c.worktrees);
}

/** Nothing at all happened today, switch-offs included. */
export function nothingCleaned(c: CleanedSummary): boolean {
  return !cleanedFiles(c) && !c.sources;
}

/** A row of the "what would be cleaned" list: a source is switched off, not sized. */
export function garbageRow(g: GarbageItem, lang: Lang): { label: string; size: string } {
  if (g.kind === "ContextSource") return { label: `${t(lang, "switchOffItem")} · ${g.label}`, size: "" };
  return { label: g.label, size: formatBytes(g.bytes) };
}

/** An over-budget repository row: `app · ~/.claude-work` and the budget line. */
export function repoBudgetRow(b: RepoBudgetLine): { label: string; line: string } {
  const name = b.repo.split("/").filter(Boolean).pop() ?? b.repo;
  return { label: `${name} · ${b.install}`, line: b.line };
}
