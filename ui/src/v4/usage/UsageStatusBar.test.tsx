import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { IntlInstance } from "@/i18n/IntlProvider.js";
import { LOCALE_MESSAGES } from "@/i18n/localeMessages.js";
import {
  UsageStatusBarView,
  type UsageStatusBarViewProps,
} from "@/v4/usage/UsageStatusBar.js";
import {
  buildUsageStatusBarModel,
  type UsageStatusBarDetails,
  type UsageStatusBarModelInput,
} from "@/v4/usage/usageStatusBarModel.js";
import type {
  UsageStatusBarDisplay,
  UsageStatusBarLanguage,
} from "@/v4/usage/usageStatusBarPreferences.js";

function createIntl(locale: "zh-CN" | "en-US"): IntlInstance {
  const messages: Record<string, string> = LOCALE_MESSAGES[locale];
  return {
    formatMessage(descriptor, values) {
      let message = messages[descriptor.id] ?? descriptor.id;
      for (const [key, value] of Object.entries(values ?? {})) {
        message = message.replaceAll(`{${key}}`, String(value));
      }
      return message;
    },
  };
}

const intl = createIntl("en-US");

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
      { name: "bash", count: 4, errors: 2 },
      { name: "read_file", count: 1, errors: 0 },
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

function inputWith(
  detailsOverride: Partial<UsageStatusBarDetails> = {},
  extra: Partial<UsageStatusBarModelInput> = {},
): UsageStatusBarModelInput {
  return {
    rows: [],
    usage: { contextWindow: { usedTokens: 100_000, maxTokens: 1_000_000 } },
    taskTokenUsage: {
      totalTokens: 1_200_000,
      inputTokens: 1_000_000,
      outputTokens: 200_000,
      reasoningTokens: 12_000,
      cacheCreationTokens: 4_000,
      cacheReadTokens: 990_000,
      modelRequestCount: 4,
      details: details(detailsOverride),
    },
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
    lastError: "upstream exploded",
    ...extra,
  };
}

function model(overrides: Partial<UsageStatusBarModelInput> = {}) {
  return buildUsageStatusBarModel(inputWith({}, overrides));
}

function render(overrides: Partial<UsageStatusBarViewProps> = {}): string {
  return renderToStaticMarkup(
    <UsageStatusBarView
      model={model()}
      enabled
      locale="en-US"
      now={1_500}
      intl={intl}
      {...overrides}
    />,
  );
}

function itemOrder(html: string): number[] {
  return [
    "usage-status-bar-first",
    "usage-status-bar-context",
    "usage-status-bar-session",
    "usage-status-bar-errors",
    "usage-status-bar-today",
  ].map((id) => html.indexOf(`data-testid="${id}"`));
}

const ALL_OFF: UsageStatusBarDisplay = {
  speed: false,
  context: false,
  session: false,
  errors: false,
  today: false,
};

