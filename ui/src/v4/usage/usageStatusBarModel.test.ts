import { describe, expect, it } from "vitest";
import {
  buildUsageStatusBarModel,
  classifyContextTone,
  formatCacheHitRate,
  formatCompactUsageNumber,
  formatContextPercent,
  formatContextUsage,
  formatInlineCachePercent,
  formatLocalClockTime,
  formatLocalDateKey,
  formatSeconds,
  formatTokensPerSecond,
  formatTurnCount,
  resolveCacheHitRate,
  resolveCacheTone,
  resolveIdleAge,
  resolveSpeedTone,
  resolveTodayTokenTotal,
  resolveTtftTone,
  resolveUsageStatusBarStall,
  USAGE_STATUS_BAR_FALLBACK_CONTEXT_WINDOW,
  USAGE_STATUS_BAR_STALE_MS,
  type UsageStatusBarDetails,
  type UsageStatusBarModelInput,
  type UsageStatusBarTaskUsageResultLike,
} from "./usageStatusBarModel.js";

function turn(overrides: Record<string, unknown> = {}) {
  return {
    kind: "turnHeader",
    rowId: 1,
    turnId: "turn-1",
    createdAt: 1_000,
    state: "completedSuccess",
    outputTokens: 500,
    modelDurationMs: 10_000,
    historyRoundCount: 3,
    ...overrides,
  };
}

function details(overrides: Partial<UsageStatusBarDetails> = {}): UsageStatusBarDetails {
  return {
    completedRequestCount: 4,
    turnCount: 3,
    toolCallCount: 5,
    retryCount: 1,
    lastRequestInput: 100_000,
    lastCompletedAt: 1_500,
    contextExceededAt: null,
    contextExceeded: false,
    latestModel: { providerId: "p1", modelId: "glm-4.6" },
    errors: { turns: 1, tools: 2, retries: 3, total: 6 },
    tools: [
      { name: "bash", count: 4, errors: 2, durationMs: 400 },
      { name: "read_file", count: 1, errors: 0, durationMs: 10 },
    ],
    last: {
      tpsGen: 132.5,
      tpsLast: 118,
      tpsRequest: 90,
      tpsE2e: 42,
      genMs: 1_700,
      genOutputTokens: 225,
      genRequests: 3,
      outputCoverage: 0.88,
      turnOutputTokens: 256,
      turnDurationMs: 5_600,
      ttftMs: 4_200,
      ttftPartial: false,
      clientMs: 300,
      apiTtftMs: 3_900,
      inputTokens: 100_000,
      outputTokens: 256,
      reasoningTokens: 120,
      cacheReadTokens: 99_700,
      cacheWriteTokens: 300,
      cacheFreshTokens: 300,
      modelId: "glm-4.6",
      providerId: "p1",
      at: 1_500,
    },
    lastTurn: {
      turnId: "turn-1",
      status: "completed",
      requests: 4,
      retries: 1,
      toolCalls: 5,
      toolErrors: 2,
      inputTokens: 100_000,
      outputTokens: 256,
      reasoningTokens: 120,
      cacheReadTokens: 99_700,
      cacheWriteTokens: 300,
      totalTokens: 100_376,
      durationMs: 6_000,
      ttftMs: 4_200,
    },
    codeAdditions: 12,
    codeDeletions: 3,
    codeFiles: 2,
    ...overrides,
  };
}

function taskUsage(
  detailsOverride: Partial<UsageStatusBarDetails> | null = {},
  overrides: Partial<UsageStatusBarTaskUsageResultLike> = {},
): UsageStatusBarTaskUsageResultLike {
  return {
    totalTokens: 1_200_000,
    inputTokens: 1_000_000,
    outputTokens: 200_000,
    reasoningTokens: 12_000,
    cacheCreationTokens: 4_000,
    cacheReadTokens: 990_000,
    modelRequestCount: 4,
    modelErrorCount: 1,
    contextWindow: null,
    details: detailsOverride === null ? null : details(detailsOverride),
    ...overrides,
  };
}

