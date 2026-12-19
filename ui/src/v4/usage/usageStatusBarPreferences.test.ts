import { describe, expect, it } from "vitest";
import {
  DEFAULT_USAGE_STATUS_BAR_DISPLAY,
  DEFAULT_USAGE_STATUS_BAR_LANGUAGE,
  USAGE_STATUS_BAR_CONTEXT_WINDOW_MAX,
  USAGE_STATUS_BAR_CONTEXT_WINDOW_MIN,
  hasVisibleUsageStatusBarItem,
  normalizeUsageStatusBarContextWindow,
  normalizeUsageStatusBarDisplay,
  normalizeUsageStatusBarLanguage,
  parseUsageStatusBarContextWindow,
  parseUsageStatusBarDisplay,
  parseUsageStatusBarLanguage,
  toggleUsageStatusBarDisplay,
} from "./usageStatusBarPreferences.js";

describe("usageStatusBarPreferences: display switches", () => {
  it("defaults all five items on", () => {
    expect(DEFAULT_USAGE_STATUS_BAR_DISPLAY).toEqual({
      speed: true,
      context: true,
      session: true,
      errors: true,
      today: true,
    });
    expect(parseUsageStatusBarDisplay(null)).toEqual(DEFAULT_USAGE_STATUS_BAR_DISPLAY);
    expect(hasVisibleUsageStatusBarItem(DEFAULT_USAGE_STATUS_BAR_DISPLAY)).toBe(true);
  });

  it("repairs corrupted or partial persisted values", () => {
    expect(normalizeUsageStatusBarDisplay(null)).toEqual(DEFAULT_USAGE_STATUS_BAR_DISPLAY);
    expect(normalizeUsageStatusBarDisplay("bogus")).toEqual(DEFAULT_USAGE_STATUS_BAR_DISPLAY);
    expect(normalizeUsageStatusBarDisplay([1, 2])).toEqual(DEFAULT_USAGE_STATUS_BAR_DISPLAY);
    expect(
      normalizeUsageStatusBarDisplay({ speed: false, today: "no", extra: true }),
    ).toEqual({
      speed: false,
      context: true,
      session: true,
      errors: true,
      today: true,
    });
    expect(parseUsageStatusBarDisplay("{not json")).toEqual(DEFAULT_USAGE_STATUS_BAR_DISPLAY);
    expect(parseUsageStatusBarDisplay(JSON.stringify({ context: false, errors: false }))).toEqual({
      speed: true,
      context: false,
      session: true,
      errors: false,
      today: true,
    });
  });

  it("toggles one item without mutating the input and detects an all-off display", () => {
    const base = { ...DEFAULT_USAGE_STATUS_BAR_DISPLAY };
    const next = toggleUsageStatusBarDisplay(base, "context", false);
    expect(next).toEqual({ ...base, context: false });
    expect(base.context).toBe(true);
    expect(hasVisibleUsageStatusBarItem(next)).toBe(true);

    const allOff = {
      speed: false,
      context: false,
      session: false,
      errors: false,
      today: false,
    };
    expect(hasVisibleUsageStatusBarItem(allOff)).toBe(false);
    expect(toggleUsageStatusBarDisplay(allOff, "errors", true)).toEqual({
      ...allOff,
      errors: true,
    });
  });
});

describe("usageStatusBarPreferences: context window override", () => {
  it("accepts integer windows inside the supported range and rounds decimals", () => {
    expect(normalizeUsageStatusBarContextWindow(1_000)).toBe(1_000);
    expect(normalizeUsageStatusBarContextWindow(USAGE_STATUS_BAR_CONTEXT_WINDOW_MAX)).toBe(
      USAGE_STATUS_BAR_CONTEXT_WINDOW_MAX,
    );
    expect(normalizeUsageStatusBarContextWindow(128_000.4)).toBe(128_000);
    expect(normalizeUsageStatusBarContextWindow(USAGE_STATUS_BAR_CONTEXT_WINDOW_MIN - 1)).toBeNull();
    expect(normalizeUsageStatusBarContextWindow(USAGE_STATUS_BAR_CONTEXT_WINDOW_MAX + 1)).toBeNull();
    expect(normalizeUsageStatusBarContextWindow(Number.NaN)).toBeNull();
    expect(normalizeUsageStatusBarContextWindow("128000")).toBeNull();
    expect(normalizeUsageStatusBarContextWindow(null)).toBeNull();
  });

  it("treats empty input as auto and rejects non-integer or out-of-range text", () => {
    expect(parseUsageStatusBarContextWindow(null)).toBeNull();
    expect(parseUsageStatusBarContextWindow("")).toBeNull();
    expect(parseUsageStatusBarContextWindow("   ")).toBeNull();
    expect(parseUsageStatusBarContextWindow("200000")).toBe(200_000);
    expect(parseUsageStatusBarContextWindow(" 128000 ")).toBe(128_000);
    expect(parseUsageStatusBarContextWindow("0")).toBeNull();
    expect(parseUsageStatusBarContextWindow("999")).toBeNull();
    expect(parseUsageStatusBarContextWindow("-128000")).toBeNull();
    expect(parseUsageStatusBarContextWindow("12.5")).toBeNull();
    expect(parseUsageStatusBarContextWindow("1e6")).toBeNull();
    expect(parseUsageStatusBarContextWindow("abc")).toBeNull();
    expect(parseUsageStatusBarContextWindow("100000001")).toBeNull();
  });
});

describe("usageStatusBarPreferences: language", () => {
  it("keeps auto/zh/en and falls back to auto for unknown values", () => {
    expect(DEFAULT_USAGE_STATUS_BAR_LANGUAGE).toBe("auto");
    expect(normalizeUsageStatusBarLanguage("zh")).toBe("zh");
    expect(normalizeUsageStatusBarLanguage("en")).toBe("en");
    expect(normalizeUsageStatusBarLanguage("auto")).toBe("auto");
    expect(normalizeUsageStatusBarLanguage("fr")).toBe("auto");
    expect(normalizeUsageStatusBarLanguage(null)).toBe("auto");
    expect(parseUsageStatusBarLanguage("en")).toBe("en");
    expect(parseUsageStatusBarLanguage(undefined)).toBe("auto");
  });
});