describe("UsageStatusBarView: the five native items", () => {
  it("renders all five items left to right with real values and no placeholders", () => {
    const html = render();
    expect(html).toContain('data-testid="usage-status-bar"');
    const order = itemOrder(html);
    expect(order.every((index) => index >= 0)).toBe(true);
    expect([...order].sort((a, b) => a - b)).toEqual(order);

    // 1. speed / TTFT / cache
    expect(html).toContain("132.5");
    expect(html).toContain(">t/s<");
    expect(html).toContain(">TTFT<");
    expect(html).toContain("4.2s");
    expect(html).toContain("99.70%");

    // 2. context: 100K / 1M = 10.0%
    expect(html).toContain("10.0%");
    expect(html).toContain('data-testid="usage-status-bar-context"');

    // 3. session: 1.2M tokens, 99% inline cache, 3 turns, 5 tool calls
    expect(html).toContain("1.2M");
    expect(html).toContain("99%");
    expect(html).toContain("3 turns");
    expect(html).toContain("5 tools");

    // 4. session errors: 1 turn + 2 tool + 3 retries = 6
    expect(html).toMatch(/data-testid="usage-status-bar-errors"[\s\S]*?>6</);

    // 5. today total
    expect(html).toContain("4.5M");

    // No visible placeholder remains once real data exists.
    expect(html).not.toContain("– t/s");
    expect(html).not.toContain('data-testid="usage-status-bar-stale"');
  });

  it("wires per-item tone attributes from the threshold bands", () => {
    const html = render();
    expect(html).toMatch(/data-testid="usage-status-bar-first"[^>]*data-tone="ok"/);
    expect(html).toContain("text-success");
    expect(html).toMatch(/data-testid="usage-status-bar-context"[^>]*data-tone="ok"/);
    expect(html).toMatch(/data-testid="usage-status-bar-errors"[^>]*data-tone="hot"/);
    expect(html).not.toContain("data-exceeded");
    expect(html).not.toContain("animate-pulse");
    expect(html).not.toContain("text-warning");

    const warm = render({
      model: model({ taskTokenUsage: { totalTokens: 1, details: details({ last: { ...details().last, tpsGen: 60 } }) } }),
    });
    expect(warm).toContain("text-warning");
    expect(warm).toMatch(/data-testid="usage-status-bar-first"[^>]*data-tone="warm"/);

    const hot = render({
      model: model({ taskTokenUsage: { totalTokens: 1, details: details({ last: { ...details().last, tpsGen: 30 } }) } }),
    });
    expect(hot).toContain("text-destructive");
    expect(hot).toMatch(/data-testid="usage-status-bar-first"[^>]*data-tone="hot"/);
  });

  it("shows hover/focus tooltips with full breakdowns (speed, TTFT, cache, model)", () => {
    const html = render();
    expect(html.match(/role="tooltip"/g)).toHaveLength(5);
    expect(html).toContain("Speed: pure generation speed of this turn");
    expect(html).toContain("This turn: 4 requests · 3 measurable (88% of output)");
    expect(html).toContain(
      "For reference — end-to-end (incl. first-token wait and tool round-trips) 42 t/s",
    );
    expect(html).toContain("Last request 118 t/s");
    expect(html).toContain("Turn output 256 tokens / total 5.6s");
    expect(html).toContain("TTFT: from sending your message to the first character on screen.");
    expect(html).toContain(
      "model first packet 3.9s + client prep 0.3s (reading files, assembling context, etc.)",
    );
    expect(html).toContain("Last turn completed just now (");
    expect(html).toContain("Cache: hit 99.7K / 100K (99.70%)");
    expect(html).toContain("Cache written this request 300");
    expect(html).toContain("Model: glm-4.6");
    expect(html).toContain(
      "Speed ≥100 t/s green · 50–100 yellow · &lt;50 red; TTFT ≤5s green · 5–15s yellow · &gt;15s red; cache hit ≥90% green · 50–90% yellow · &lt;50% red",
    );
  });

  it("shows context, session, errors and today tooltips", () => {
    const html = render();
    expect(html).toContain("Context: session context size (total input of the latest request) ÷ window capacity");
    expect(html).toContain("Used 100K / window 1M");
    expect(html).toContain("Color by usage: ≤40% green · 40–60% yellow · ≥60% red (windows ≥1M)");
    expect(html).toContain("Window source: native context");

    expect(html).toContain(
      "Session total: tokens, turns and tool calls of all requests in the current session",
    );
    expect(html).toContain(
      "Input 1M / Output 200K / Cache read 990K / Cache write 4K / Thinking 12K",
    );
    expect(html).toContain("3 turns · 4 requests · 5 tool calls · Retries 1");
    expect(html).toContain("Code changes +12 / -3 (2 files)");

    expect(html).toContain(
      "Errors in this session: failed turns + tool failures + model retries (excluding turns you cancelled)",
    );
    expect(html).toContain("Failed turns 1 · Tool failures 2 · Retries 3");
    expect(html).toContain("By tool: bash 2");
    expect(html).toContain("Last error: upstream exploded");

    expect(html).toContain("Today&#x27;s total: tokens of all sessions today");
    expect(html).toContain("Input 3M / Output 1.5M / Cache read 2.8M / Cache write 10K / Thinking 20K");
    expect(html).toContain("42 requests · Retries 3");
  });
});

