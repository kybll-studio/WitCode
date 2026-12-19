import { describe, expect, it } from "vitest";
import { appSettingsPatchSchema, appSettingsSchema } from "@witcode/shared";
import {
  DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES,
  decodeWebSearchAggregateEnginesDraft,
  encodeWebSearchAggregateEngines,
  normalizeWebSearchAggregateEnabled,
  normalizeWebSearchAggregateEngines,
  normalizeWebSearchAggregateEnginesDraft,
  normalizeWebSearchAggregateProxyMode,
  normalizeWebSearchAggregateProxyUrl,
  normalizeWebSearchAggregateTimeoutMs,
  resolveWebSearchAggregateEnginesForSave,
  toggleWebSearchAggregateEngineDraft,
  validateWebSearchAggregateProxyUrlDraft,
  validateWebSearchAggregateTimeoutDraft,
} from "./searchAggregationModel.js";

describe("search aggregation normalization", () => {
  it("falls back to the 15000ms timeout for missing, non-integer and out-of-range values", () => {
    for (const bad of [undefined, null, "15000", 999, 60_001, 15_000.5, -1, Number.NaN]) {
      expect(normalizeWebSearchAggregateTimeoutMs(bad)).toBe(15000);
    }
    expect(normalizeWebSearchAggregateTimeoutMs(1000)).toBe(1000);
    expect(normalizeWebSearchAggregateTimeoutMs(60000)).toBe(60000);
  });

  it("treats only an explicit false as disabled", () => {
    expect(normalizeWebSearchAggregateEnabled(undefined)).toBe(true);
    expect(normalizeWebSearchAggregateEnabled(null)).toBe(true);
    expect(normalizeWebSearchAggregateEnabled(true)).toBe(true);
    expect(normalizeWebSearchAggregateEnabled(false)).toBe(false);
  });

  it("normalizes proxy mode to auto for unknown values and trims the proxy URL", () => {
    expect(normalizeWebSearchAggregateProxyMode("manual")).toBe("manual");
    expect(normalizeWebSearchAggregateProxyMode("off")).toBe("off");
    expect(normalizeWebSearchAggregateProxyMode("system")).toBe("auto");
    expect(normalizeWebSearchAggregateProxyMode(undefined)).toBe("auto");
    expect(normalizeWebSearchAggregateProxyUrl("  http://127.0.0.1:7890  ")).toBe(
      "http://127.0.0.1:7890",
    );
    expect(normalizeWebSearchAggregateProxyUrl(42)).toBe("");
  });

  it("keeps known engine ids in host order, drops duplicates/invalid ids and restores defaults", () => {
    expect(
      normalizeWebSearchAggregateEngines(["ddg", "nope", "bing", 42, "bing", "so360"]),
    ).toEqual(["bing", "ddg"]);
    expect(normalizeWebSearchAggregateEngines([])).toEqual([
      ...DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES,
    ]);
    expect(normalizeWebSearchAggregateEngines("baidu")).toEqual([
      ...DEFAULT_WEB_SEARCH_AGGREGATE_ENGINES,
    ]);
  });
});

describe("search aggregation drafts", () => {
  it("encodes and decodes engine drafts in host order", () => {
    expect(encodeWebSearchAggregateEngines(["github", "baidu"])).toBe("baidu,github");
    expect(decodeWebSearchAggregateEnginesDraft("github, baidu,baidu,unknown")).toEqual([
      "baidu",
      "github",
    ]);
    expect(normalizeWebSearchAggregateEnginesDraft(" github,unknown,baidu ")).toBe(
      "baidu,github",
    );
    expect(normalizeWebSearchAggregateEnginesDraft(" ")).toBe("");
  });

  it("saves at least one engine by falling back to the default five", () => {
    expect(resolveWebSearchAggregateEnginesForSave("")).toEqual([
      "baidu",
      "bing",
      "so",
      "sogou",
      "github",
    ]);
    expect(resolveWebSearchAggregateEnginesForSave("ddg")).toEqual(["ddg"]);
  });

  it("toggles a single engine without reordering the other selections", () => {
    expect(toggleWebSearchAggregateEngineDraft("baidu,sogou", "ddg", true)).toBe(
      "baidu,sogou,ddg",
    );
    expect(toggleWebSearchAggregateEngineDraft("baidu,sogou", "baidu", false)).toBe("sogou");
    expect(toggleWebSearchAggregateEngineDraft("", "google", true)).toBe("google");
  });
});

