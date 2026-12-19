import { describe, expect, it } from "vitest";
import type {
  AppUsageHourlyModel,
  AppUsageModelUsage,
  AppUsageSessionUsage,
  AppUsageSnapshot,
  AppUsageSummary,
} from "@witcode/shared";
import { formatPercent } from "./usageStatsUiParts.js";
import {
  TODAY_OTHER_MODEL_KEY,
  buildTodayHourlyChartSeries,
  buildTodayHourlyRows,
  buildTodayModelRows,
  deriveTodayActiveWindow,
  formatTodayClock,
  formatTodayDateTime,
  formatTodayHourLabel,
  hasTodayUsage,
  selectTodaySessions,
  sumTodayRequestCounts,
} from "./todayUsageModel.js";

function summary(overrides: Partial<AppUsageSummary> = {}): AppUsageSummary {
  return {
    totalTokens: 0,
    inputTokens: 0,
    outputTokens: 0,
    reasoningTokens: 0,
    cacheCreationTokens: 0,
    cacheReadTokens: 0,
    cacheHitRate: 0,
    totalSessions: 0,
    totalTurns: 0,
    toolCallCount: 0,
    toolErrorRate: 0,
    modelErrorRate: 0,
    avgTimeToFirstTokenMs: null,
    avgTurnDurationMs: null,
    activeDays: 0,
    currentStreakDays: 0,
    longestSessionMs: 0,
    longestStreakDays: 0,
    peakDayTokens: 0,
    favoriteModel: null,
    ...overrides,
  };
}

function snapshot(
  overrides: {
    summary?: Partial<AppUsageSummary>;
    models?: AppUsageModelUsage[];
    sessions?: AppUsageSessionUsage[];
    hourlyByModel?: AppUsageHourlyModel[];
  } = {},
): AppUsageSnapshot {
  return {
    range: "today",
    generatedAt: 1,
    timeZone: "UTC",
    source: "agent-db",
    summary: summary(overrides.summary),
    heatmap: { startDate: null, endDate: null, maxTokens: 0, weeks: [] },
    dailyModelUsage: [],
    models: overrides.models ?? [],
    tools: [],
    ...(overrides.hourlyByModel ? { hourlyByModel: overrides.hourlyByModel } : {}),
    ...(overrides.sessions ? { sessions: overrides.sessions } : {}),
  };
}

function model(
  modelId: string | null,
  totalTokens: number,
  requestCount = 1,
  share = 0,
): AppUsageModelUsage {
  return { modelId, totalTokens, inputTokens: totalTokens, outputTokens: 0, requestCount, share };
}

function session(
  sessionId: string,
  totalTokens: number,
  lastActivityAt = 1_000,
  requestCount = 1,
): AppUsageSessionUsage {
  return { sessionId, title: null, requestCount, totalTokens, lastActivityAt };
}

function hour(hourValue: number, modelId: string | null, totalTokens: number): AppUsageHourlyModel {
  return { hour: hourValue, modelId, totalTokens };
}

describe("buildTodayHourlyRows", () => {
  it("always returns 24 zero-filled hours when the field is missing", () => {
    const rows = buildTodayHourlyRows(undefined);
    expect(rows).toHaveLength(24);
    expect(rows.every((row) => row.totalTokens === 0)).toBe(true);
    expect(rows.map((row) => row.hour)).toEqual(Array.from({ length: 24 }, (_, i) => i));

    expect(buildTodayHourlyRows(null)).toHaveLength(24);
    expect(buildTodayHourlyRows([]).every((row) => row.totalTokens === 0)).toBe(true);
  });

  it("aggregates multiple models in the same hour and fills gaps with 0", () => {
    const rows = buildTodayHourlyRows([
      hour(9, "model-a", 100),
      hour(9, "model-b", 50),
      hour(22, "model-a", 20),
      // 非法小时和 0 值不应改变任何桶。
      hour(24, "model-a", 999),
      hour(-1, "model-a", 999),
      hour(10, "model-a", 0),
    ]);

    expect(rows[9]).toMatchObject({ hour: 9, totalTokens: 150 });
    expect(rows[9]?.modelTokens).toEqual({ "model-a": 100, "model-b": 50 });
    expect(rows[22]).toMatchObject({ hour: 22, totalTokens: 20 });
    expect(rows[10]?.totalTokens).toBe(0);
    expect(rows[3]?.totalTokens).toBe(0);
    expect(rows).toHaveLength(24);
  });

  it("maps a null model id into the unknown bucket", () => {
    const rows = buildTodayHourlyRows([hour(8, null, 10)]);
    expect(rows[8]?.modelTokens).toEqual({ __unknown__: 10 });
  });
});

describe("deriveTodayActiveWindow", () => {
  it("returns null when there is no activity", () => {
    expect(deriveTodayActiveWindow(undefined)).toBeNull();
    expect(deriveTodayActiveWindow([])).toBeNull();
    expect(deriveTodayActiveWindow([hour(9, "a", 0)])).toBeNull();
  });

  it("derives the first/last active hour and the number of active hours", () => {
    expect(
      deriveTodayActiveWindow([
        hour(9, "a", 10),
        hour(11, "a", 5),
        hour(11, "b", 5),
        hour(21, "a", 1),
      ]),
    ).toEqual({ startHour: 9, endHour: 21, activeHours: 3 });
  });
});