describe("usageStatusBarModel: empty and fallback behavior", () => {
  it("returns an empty model without guessing when there is no data", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      sessionTotals: null,
      todayTokens: null,
    });
    expect(model.hasAnyData).toBe(false);
    expect(model.first.tokensPerSecond).toBeNull();
    expect(model.first.ttftMs).toBeNull();
    expect(model.first.cacheHitRate).toBeNull();
    expect(model.first.speedTone).toBe("dim");
    expect(model.first.ttftTone).toBe("dim");
    expect(model.first.cacheTone).toBe("dim");
    expect(model.context.used).toBeNull();
    expect(model.context.window).toBe(USAGE_STATUS_BAR_FALLBACK_CONTEXT_WINDOW);
    expect(model.context.windowSource).toBe("fallback");
    expect(model.context.percent).toBeNull();
    expect(model.session.tokens).toBeNull();
    expect(model.session.turns).toBeNull();
    expect(model.session.toolCalls).toBe(0);
    expect(model.errors.total).toBe(0);
    expect(model.today.totalTokens).toBeNull();
    expect(model.lastActivityAt).toBeNull();
    expect(model.active).toBe(false);
  });
});

describe("usageStatusBarModel: generation speed", () => {
  it("prefers pure generation speed from details and exposes comparison values", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage(),
    });
    expect(model.first.tokensPerSecond).toBe(132.5);
    expect(model.first.speedBasis).toBe("generation");
    expect(model.first.speedTone).toBe("ok");
    expect(model.first.endToEndTps).toBe(42);
    expect(model.first.lastRequestTps).toBe(118);
    expect(model.first.requests).toBe(4);
    expect(model.first.measurableRequests).toBe(3);
    expect(model.first.outputCoverage).toBe(0.88);
    expect(model.first.turnOutputTokens).toBe(256);
    expect(model.first.turnDurationMs).toBe(5_600);
    expect(model.first.generationMs).toBe(1_700);
    expect(model.first.modelId).toBe("glm-4.6");
  });

  it("falls back through last request, end-to-end, then legacy turn header", () => {
    const lastRequest = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({ last: { ...details().last, tpsGen: null, tpsLast: 81 } }),
    });
    expect(lastRequest.first.tokensPerSecond).toBe(81);
    expect(lastRequest.first.speedBasis).toBe("lastRequest");

    const endToEnd = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({
        last: { ...details().last, tpsGen: null, tpsLast: null, tpsRequest: 35, tpsE2e: 30 },
      }),
    });
    expect(endToEnd.first.tokensPerSecond).toBe(35);
    expect(endToEnd.first.speedBasis).toBe("endToEnd");

    const turnEndToEnd = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({
        last: { ...details().last, tpsGen: null, tpsLast: null, tpsRequest: null, tpsE2e: 30 },
      }),
    });
    expect(turnEndToEnd.first.tokensPerSecond).toBe(30);
    expect(turnEndToEnd.first.speedBasis).toBe("endToEnd");

    const legacy = buildUsageStatusBarModel({
      rows: [turn({ outputTokens: 500, modelDurationMs: 10_000 })],
      usage: null,
    });
    expect(legacy.first.tokensPerSecond).toBe(50);
    expect(legacy.first.speedBasis).toBe("turnHeader");
  });

  it("ignores zero/negative/non-finite speed inputs", () => {
    const model = buildUsageStatusBarModel({
      rows: [turn({ outputTokens: 0, modelDurationMs: 10_000 })],
      usage: null,
      taskTokenUsage: taskUsage({
        last: {
          ...details().last,
          tpsGen: 0,
          tpsLast: -5,
          tpsRequest: Number.NaN,
          tpsE2e: null,
        },
        lastTurn: null,
      }),
    });
    expect(model.first.tokensPerSecond).toBeNull();
    expect(model.first.speedBasis).toBeNull();
    expect(model.first.speedTone).toBe("dim");
  });

  it("handles extreme values without inventing numbers", () => {
    const huge = buildUsageStatusBarModel({
      rows: [turn({ outputTokens: Number.MAX_SAFE_INTEGER, modelDurationMs: 1 })],
      usage: null,
    });
    expect(huge.first.tokensPerSecond).toBe(Number.MAX_SAFE_INTEGER * 1000);
    expect(formatTokensPerSecond("en-US", huge.first.tokensPerSecond)).not.toBe("—");
  });

  it("maps speed thresholds to ok / warm / hot", () => {
    expect(resolveSpeedTone(100)).toBe("ok");
    expect(resolveSpeedTone(99.9)).toBe("warm");
    expect(resolveSpeedTone(50)).toBe("warm");
    expect(resolveSpeedTone(49.9)).toBe("hot");
    expect(resolveSpeedTone(0)).toBe("dim");
    expect(resolveSpeedTone(null)).toBe("dim");
  });
});

