import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it, vi } from "vitest";
import type { AppUsageSnapshot, AppUsageSummary } from "@witcode/shared";

const h = vi.hoisted(() => {
  const messages: Record<string, string> = {
    "settings.usage.today.title": "Today's usage",
    "settings.usage.today.description": "Local activity since midnight in your time zone.",
    "settings.usage.today.totalTokens": "Tokens today",
    "settings.usage.today.requests": "Requests",
    "settings.usage.today.turns": "Turns",
    "settings.usage.today.cacheHitRate": "Cache hit rate",
    "settings.usage.today.activeWindow": "Active window",
    "settings.usage.today.activeHoursValue": "{count} active hours",
    "settings.usage.today.noActivity": "No activity yet",
    "settings.usage.today.hourlyChartTitle": "Hourly token distribution",
    "settings.usage.today.modelTableTitle": "Models today",
    "settings.usage.today.sessionTableTitle": "Sessions today",
    "settings.usage.today.table.model": "Model",
    "settings.usage.today.table.tokens": "Tokens",
    "settings.usage.today.table.requests": "Requests",
    "settings.usage.today.table.share": "Share",
    "settings.usage.today.table.session": "Session",
    "settings.usage.today.table.lastActivity": "Last active",
    "settings.usage.today.unnamedSession": "Untitled session",
    "settings.usage.today.emptyTitle": "No usage today yet",
    "settings.usage.today.emptyDescription": "Start a chat and today's usage will appear here.",
    "settings.usage.today.loadingDescription": "Reading today's local usage history.",
    "settings.usage.today.noModelData": "No model usage today.",
    "settings.usage.today.noSessionData": "No sessions today.",
    "settings.usage.loadingTitle": "Computing usage",
    "settings.usage.refresh": "Refresh",
    "settings.usage.tokenUnit": "tokens",
    "settings.usage.unknownModel": "Unknown model",
    "settings.usage.modelChart.other": "Other models",
    "usage.error.stats.generic": "Could not load usage data.",
  };
  const intl = {
    formatMessage(
      descriptor: { id: string },
      values?: Record<string, string | number>,
    ): string {
      let message = messages[descriptor.id] ?? descriptor.id;
      for (const [key, value] of Object.entries(values ?? {})) {
        message = message.replaceAll(`{${key}}`, String(value));
      }
      return message;
    },
  };
  return { intl, locale: "en-US" };
});

vi.mock("@/i18n/IntlProvider.js", () => ({
  useWitCodeIntl: () => ({ intl: h.intl, locale: h.locale }),
}));

import {
  TodayUsageSectionView,
  type TodayUsageSectionViewProps,
} from "./TodayUsageSection.js";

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

function snapshot(overrides: Partial<AppUsageSnapshot> = {}): AppUsageSnapshot {
  return {
    range: "today",
    generatedAt: 1,
    timeZone: "UTC",
    source: "agent-db",
    summary: summary(),
    heatmap: { startDate: null, endDate: null, maxTokens: 0, weeks: [] },
    dailyModelUsage: [],
    models: [],
    tools: [],
    ...overrides,
  };
}

const populatedSnapshot = snapshot({
  summary: summary({ totalTokens: 1_234, totalTurns: 3, cacheHitRate: 0.5 }),
  models: [
    { modelId: "model-a", totalTokens: 800, inputTokens: 800, outputTokens: 0, requestCount: 2, share: 0.8 },
    { modelId: "model-b", totalTokens: 200, inputTokens: 200, outputTokens: 0, requestCount: 1, share: 0.2 },
  ],
  hourlyByModel: [
    { hour: 9, modelId: "model-a", totalTokens: 500 },
    { hour: 10, modelId: "model-b", totalTokens: 100 },
    { hour: 18, modelId: "model-a", totalTokens: 300 },
  ],
  sessions: [
    {
      sessionId: "s-1",
      title: "Fix login",
      requestCount: 3,
      totalTokens: 900,
      lastActivityAt: Date.UTC(2024, 0, 1, 9, 30),
    },
  ],
});

function renderView(overrides: Partial<TodayUsageSectionViewProps> = {}): string {
  return renderToStaticMarkup(
    <TodayUsageSectionView
      snapshot={populatedSnapshot}
      loading={false}
      error={null}
      chart={<div data-testid="today-chart-placeholder">Hourly chart</div>}
      intl={h.intl}
      locale="en-US"
      {...overrides}
    />,
  );
}

describe("TodayUsageSectionView", () => {
  it("renders the summary, model table, session table and the chart slot", () => {
    const html = renderView();

    expect(html).toContain('data-testid="today-usage-section"');
    expect(html).toContain("Today&#x27;s usage");
    expect(html).toContain("Tokens today");
    expect(html).toContain("1.2K");
    expect(html).toContain("3 active hours");
    expect(html).toContain("Models today");
    expect(html).toContain("model-a");
    expect(html).toContain("Sessions today");
    expect(html).toContain("Fix login");
    expect(html).toContain('data-testid="today-chart-placeholder"');
    expect(html).not.toContain("No usage today yet");
  });

  it("shows a clear empty state and no tables when today has no usage", () => {
    const html = renderView({ snapshot: snapshot(), chart: null });

    expect(html).toContain("No usage today yet");
    expect(html).toContain("Start a chat and today&#x27;s usage will appear here.");
    expect(html).not.toContain("Models today");
    expect(html).not.toContain('data-testid="today-chart-placeholder"');
  });

  it("keeps rendering when hourlyByModel and sessions are missing", () => {
    const html = renderView({
      snapshot: snapshot({
        summary: summary({ totalTokens: 42, totalTurns: 1 }),
        models: [
          { modelId: "model-a", totalTokens: 42, inputTokens: 42, outputTokens: 0, requestCount: 1, share: 1 },
        ],
      }),
    });

    expect(html).toContain("Tokens today");
    expect(html).toContain("model-a");
    expect(html).toContain("No sessions today.");
  });

  it("keeps the tables usable when the lazy chart failed and only a placeholder remains", () => {
    const html = renderView({
      chart: <div data-testid="today-chart-fallback">Chart unavailable</div>,
    });

    expect(html).toContain('data-testid="today-chart-fallback"');
    expect(html).toContain("Models today");
    expect(html).toContain("Sessions today");
    expect(html).toContain("Fix login");
  });

  it("renders loading and error states inside the section only", () => {
    const loadingHtml = renderView({ snapshot: null, loading: true, chart: null });
    expect(loadingHtml).toContain("Computing usage");
    expect(loadingHtml).toContain("Reading today&#x27;s local usage history.");

    const errorHtml = renderView({
      snapshot: snapshot(),
      error: "boom",
      chart: null,
    });
    expect(errorHtml).toContain("No usage today yet");
    expect(errorHtml).toContain("Could not load usage data.");
  });
});