import { afterEach, describe, expect, it, vi } from "vitest";
import { get } from "svelte/store";
import type { ConfigField } from "../src/lib/api/types";
import { fieldText, getPath, parseFieldValue, setPath } from "../src/lib/config";
import {
  classifyLogLine,
  formatBytes,
  formatCost,
  formatDateTime,
  formatDuration,
  formatRelative,
  formatTokens,
} from "../src/lib/format";
import { detectLang, format, hasMessage, setLang, t, translate } from "../src/lib/i18n";
import { href, parseHash, toast, toasts } from "../src/lib/stores";

describe("formatters", () => {
  it("compacts token counts per locale", () => {
    expect(formatTokens(950, "en")).toBe("950");
    expect(formatTokens(12_345, "en")).toBe("12.3K");
    expect(formatTokens(4_200_000, "en")).toBe("4.2M");
    // CLDR de compacts from millions on ("4,2 Mio."), thousands stay grouped.
    expect(formatTokens(12_345, "de")).toBe("12.345");
    expect(formatTokens(4_200_000, "de")).toMatch(/^4,2\s?Mio\.$/);
  });

  it("formats bytes with binary units", () => {
    expect(formatBytes(512, "en")).toBe("512 B");
    expect(formatBytes(1536, "en")).toBe("1.5 KB");
    expect(formatBytes(5 * 1024 ** 3, "de")).toBe("5,0 GB");
  });

  it("keeps sub-cent costs visible", () => {
    expect(formatCost(1.5, "en")).toBe("$1.50");
    expect(formatCost(0.0042, "en")).toBe("$0.0042");
    expect(formatCost(0, "en")).toBe("$0.00");
  });

  it("formats durations", () => {
    expect(formatDuration(0.42)).toBe("420 ms");
    expect(formatDuration(12.34)).toBe("12.3s");
    expect(formatDuration(75)).toBe("1m 15s");
    expect(formatDuration(3700)).toBe("1h 1m");
  });

  it("relative time accepts epoch seconds and ISO strings, picks the largest unit", () => {
    const now = Date.UTC(2026, 0, 10, 12, 0, 0);
    expect(formatRelative(now / 1000 - 300, "en", now)).toBe("5 minutes ago");
    expect(formatRelative("2026-01-10T14:00:00Z", "en", now)).toBe("in 2 hours");
    expect(formatRelative(now / 1000 - 86_400, "de", now)).toBe("gestern");
    expect(formatRelative(null, "en", now)).toBe("—");
    expect(formatRelative("not a date", "en", now)).toBe("not a date");
  });

  it("date-time shows a dash for missing values", () => {
    expect(formatDateTime(undefined, "en")).toBe("—");
    expect(formatDateTime(0, "en")).toMatch(/1970/);
  });
});

describe("classifyLogLine (upstream log-classify contract)", () => {
  it("trusts the structured level token over payload text", () => {
    expect(classifyLogLine("2026-07-26 13:07:45,228 INFO agent: parse_errors=0 errors.log")).toBe("info");
    expect(classifyLogLine("2026-07-26 13:07:45,228 WARNING gateway: slow")).toBe("warning");
    expect(classifyLogLine("2026-07-26 13:07:45,228 CRITICAL x")).toBe("error");
    expect(classifyLogLine("2026-07-26T13:07:45.228 DEBUG x")).toBe("debug");
  });

  it("falls back to word-boundary matching for untimestamped lines", () => {
    expect(classifyLogLine("Traceback (most recent call last):")).toBe("error");
    expect(classifyLogLine("  raise ValueError: ERROR here")).toBe("error");
    expect(classifyLogLine("warn: deprecated")).toBe("warning");
    expect(classifyLogLine("terrors are not errors")).toBe("info");
  });
});