describe("usageStatusBarModel: TTFT", () => {
  it("uses the turn-level TTFT when a completed turn row exists", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage(),
    });
    expect(model.first.ttftMs).toBe(4_200);
    expect(model.first.ttftPartial).toBe(false);
    expect(model.first.ttftTone).toBe("ok");
    expect(model.first.clientMs).toBe(300);
    expect(model.first.apiTtftMs).toBe(3_900);
    expect(formatSeconds(model.first.ttftMs)).toBe("4.2s");
  });

  it("marks the in-flight approximation as partial", () => {
    const partial = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({
        last: { ...details().last, ttftMs: 2_100, ttftPartial: true },
        lastTurn: { ...details().lastTurn, status: "running", ttftMs: null },
      }),
    });
    expect(partial.first.ttftMs).toBe(2_100);
    expect(partial.first.ttftPartial).toBe(true);

    const runningTurn = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({
        last: { ...details().last, ttftMs: undefined, ttftPartial: false },
        lastTurn: { ...details().lastTurn, status: "running", ttftMs: 2_100 },
      }),
    });
    expect(runningTurn.first.ttftMs).toBe(2_100);
    expect(runningTurn.first.ttftPartial).toBe(true);

    const runningWithoutNumbers = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({
        last: { ...details().last, ttftMs: undefined, ttftPartial: false },
        lastTurn: { ...details().lastTurn, status: "running", ttftMs: null },
      }),
    });
    expect(runningWithoutNumbers.first.ttftMs).toBeNull();
    expect(runningWithoutNumbers.first.ttftPartial).toBe(false);
  });

  it("maps TTFT thresholds to ok / warm / hot", () => {
    expect(resolveTtftTone(5_000)).toBe("ok");
    expect(resolveTtftTone(5_001)).toBe("warm");
    expect(resolveTtftTone(15_000)).toBe("warm");
    expect(resolveTtftTone(15_001)).toBe("hot");
    expect(resolveTtftTone(0)).toBe("dim");
    expect(resolveTtftTone(null)).toBe("dim");
  });
});

describe("usageStatusBarModel: cache hit rate", () => {
  it("computes cache_read ÷ input and keeps two decimals", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage(),
    });
    expect(model.first.cacheHitRate).toBeCloseTo(0.997, 10);
    expect(model.first.cacheTone).toBe("ok");
    expect(formatCacheHitRate("en-US", model.first.cacheHitRate)).toBe("99.70%");
    // 99.968% must not round to 100%.
    expect(formatCacheHitRate("en-US", 99_968 / 100_000)).toBe("99.97%");
    expect(formatCacheHitRate("en-US", 0)).toBe("0.00%");
    expect(formatCacheHitRate("en-US", 1)).toBe("100.00%");
    expect(formatCacheHitRate("en-US", null)).toBe("—");
  });

  it("falls back to last request input and then snapshot cache data", () => {
    const viaInput = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({
        last: { ...details().last, inputTokens: 0, cacheReadTokens: 250 },
        lastRequestInput: 1_000,
      }),
    });
    expect(viaInput.first.cacheHitRate).toBe(0.25);
    expect(viaInput.first.cacheTone).toBe("hot");

    const viaSnapshot = buildUsageStatusBarModel({
      rows: [],
      usage: {
        contextWindow: {
          cache: { totalInputTokens: 200, totalCacheReadTokens: 120 },
        },
      },
      taskTokenUsage: taskUsage(null),
    });
    expect(viaSnapshot.first.cacheHitRate).toBe(0.6);
    expect(viaSnapshot.first.cacheTone).toBe("warm");
  });

  it("maps cache thresholds to ok / warm / hot", () => {
    expect(resolveCacheTone(0.9)).toBe("ok");
    expect(resolveCacheTone(0.8999)).toBe("warm");
    expect(resolveCacheTone(0.5)).toBe("warm");
    expect(resolveCacheTone(0.4999)).toBe("hot");
    expect(resolveCacheTone(0)).toBe("hot");
    expect(resolveCacheTone(null)).toBe("dim");
  });

  it("keeps the legacy resolveCacheHitRate contract", () => {
    expect(resolveCacheHitRate({ hitRate: 0 }, null)).toBe(0);
    expect(resolveCacheHitRate({ hitRate: 1 }, null)).toBe(1);
    expect(resolveCacheHitRate({ hitRate: 1.4 }, null)).toBe(1);
    expect(resolveCacheHitRate({ hitRate: -0.2 }, null)).toBe(0);
    expect(resolveCacheHitRate({ hitRate: Number.NaN }, null)).toBeNull();
    expect(resolveCacheHitRate({ hitRate: null }, null)).toBeNull();
    expect(resolveCacheHitRate({ totalInputTokens: 200, totalCacheReadTokens: 50 }, null)).toBe(
      0.25,
    );
    expect(resolveCacheHitRate(null, { inputTokens: 400, cacheReadTokens: 100 })).toBe(0.25);
    expect(resolveCacheHitRate(null, { inputTokens: 0, cacheReadTokens: 100 })).toBeNull();
  });

  it("formats the inline session cache percentage as an integer", () => {
    expect(formatInlineCachePercent(990, 1_000)).toBe("99%");
    expect(formatInlineCachePercent(0, 100)).toBe("0%");
    expect(formatInlineCachePercent(10, 0)).toBe("");
  });
});

