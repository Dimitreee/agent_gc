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
  switchOffConsent: "Automatic mode can now also switch off plugins, skills and MCP servers you haven't used in 30 days. You can bring any of them back. Allow?",
  allow: "Allow",
  cleanAutoHint: "Temp files, interrupted installs, orphaned helpers and merged worktrees; context sources (plugins, skills, MCP servers) unused for 30 days are switched off. Everything can be brought back for a while: temp files for a day, switched-off sources for 30 days, the rest for a week.",
  end: "End",
  idle: "Idle session",
  journal: "Today",
  back: "Back",
  error: "Something went wrong",
  rescan: "Rescan",
  scanning: "Scanning…",
  other: "system & other",
  cleanErrors: "Could not clean {n}: {first}",
  restorable: "Can put back",
  overRepoBudget: "Over a repository budget",
  restore: "Put back",
  until: "until {t}",
  andMore: "and {n} more",
  heldBack: "{bytes} still on disk until then",
  offUnused: "Switch off unused: {n}, ≈{tokens}",
  offUnusedAsk: "Switch off {n} sources not used in 30 days? Each can be switched back on.",
  yes: "Switch off",
  cancel: "Cancel",
  switchedOff: "switched off {n} · ≈{tokens}",
  switchedOffRow: "switched off",
  switchedOffAuto: "Switched off automatically",
  switchOffItem: "switch off",
  bringBack: "Bring back",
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
  switchOffConsent: "Автоматический режим теперь может и выключать плагины, скиллы и MCP-серверы, которыми вы не пользовались 30 дней. Любой из них можно вернуть. Разрешить?",
  allow: "Разрешить",
  cleanAutoHint: "Временные файлы, прерванные установки, осиротевшие процессы и смёрженные worktree; источники контекста (плагины, скиллы, MCP-серверы), не использованные 30 дней, выключаются. Всё какое-то время можно вернуть: временные файлы день, выключенные источники 30 дней, остальное неделю.",
  end: "Завершить",
  idle: "Висящая сессия",
  journal: "Сегодня",
  back: "Назад",
  error: "Что-то пошло не так",
  rescan: "Обновить",
  scanning: "Сканирую…",
  other: "системное и прочее",
  cleanErrors: "Не удалось убрать {n}: {first}",
  restorable: "Можно вернуть",
  overRepoBudget: "Репозиторий выше бюджета",
  restore: "Вернуть",
  until: "до {t}",
  andMore: "и ещё {n}",
  heldBack: "{bytes} пока ещё на диске",
  offUnused: "Выключить неиспользуемое: {n}, ≈{tokens}",
  offUnusedAsk: "Выключить {n} источников, не вызывавшихся 30 дней? Любой можно включить обратно.",
  yes: "Выключить",
  cancel: "Отмена",
  switchedOff: "выключено {n} · ≈{tokens}",
  switchedOffRow: "выключено",
  switchedOffAuto: "Выключено автоматически",
  switchOffItem: "выключить",
  bringBack: "Вернуть",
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