describe("hasTodayUsage", () => {
  it("is false for null and for an entirely empty summary", () => {
    expect(hasTodayUsage(null)).toBe(false);
    expect(hasTodayUsage(undefined)).toBe(false);
    expect(hasTodayUsage(snapshot())).toBe(false);
  });

  it("detects usage from summary, models or hourly buckets", () => {
    expect(hasTodayUsage(snapshot({ summary: { totalTokens: 1 } }))).toBe(true);
    expect(hasTodayUsage(snapshot({ summary: { totalTurns: 1 } }))).toBe(true);
    expect(hasTodayUsage(snapshot({ models: [model("a", 5)] }))).toBe(true);
    expect(hasTodayUsage(snapshot({ hourlyByModel: [hour(9, "a", 5)] }))).toBe(true);
  });
});

describe("sumTodayRequestCounts", () => {
  it("sums model request counts and tolerates missing/negative values", () => {
    expect(sumTodayRequestCounts(undefined)).toBe(0);
    expect(sumTodayRequestCounts([])).toBe(0);
    expect(
      sumTodayRequestCounts([model("a", 10, 2), model("b", 5, 3), model(null, 1, -4)]),
    ).toBe(5);
  });
});

describe("buildTodayModelRows", () => {
  it("sorts by tokens and recomputes shares that add up to 100%", () => {
    const rows = buildTodayModelRows([
      model("small", 25, 1, 0.9),
      model("large", 75, 2, 0.1),
      model("empty", 0, 0, 0),
    ]);

    expect(rows.map((row) => row.modelId)).toEqual(["large", "small"]);
    expect(rows[0]?.share).toBeCloseTo(0.75, 10);
    expect(rows[1]?.share).toBeCloseTo(0.25, 10);
    expect(rows.reduce((total, row) => total + row.share, 0)).toBeCloseTo(1, 10);
    expect(formatPercent("en-US", rows.reduce((total, row) => total + row.share, 0))).toBe(
      "100%",
    );
  });

  it("returns an empty list when models are missing", () => {
    expect(buildTodayModelRows(undefined)).toEqual([]);
    expect(buildTodayModelRows([])).toEqual([]);
  });

  it("keeps request-only models with a bounded fallback share", () => {
    const rows = buildTodayModelRows([model("a", 0, 4, 2)]);
    expect(rows).toHaveLength(1);
    expect(rows[0]?.share).toBe(1);
  });
});

describe("selectTodaySessions", () => {
  it("orders by tokens then last activity and caps at 20 items", () => {
    const sessions = [
      session("low", 10, 5_000),
      session("high", 100, 1_000),
      session("tie-old", 50, 1_000),
      session("tie-new", 50, 2_000),
    ];
    expect(selectTodaySessions(sessions).map((row) => row.sessionId)).toEqual([
      "high",
      "tie-new",
      "tie-old",
      "low",
    ]);

    const many = Array.from({ length: 30 }, (_, index) =>
      session(`s-${index}`, index, index),
    );
    expect(selectTodaySessions(many)).toHaveLength(20);
    expect(selectTodaySessions(undefined)).toEqual([]);
  });
});

describe("buildTodayHourlyChartSeries", () => {
  it("returns a zero-filled 24-hour series when data is missing", () => {
    const series = buildTodayHourlyChartSeries(undefined);
    expect(series.rows).toHaveLength(24);
    expect(series.hasData).toBe(false);
    expect(series.maxStackedTokens).toBe(0);
    expect(series.totalTokens).toBe(0);
    expect(series.modelKeys).toEqual([]);
  });

  it("stacks visible models and merges the rest into the other bucket", () => {
    const hourly = [
      hour(0, "m1", 10),
      hour(0, "m2", 20),
      hour(0, "m3", 30),
      hour(1, "m1", 5),
      hour(1, "m3", 1),
    ];
    const series = buildTodayHourlyChartSeries(hourly, 2);

    expect(series.modelKeys.map((key) => key.modelId)).toEqual(["m3", "m2"]);
    expect(series.hasOtherModels).toBe(true);
    expect(series.hasData).toBe(true);
    expect(series.maxStackedTokens).toBe(60);
    expect(series.totalTokens).toBe(66);
    expect(series.rows[0]?.totalTokens).toBe(60);
    expect(series.rows[0]?.[series.modelKeys[0]!.key]).toBe(30);
    expect(series.rows[0]?.[series.modelKeys[1]!.key]).toBe(20);
    expect(series.rows[0]?.[TODAY_OTHER_MODEL_KEY]).toBe(10);
    // 每行堆叠分量之和必须等于该小时总量。
    for (const row of series.rows) {
      const stacked = [...series.modelKeys.map((key) => row[key.key] ?? 0), row[TODAY_OTHER_MODEL_KEY] ?? 0]
        .reduce((total, value) => total + value, 0);
      expect(stacked).toBe(row.totalTokens);
    }
  });

  it("does not create an other bucket when all models fit", () => {
    const series = buildTodayHourlyChartSeries([hour(9, "only", 42)], 6);
    expect(series.hasOtherModels).toBe(false);
    expect(series.rows[9]?.totalTokens).toBe(42);
  });
});

describe("today time formatting", () => {
  it("formats hour labels and clock values with Intl", () => {
    expect(formatTodayHourLabel("en-US", 0)).toMatch(/12/);
    expect(formatTodayHourLabel("en-US", 13)).toMatch(/1/);
    expect(formatTodayClock("en-US", 0)).toBe("--");
    expect(formatTodayClock("en-US", Number.NaN)).toBe("--");
    expect(formatTodayClock("en-US", Date.UTC(2024, 0, 1, 9, 5))).toMatch(/\d/);
    expect(formatTodayDateTime("en-US", Date.UTC(2024, 0, 1, 9, 5))).toContain("2024");
  });

  it("formats cache hit rate boundaries as 0% and 100%", () => {
    expect(formatPercent("en-US", 0)).toBe("0%");
    expect(formatPercent("en-US", 1)).toBe("100%");
  });
});