describe("usageStatusBarModel: context window", () => {
  it("prefers manual override, then native snapshot, then runtime, then catalog, then fallback", () => {
    const override = buildUsageStatusBarModel({
      rows: [],
      usage: { contextWindow: { usedTokens: 50_000, maxTokens: 200_000 } },
      taskTokenUsage: taskUsage(null, { contextWindow: 128_000 }),
      contextWindowOverride: 100_000,
    });
    expect(override.context.used).toBe(50_000);
    expect(override.context.window).toBe(100_000);
    expect(override.context.windowSource).toBe("override");
    expect(override.context.percent).toBe(50);
    expect(override.context.tone).toBe("ok");

    const native = buildUsageStatusBarModel({
      rows: [],
      usage: { contextWindow: { usedTokens: 120_000, maxTokens: 200_000 } },
      taskTokenUsage: taskUsage(null, { contextWindow: 128_000 }),
    });
    expect(native.context.window).toBe(200_000);
    expect(native.context.windowSource).toBe("native");
    expect(native.context.percent).toBe(60);

    const runtime = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskUsage: { used: 7_000, size: 100_000 },
      taskTokenUsage: taskUsage(null, { contextWindow: 128_000 }),
    });
    expect(runtime.context.used).toBe(7_000);
    expect(runtime.context.window).toBe(100_000);
    expect(runtime.context.windowSource).toBe("native");

    const catalog = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage(null, { contextWindow: 128_000 }),
    });
    expect(catalog.context.window).toBe(128_000);
    expect(catalog.context.windowSource).toBe("catalog");

    const fallback = buildUsageStatusBarModel({ rows: [], usage: null });
    expect(fallback.context.window).toBe(USAGE_STATUS_BAR_FALLBACK_CONTEXT_WINDOW);
    expect(fallback.context.windowSource).toBe("fallback");
  });

  it("uses the latest request input from details as the context usage", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: { contextWindow: { usedTokens: 1, maxTokens: 200_000 } },
      taskTokenUsage: taskUsage(),
    });
    expect(model.context.used).toBe(100_000);
    expect(model.context.percent).toBe(50);
  });

  it("classifies context tones with big-window thresholds and over-limit flashing", () => {
    expect(classifyContextTone(39.9, 1_000_000, false)).toBe("ok");
    expect(classifyContextTone(40, 1_000_000, false)).toBe("warm");
    expect(classifyContextTone(60, 1_000_000, false)).toBe("hot");
    expect(classifyContextTone(69.9, 200_000, false)).toBe("ok");
    expect(classifyContextTone(70, 200_000, false)).toBe("warm");
    expect(classifyContextTone(85, 200_000, false)).toBe("hot");
    expect(classifyContextTone(10, 200_000, true)).toBe("exc");
    expect(classifyContextTone(null, 200_000, false)).toBe("dim");
  });

  it("flags over-limit rejection with its timestamp", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({
        contextExceeded: true,
        contextExceededAt: 1_400,
        last: { ...details().last, inputTokens: 120_000 },
      }),
    });
    expect(model.context.exceeded).toBe(true);
    expect(model.context.exceededAt).toBe(1_400);
    expect(model.context.tone).toBe("exc");
    expect(model.hasAnyData).toBe(true);
  });

  it("uses the request-count fallback when the snapshot is present", () => {
    const model = buildUsageStatusBarModel({
      rows: null,
      usage: { contextWindow: { usedTokens: 12_000, maxTokens: 200_000 } },
    });
    expect(model.context.used).toBe(12_000);
    expect(model.context.window).toBe(200_000);
    expect(formatContextUsage("en-US", model.context.used, model.context.window)).toBe(
      "12K / 200K",
    );
    expect(formatContextPercent(model.context.percent)).toBe("6.0%");
    expect(formatContextPercent(null)).toBe("—");
  });
});

