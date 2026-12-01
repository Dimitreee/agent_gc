import { describe, expect, test } from "vitest";
import { firstOf, formatBytes, formatTokens, formatUntil, idleSources } from "./format";
import type { Source } from "./api";
import { dict, flagLabel, pickLanguage } from "./i18n";

describe("format", () => {
  test("idle sources: on, switchable and unused", () => {
    const s = (id: string, enabled: boolean, toggleable: boolean, unused: boolean): Source => ({
      id, kind: "Skill", name: id, tokens: 100, approx: true, enabled, toggleable,
      flags: unused ? [{ type: "unused", days: 30 }] : [{ type: "duplicate" }],
    });
    const ids = idleSources([s("a", true, true, true), s("b", false, true, true), s("c", true, false, true), s("d", true, true, false)]).map((x) => x.id);
    expect(ids).toEqual(["a"]);
  });
  test("tokens", () => {
    expect(formatTokens(46000)).toBe("46k");
    expect(formatTokens(950)).toBe("950");
    expect(formatTokens(1499)).toBe("1k");
    expect(formatTokens(0)).toBe("0");
  });
  test("bytes", () => {
    expect(formatBytes(3_100_000_000)).toBe("3.1 GB");
    expect(formatBytes(6_700_000)).toBe("6.7 MB");
    expect(formatBytes(512)).toBe("512 B");
  });
});

describe("restorable list", () => {
  test("until today shows the time, later the date", () => {
    const now = new Date(2026, 11, 1, 10, 0);
    expect(formatUntil(new Date(2026, 11, 1, 14, 5).toISOString(), now, "en-GB")).toBe("14:05");
    expect(formatUntil(new Date(2026, 11, 8, 9, 0).toISOString(), now, "en-GB")).toBe("8 Dec");
  });
  test("shows the newest few and counts the rest", () => {
    expect(firstOf([1, 2, 3, 4, 5], 3)).toEqual({ shown: [1, 2, 3], rest: 2 });
    expect(firstOf([1], 3)).toEqual({ shown: [1], rest: 0 });
  });
});

describe("i18n", () => {
  test("ru_has_all_keys", () => {
    expect(Object.keys(dict.ru).sort()).toEqual(Object.keys(dict.en).sort());
  });
  test("flag labels", () => {
    expect(flagLabel({ type: "duplicate" }, "ru")).toBe("дубль");
    expect(flagLabel({ type: "not_connecting" }, "en")).toBe("not connecting");
    expect(flagLabel({ type: "unused", days: 30 }, "ru")).toBe("не вызывался 30 дней");
    expect(flagLabel({ type: "loaded_while_disabled" }, "ru")).toBe("грузится, хотя выключен");
    expect(flagLabel({ type: "remote" }, "en")).toBe("remote");
  });
  test("language from locale", () => {
    expect(pickLanguage("ru-RU")).toBe("ru");
    expect(pickLanguage("en-GB")).toBe("en");
    expect(pickLanguage("de")).toBe("en");
  });
});