describe("UsageStatusBarView: empty session, switches and edge states", () => {
  it("keeps the bar visible with placeholders before the first model request completes", () => {
    const empty = buildUsageStatusBarModel({ rows: [], usage: null });
    const html = render({ model: empty });
    expect(html).toContain('data-testid="usage-status-bar"');
    const order = itemOrder(html);
    expect(order.every((index) => index >= 0)).toBe(true);
    expect(html).toContain("– t/s");
    expect(html).toContain(">0 turns<");
    expect(html).toContain(">0 tools<");
    expect(html).toContain(
      "No completed requests in this session yet. Once you send a message and the model answers",
    );
    expect(html).toContain("No usage data for today yet.");
  });

  it("renders nothing when the local preference disables the bar", () => {
    expect(render({ enabled: false })).toBe("");
  });

  it("honors the five display switches individually and when all are off", () => {
    const onlyToday: UsageStatusBarDisplay = {
      speed: false,
      context: false,
      session: false,
      errors: false,
      today: true,
    };
    const single = render({ display: onlyToday });
    expect(single).toContain('data-testid="usage-status-bar-today"');
    expect(single).not.toContain('data-testid="usage-status-bar-first"');
    expect(single).not.toContain('data-testid="usage-status-bar-context"');
    expect(single).not.toContain('data-testid="usage-status-bar-session"');
    expect(single).not.toContain('data-testid="usage-status-bar-errors"');

    const hidden = render({ display: { ...ALL_OFF, session: false } });
    expect(hidden).toContain("All display items are off");
    expect(hidden).not.toContain('data-testid="usage-status-bar-first"');
    expect(hidden).not.toContain('data-testid="usage-status-bar-today"');
  });

  it("shows the relative age once the previous turn has been idle for over two minutes", () => {
    const html = render({ now: 1_500 + 3 * 60_000 });
    expect(html).toContain('data-testid="usage-status-bar-stale"');
    expect(html).toContain("3 min ago");
    expect(html).toContain("132.5");

    const fresh = render({ now: 1_500 + 60_000 });
    expect(fresh).not.toContain('data-testid="usage-status-bar-stale"');

    const activeModel = model({
      rows: [{ kind: "turnHeader", rowId: 2, turnId: "turn-2", state: "running", createdAt: 2_000 }],
    });
    const active = render({ model: activeModel, now: 2_000 + 5 * 60_000 });
    expect(active).not.toContain('data-testid="usage-status-bar-stale"');
  });

  it("marks rejected over-limit requests with a flashing red context item", () => {
    const exceededModel = model({
      taskTokenUsage: {
        totalTokens: 1_200_000,
        details: details({ contextExceeded: true, contextExceededAt: 1_400 }),
      },
    });
    const html = render({ model: exceededModel });
    expect(html).toMatch(/data-testid="usage-status-bar-context"[^>]*data-tone="exc"/);
    expect(html).toContain('data-exceeded="true"');
    expect(html).toContain("text-destructive animate-pulse motion-reduce:animate-none");
    expect(html).toContain("Context over limit");
    expect(html).toContain("compress the session or start a new one");
  });

  it("shows the partial-TTFT note while a turn is still streaming", () => {
    const partialModel = model({
      taskTokenUsage: {
        totalTokens: 1_200_000,
        details: details({
          last: { ...details().last, ttftMs: 2_100, ttftPartial: true },
          lastTurn: { ...details().lastTurn, status: "running", ttftMs: null },
        }),
      },
    });
    const html = render({ model: partialModel });
    expect(html).toContain("2.1s");
    expect(html).toContain(
      "(turn in progress: turn-level row not written yet; showing the model-first-packet approximation)",
    );
  });

  it("renders Chinese copy when the status bar language is forced to zh", () => {
    const zhIntl = createIntl("zh-CN");
    const language: UsageStatusBarLanguage = "zh";
    expect(language).toBe("zh");
    const html = render({ locale: "zh-CN", intl: zhIntl });
    expect(html).toContain("首字");
    expect(html).toContain("3轮");
    expect(html).toContain("5工具");
    expect(html).toContain("速度：本轮纯生成速度");
    expect(html).toContain("缓存：命中");
    expect(html).toContain("（99.70%）");
    expect(html).toContain("今日合计");
  });

  it("shows the no-errors note in the errors tooltip when total is zero", () => {
    const cleanModel = model({
      taskTokenUsage: {
        totalTokens: 1_200_000,
        details: details({
          errors: { turns: 0, tools: 0, retries: 0, total: 0 },
          tools: [],
        }),
      },
      lastError: null,
    });
    const html = render({ model: cleanModel });
    expect(html).toMatch(/data-testid="usage-status-bar-errors"[^>]*data-tone="dim"/);
    expect(html).toContain("No errors in this session.");
    expect(html).not.toContain("By tool:");
  });
});