describe("config dot paths", () => {
  const field = (type: ConfigField["type"]): ConfigField => ({ type, description: "", category: "x" });

  it("reads nested values and stops at non-dicts", () => {
    const cfg = { memory: { memory_enabled: false, limits: [1] }, model: "m" };
    expect(getPath(cfg, "memory.memory_enabled")).toBe(false);
    expect(getPath(cfg, "model.provider")).toBeUndefined();
    expect(getPath(cfg, "memory.limits.0")).toBeUndefined();
  });

  it("sets copy-on-write and keeps siblings, creating missing dicts", () => {
    const cfg = { agent: { max_turns: 90, keep: true }, other: 1 };
    const next = setPath(cfg, "agent.max_turns", 5);
    expect(next).toEqual({ agent: { max_turns: 5, keep: true }, other: 1 });
    expect(cfg.agent.max_turns).toBe(90);
    expect(setPath({ a: "scalar" }, "a.b.c", 1)).toEqual({ a: { b: { c: 1 } } });
  });

  it("parses form text by schema type", () => {
    expect(parseFieldValue(field("boolean"), true)).toBe(true);
    expect(parseFieldValue(field("boolean"), "false")).toBe(false);
    expect(parseFieldValue(field("number"), "2.5")).toBe(2.5);
    expect(parseFieldValue(field("number"), "")).toBeNull();
    expect(parseFieldValue(field("number"), "abc")).toBe("abc");
    expect(parseFieldValue(field("list"), " a \n\n b ")).toEqual(["a", "b"]);
    expect(parseFieldValue(field("string"), " keep ")).toBe(" keep ");
  });

  it("renders values back to form text", () => {
    expect(fieldText(null)).toBe("");
    expect(fieldText(["a", { b: 1 }])).toBe('a\n{"b":1}');
    expect(fieldText(3)).toBe("3");
  });
});

describe("i18n", () => {
  afterEach(() => setLang("en"));

  it("detects German from a stored choice or the browser, English otherwise", () => {
    expect(detectLang("de", ["en-US"])).toBe("de");
    expect(detectLang(null, ["fr-FR", "de-AT"])).toBe("de");
    expect(detectLang("xx", ["fr-FR"])).toBe("en");
  });

  it("interpolates placeholders and leaves unknown ones visible", () => {
    expect(format("{a} of {b} {c}", { a: 1, b: "two" })).toBe("1 of two {c}");
  });

  it("switches language reactively and persists the choice", () => {
    setLang("de");
    expect(get(t)("nav.sessions")).toBe("Sitzungen");
    expect(translate("sessions.deleted", { count: 3 })).toBe("3 Sitzung(en) gelöscht.");
    expect(localStorage.getItem("hermes-rs.webui.lang")).toBe("de");
    expect(document.documentElement.lang).toBe("de");
    setLang("en");
    expect(get(t)("nav.sessions")).toBe("Sessions");
  });

  it("guards dynamic keys", () => {
    expect(hasMessage("chat.choice.once")).toBe(true);
    expect(hasMessage("chat.choice.forever")).toBe(false);
    expect(hasMessage("constructor")).toBe(false);
  });
});

describe("hash routing", () => {
  it("parses page and decoded params, defaulting to sessions", () => {
    expect(parseHash("")).toEqual({ page: "sessions", params: [] });
    expect(parseHash("#/")).toEqual({ page: "sessions", params: [] });
    expect(parseHash("#/chat/20260101_a%2Fb")).toEqual({ page: "chat", params: ["20260101_a/b"] });
  });

  it("builds hrefs that round-trip", () => {
    expect(parseHash(href("sessions", "id with space"))).toEqual({ page: "sessions", params: ["id with space"] });
  });
});

describe("toasts", () => {
  it("expire after their ttl", () => {
    vi.useFakeTimers();
    try {
      toast("saved", "info", 1000);
      toast("boom", "error", 3000);
      expect(get(toasts).map((x) => x.text)).toEqual(["saved", "boom"]);
      vi.advanceTimersByTime(1000);
      expect(get(toasts).map((x) => x.text)).toEqual(["boom"]);
      vi.advanceTimersByTime(2000);
      expect(get(toasts)).toEqual([]);
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("webUrl", () => {
  it("only lets http(s) URLs through to window.open", async () => {
    const { webUrl } = await import("../src/lib/format");
    expect(webUrl("https://auth.example/authorize?x=1")).toBe("https://auth.example/authorize?x=1");
    expect(webUrl("http://127.0.0.1:9/a")).toBe("http://127.0.0.1:9/a");
    expect(webUrl("javascript:alert(1)//https://x")).toBeNull();
    expect(webUrl("data:text/html,x")).toBeNull();
    expect(webUrl("not a url")).toBeNull();
  });
});