describe("usageStatusBarModel: session totals and errors", () => {
  it("maps session totals, tool calls, retry count and code changes from details", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage(),
    });
    expect(model.session.tokens).toBe(1_200_000);
    expect(model.session.turns).toBe(3);
    expect(model.session.toolCalls).toBe(5);
    expect(model.session.inputTokens).toBe(1_000_000);
    expect(model.session.outputTokens).toBe(200_000);
    expect(model.session.reasoningTokens).toBe(12_000);
    expect(model.session.cacheReadTokens).toBe(990_000);
    expect(model.session.cacheWriteTokens).toBe(4_000);
    expect(model.session.requests).toBe(4);
    expect(model.session.retries).toBe(1);
    expect(model.session.codeAdditions).toBe(12);
    expect(model.session.codeDeletions).toBe(3);
    expect(model.session.codeFiles).toBe(2);
    expect(model.session.hasData).toBe(true);
  });

  it("falls back to sessionTotals and snapshot cumulative data", () => {
    const zero = buildUsageStatusBarModel({
      rows: null,
      usage: { cumulative: { inputTokens: 10, outputTokens: 20 } },
      sessionTotals: { totalTokens: 0, modelErrorCount: 0 },
    });
    expect(zero.session.tokens).toBe(0);
    expect(zero.session.turns).toBeNull();

    const fallback = buildUsageStatusBarModel({
      rows: null,
      usage: { cumulative: { inputTokens: 10, outputTokens: 20, cacheReadTokens: 5 } },
    });
    expect(fallback.session.tokens).toBe(30);
    expect(fallback.session.inputTokens).toBe(10);
    expect(fallback.session.outputTokens).toBe(20);
    expect(fallback.session.cacheReadTokens).toBe(5);
  });

  it("reads turns from historyRoundCount or turn headers when details are absent", () => {
    const withCount = buildUsageStatusBarModel({
      rows: [
        turn({ historyRoundCount: 7 }),
        turn({ rowId: 2, turnId: "turn-2", historyRoundCount: undefined }),
      ],
      usage: null,
    });
    expect(withCount.session.turns).toBe(7);

    const withoutCount = buildUsageStatusBarModel({
      rows: [
        turn({ historyRoundCount: undefined }),
        turn({ rowId: 2, turnId: "turn-2", historyRoundCount: undefined }),
      ],
      usage: null,
    });
    expect(withoutCount.session.turns).toBe(2);
    expect(formatTurnCount(withoutCount.session.turns)).toBe("2");
    expect(formatTurnCount(null)).toBe("—");
  });

  it("aggregates session errors from turns, tools and retries with per-tool breakdown", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage(),
      lastError: "upstream exploded",
    });
    expect(model.errors.total).toBe(6);
    expect(model.errors.turns).toBe(1);
    expect(model.errors.tools).toBe(2);
    expect(model.errors.retries).toBe(3);
    expect(model.errors.byTool).toEqual([{ name: "bash", errors: 2, count: 4 }]);
    expect(model.errors.lastErrorLabel).toBe("upstream exploded");
  });

  it("hides the last error label when the session has no errors", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage({
        errors: { turns: 0, tools: 0, retries: 0, total: 0 },
        tools: [],
      }),
      lastError: "stale banner",
    });
    expect(model.errors.total).toBe(0);
    expect(model.errors.byTool).toEqual([]);
    expect(model.errors.lastErrorLabel).toBeNull();
  });

  it("falls back to legacy modelErrorCount and lastError without details", () => {
    const fromTotals = buildUsageStatusBarModel({
      rows: null,
      usage: null,
      sessionTotals: { totalTokens: 10, modelErrorCount: 2 },
      lastError: "boom",
    });
    expect(fromTotals.errors.total).toBe(2);
    expect(fromTotals.errors.turns).toBe(2);
    expect(fromTotals.errors.lastErrorLabel).toBe("boom");

    const fromError = buildUsageStatusBarModel({
      rows: null,
      usage: null,
      sessionTotals: null,
      lastError: "boom",
    });
    expect(fromError.errors.total).toBe(1);

    const unknown = buildUsageStatusBarModel({
      rows: null,
      usage: null,
      sessionTotals: { totalTokens: 10, modelErrorCount: 0 },
      lastError: "stale",
    });
    expect(unknown.errors.total).toBe(0);
    expect(unknown.errors.lastErrorLabel).toBeNull();
  });
});

