import type { Flag } from "./api";

export type Lang = "en" | "ru";

const en = {
  tokensAtStart: "tokens at session start",
  wasWeekAgo: "was {n} a week ago",
  noData: "Start a Claude session to measure",
  more: "{n} more…",
  less: "Show less",
  takesEffect: "Takes effect in new sessions",
  cleanedToday: "Cleaned today: {bytes}",
  processes: "{n} processes",
  worktrees: "{n} worktrees",
  nothingCleaned: "Nothing to clean today",
  canClean: "Can clean {bytes}, {n} items",
  cleanAuto: "Clean automatically",
  cleanAutoHint: "Temp files, interrupted installs, orphaned helpers and merged worktrees. Anything outside temp goes to the Trash.",
  end: "End",
  idle: "Idle session",
  journal: "Today",
  back: "Back",
  error: "Something went wrong",
  rescan: "Rescan",
  scanning: "Scanning…",
  other: "system & other",
  cleanErrors: "Could not clean {n}: {first}",
};

const ru: typeof en = {
  tokensAtStart: "токенов на старте сессии",
  wasWeekAgo: "было {n} неделю назад",
  noData: "Запусти сессию Claude, чтобы измерить",
  more: "ещё {n}…",
  less: "Свернуть",
  takesEffect: "Сработает в новых сессиях",
  cleanedToday: "Убрано сегодня: {bytes}",
  processes: "процессов: {n}",
  worktrees: "worktree: {n}",
  nothingCleaned: "Сегодня убирать нечего",
  canClean: "Можно убрать {bytes}, объектов: {n}",
  cleanAuto: "Убирать автоматически",
  cleanAutoHint: "Временные файлы, прерванные установки, осиротевшие процессы и смёрженные worktree. Всё, что вне временных папок, уходит в Корзину.",
  end: "Завершить",
  idle: "Висящая сессия",
  journal: "Сегодня",
  back: "Назад",
  error: "Что-то пошло не так",
  rescan: "Обновить",
  scanning: "Сканирую…",
  other: "системное и прочее",
  cleanErrors: "Не удалось убрать {n}: {first}",
};

export const dict = { en, ru };
export type Key = keyof typeof en;

export function pickLanguage(locale: string): Lang {
  return locale.toLowerCase().startsWith("ru") ? "ru" : "en";
}

export function t(lang: Lang, key: Key, vars: Record<string, string | number> = {}): string {
  return dict[lang][key].replace(/\{(\w+)\}/g, (_, k) => String(vars[k] ?? ""));
}

const flags: Record<Lang, Record<Flag["type"], string>> = {
  en: { duplicate: "duplicate", not_connecting: "not connecting", unused: "unused {days} days", loaded_while_disabled: "loaded while disabled", remote: "remote" },
  ru: { duplicate: "дубль", not_connecting: "не подключается", unused: "не вызывался {days} дней", loaded_while_disabled: "грузится, хотя выключен", remote: "удалённый" },
};

export function flagLabel(flag: Flag, lang: Lang): string {
  return flags[lang][flag.type].replace("{days}", String("days" in flag ? flag.days : ""));
}