describe("search aggregation draft validation", () => {
  it("rejects non-integer and out-of-range timeouts before saving", () => {
    expect(validateWebSearchAggregateTimeoutDraft("abc")).toBe(
      "settings.webSearchAggregateTimeoutError.integer",
    );
    expect(validateWebSearchAggregateTimeoutDraft("")).toBe(
      "settings.webSearchAggregateTimeoutError.integer",
    );
    expect(validateWebSearchAggregateTimeoutDraft("999")).toBe(
      "settings.webSearchAggregateTimeoutError.range",
    );
    expect(validateWebSearchAggregateTimeoutDraft("60001")).toBe(
      "settings.webSearchAggregateTimeoutError.range",
    );
    expect(validateWebSearchAggregateTimeoutDraft("1000")).toBeNull();
    expect(validateWebSearchAggregateTimeoutDraft(" 60000 ")).toBeNull();
  });

  it("accepts only credential-free http/https proxy URLs and allows clearing", () => {
    expect(validateWebSearchAggregateProxyUrlDraft("")).toBeNull();
    expect(validateWebSearchAggregateProxyUrlDraft("   ")).toBeNull();
    expect(validateWebSearchAggregateProxyUrlDraft("http://127.0.0.1:7890")).toBeNull();
    expect(validateWebSearchAggregateProxyUrlDraft("https://proxy.example.com:8443")).toBeNull();

    expect(validateWebSearchAggregateProxyUrlDraft("not a url")).toBe(
      "settings.webSearchAggregateProxyUrlError.invalidUrl",
    );
    expect(validateWebSearchAggregateProxyUrlDraft("file:///etc/passwd")).toBe(
      "settings.webSearchAggregateProxyUrlError.invalidScheme",
    );
    expect(validateWebSearchAggregateProxyUrlDraft("https://user:secret@example.com")).toBe(
      "settings.webSearchAggregateProxyUrlError.credentials",
    );
    expect(validateWebSearchAggregateProxyUrlDraft(`https://example.com/${"a".repeat(2100)}`)).toBe(
      "settings.webSearchAggregateProxyUrlError.tooLong",
    );
    expect(validateWebSearchAggregateProxyUrlDraft("http://exa\u0000mple.com")).toBe(
      "settings.webSearchAggregateProxyUrlError.controlChars",
    );
  });
});

describe("vendor AppSettings schema mirrors the Rust host rules", () => {
  it("fills the five defaults when the settings file has no aggregate keys", () => {
    const settings = appSettingsSchema.parse({});
    expect(settings.webSearchAggregateEnabled).toBe(true);
    expect(settings.webSearchAggregateTimeoutMs).toBe(15000);
    expect(settings.webSearchAggregateProxyMode).toBe("auto");
    expect(settings.webSearchAggregateProxyUrl).toBeUndefined();
    expect(settings.webSearchAggregateEngines).toEqual([
      "baidu",
      "bing",
      "so",
      "sogou",
      "github",
    ]);
  });

  it("normalizes bad timeout/engine patch values instead of rejecting them", () => {
    expect(appSettingsPatchSchema.parse({ webSearchAggregateTimeoutMs: 999 }).webSearchAggregateTimeoutMs).toBe(
      15000,
    );
    expect(
      appSettingsPatchSchema.parse({
        webSearchAggregateEngines: ["bing", "nope", "bing", 42, "ddg"],
      }).webSearchAggregateEngines,
    ).toEqual(["bing", "ddg"]);
    expect(
      appSettingsPatchSchema.parse({ webSearchAggregateEngines: [] }).webSearchAggregateEngines,
    ).toEqual(["baidu", "bing", "so", "sogou", "github"]);
    expect(() =>
      appSettingsPatchSchema.parse({ webSearchAggregateEngines: "baidu" }),
    ).toThrow();
  });

  it("validates the manual proxy URL and accepts an empty value as clear", () => {
    expect(
      appSettingsPatchSchema.parse({ webSearchAggregateProxyUrl: "  http://127.0.0.1:7890  " })
        .webSearchAggregateProxyUrl,
    ).toBe("http://127.0.0.1:7890");
    expect(
      appSettingsPatchSchema.parse({ webSearchAggregateProxyUrl: "" }).webSearchAggregateProxyUrl,
    ).toBe("");
    for (const bad of [
      "file:///etc/passwd",
      "https://user:secret@example.com/proxy",
      `https://example.com/${"a".repeat(2100)}`,
      42,
    ]) {
      expect(() => appSettingsPatchSchema.parse({ webSearchAggregateProxyUrl: bad })).toThrow();
    }
    expect(() =>
      appSettingsPatchSchema.parse({ webSearchAggregateProxyMode: "system" }),
    ).toThrow();
  });
});