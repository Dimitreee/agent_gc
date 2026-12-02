import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export type Flag =
  | { type: "duplicate" }
  | { type: "not_connecting" }
  | { type: "unused"; days: number }
  | { type: "loaded_while_disabled" }
  | { type: "remote" };

export interface Source {
  id: string;
  kind: "Plugin" | "Skill" | "McpServer" | "Hook" | "Instructions" | "Other";
  name: string;
  tokens: number;
  approx: boolean;
  enabled: boolean;
  toggleable: boolean;
  flags: Flag[];
}

export interface Installation { agent: string; id: string; config_dir: string; label: string }
export interface InstallReport { install: Installation; headline: number | null; week_ago: number | null; trend: (number | null)[]; sources: Source[] }
export interface GarbageItem { kind: string; id: string; label: string; bytes: number; auto: boolean }
export interface CleanedSummary { bytes: number; processes: number; worktrees: number; errors: string[]; quarantined: number; held: number; sources?: number; tokens?: number }
export interface SourceRef { install: string; id: string; tokens: number }
export interface GraveyardEntry { id: string; kind: string; original: string; label: string; bytes: number; at: string; expires: string; source?: SourceRef | null }
export interface RepoBudgetLine { repo: string; install: string; line: string }
export interface Report { installs: InstallReport[]; garbage: GarbageItem[]; cleaned_today: CleanedSummary; auto_clean_confirmed: boolean; auto_switch_off_confirmed?: boolean; clean_errors: string[]; restorable: GraveyardEntry[]; repo_budgets?: RepoBudgetLine[] }
export interface JournalEntry { at: string; action: string; target: string; bytes: number; label?: string; detail?: string }

export const api = {
  report: () => invoke<Report>("get_report"),
  rescan: () => invoke<Report>("rescan"),
  setEnabled: (installId: string, sourceId: string, on: boolean) => invoke<Report>("set_enabled", { installId, sourceId, on }),
  switchOffUnused: (installId: string) => invoke<Report>("switch_off_unused", { installId }),
  confirmAutoClean: () => invoke<Report>("confirm_auto_clean"),
  confirmAutoSwitchOff: () => invoke<Report>("confirm_auto_switch_off"),
  terminate: (pid: number, startTime: number) => invoke<Report>("terminate_session", { pid, startTime }),
  restore: (id: string) => invoke<Report>("restore", { id }),
  journal: () => invoke<JournalEntry[]>("journal_today"),
  onReport: (f: (r: Report) => void) => listen<Report>("report-updated", (e) => f(e.payload)),
};