describe("usageStatusBarModel: today totals", () => {
  it("maps today's summary including requests and retries", () => {
    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      today: {
        summary: {
          totalTokens: 4_500_000,
          inputTokens: 3_000_000,
          outputTokens: 1_500_000,
          reasoningTokens: 20_000,
          cacheReadTokens: 2_800_000,
          cacheCreationTokens: 10_000,
          requestCount: 42,
          retryCount: 3,
        },
      },
    });
    expect(model.today.totalTokens).toBe(4_500_000);
    expect(model.today.inputTokens).toBe(3_000_000);
    expect(model.today.outputTokens).toBe(1_500_000);
    expect(model.today.reasoningTokens).toBe(20_000);
    expect(model.today.cacheReadTokens).toBe(2_800_000);
    expect(model.today.cacheWriteTokens).toBe(10_000);
    expect(model.today.requests).toBe(42);
    expect(model.today.retries).toBe(3);
    expect(model.today.hasData).toBe(true);
  });

  it("falls back to legacy todayTokens and keeps null when absent", () => {
    const legacy = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      todayTokens: 1_234,
    });
    expect(legacy.today.totalTokens).toBe(1_234);
    expect(legacy.today.requests).toBeNull();

    const empty = buildUsageStatusBarModel({ rows: [], usage: null });
    expect(empty.today.totalTokens).toBeNull();
    expect(empty.today.hasData).toBe(false);
  });

  it("sums only the local-today daily row", () => {
    const now = new Date(2026, 4, 3, 12, 0, 0).getTime();
    expect(formatLocalDateKey(now)).toBe("2026-05-03");
    const snapshot = {
      dailyModelUsage: [
        { date: "2026-05-02", models: [{ totalTokens: 1 }] },
        {
          date: "2026-05-03",
          models: [{ totalTokens: 100 }, { totalTokens: 23 }, {}],
        },
      ],
    };
    expect(resolveTodayTokenTotal(snapshot, now)).toBe(123);
    expect(resolveTodayTokenTotal({ dailyModelUsage: [] }, now)).toBeNull();
    expect(resolveTodayTokenTotal(null, now)).toBeNull();
  });
});

describe("usageStatusBarModel: activity and stall", () => {
  const minute = 60_000;

  it("keeps the latest turn header state and idle timestamp", () => {
    const model = buildUsageStatusBarModel({
      rows: [
        turn({ rowId: 1, turnId: "old", createdAt: 1_000, endedAt: 2_000 }),
        turn({ rowId: 9, turnId: "new", createdAt: 9_000, endedAt: 12_500 }),
      ],
      usage: null,
    });
    expect(model.lastActivityAt).toBe(12_500);
    expect(model.active).toBe(false);

    const running = buildUsageStatusBarModel({
      rows: [turn({ state: "running", endedAt: undefined, createdAt: 4_000 })],
      usage: null,
    });
    expect(running.active).toBe(true);
    expect(running.lastActivityAt).toBe(4_000);
    expect(resolveUsageStatusBarStall(4_000 + 5 * minute, running.lastActivityAt, true)).toEqual({
      age: null,
      stale: false,
    });
  });

  it("prefers the last completed request time from details", () => {
    const model = buildUsageStatusBarModel({
      rows: [turn({ endedAt: 10_000 })],
      usage: null,
      taskTokenUsage: taskUsage(),
    });
    expect(model.first.at).toBe(1_500);
    expect(model.lastActivityAt).toBe(1_500);
  });

  it("marks stalls after two minutes and keeps the previous turn's numbers", () => {
    const at = 1_000;
    expect(resolveUsageStatusBarStall(at + USAGE_STATUS_BAR_STALE_MS, at, false)).toEqual({
      age: { unit: "minute", value: 2 },
      stale: false,
    });
    expect(resolveUsageStatusBarStall(at + USAGE_STATUS_BAR_STALE_MS + 1, at, false)).toEqual({
      age: { unit: "minute", value: 2 },
      stale: true,
    });
    expect(resolveUsageStatusBarStall(at + 3 * 60 * minute, at, false)).toEqual({
      age: { unit: "hour", value: 3 },
      stale: true,
    });

    const model = buildUsageStatusBarModel({
      rows: [],
      usage: null,
      taskTokenUsage: taskUsage(),
    });
    expect(model.first.tokensPerSecond).toBe(132.5);
    expect(model.first.ttftMs).toBe(4_200);
  });

  it("handles minute/hour/day boundaries and rejects invalid timestamps", () => {
    expect(resolveIdleAge(1_000, 1_000)).toEqual({ unit: "now", value: 0 });
    expect(resolveIdleAge(1_000 + 59 * minute, 1_000)).toEqual({ unit: "minute", value: 59 });
    expect(resolveIdleAge(1_000 + 60 * minute, 1_000)).toEqual({ unit: "hour", value: 1 });
    expect(resolveIdleAge(1_000 + 24 * 60 * minute, 1_000)).toEqual({ unit: "day", value: 1 });
    expect(resolveIdleAge(1_000, null)).toBeNull();
    expect(resolveIdleAge(1_000, 2_000)).toBeNull();
    expect(resolveIdleAge(Number.NaN, 1_000)).toBeNull();
  });
});

describe("usageStatusBarModel: formatting guards", () => {
  it("never emits NaN or Infinity", () => {
    expect(formatCompactUsageNumber("en-US", Number.POSITIVE_INFINITY)).toBe("—");
    expect(formatCompactUsageNumber("en-US", null)).toBe("—");
    expect(formatTokensPerSecond("en-US", Number.NaN)).toBe("—");
    expect(formatTokensPerSecond("en-US", 132.46)).toBe("132.5");
    expect(formatCompactUsageNumber("zh-CN", 12_345)).not.toBe("");
    expect(formatCompactUsageNumber("en-US", Number.MAX_SAFE_INTEGER)).not.toBe("—");
  });

  it("formats seconds, percentages and clock times consistently", () => {
    expect(formatSeconds(4_200)).toBe("4.2s");
    expect(formatSeconds(0)).toBe("—");
    expect(formatSeconds(null)).toBe("—");
    expect(formatContextPercent(12.34)).toBe("12.3%");
    expect(formatContextPercent(Number.NaN)).toBe("—");
    const stamp = new Date(2026, 4, 3, 9, 5, 7).getTime();
    expect(formatLocalClockTime(stamp)).toBe("09:05:07");
    expect(formatLocalClockTime(null)).toBe("");
    expect(formatLocalClockTime(Number.NaN)).toBe("");
  });

  it("keeps buildUsageStatusBarModel input optional fields safe", () => {
    const input: UsageStatusBarModelInput = {
      rows: undefined,
      usage: undefined,
      taskTokenUsage: { details: null },
    };
    const model = buildUsageStatusBarModel(input);
    expect(model.hasAnyData).toBe(false);
    expect(model.first.hasData).toBe(false);
  });
});
