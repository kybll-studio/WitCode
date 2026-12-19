import type {
  AppUsageHourlyModel,
  AppUsageModelUsage,
  AppUsageSessionUsage,
  AppUsageSnapshot,
} from "@witcode/shared";

/** 今日会话明细最多展示条数（与数据层 top 20 保持一致，防御旧快照）。 */
export const TODAY_SESSION_LIMIT = 20;
/**
 * 24 小时堆叠图最多单独展示的模型数，其余合并到“其他模型”。
 * 5 个模型 + 其他 = 6 条序列，正好用满现有 6 色调色板且不重复取色。
 */
export const TODAY_HOURLY_TOP_MODELS = 5;
export const TODAY_OTHER_MODEL_KEY = "__other__";
export const TODAY_UNKNOWN_MODEL_KEY = "__unknown__";
export const TODAY_HOUR_COUNT = 24;

export interface TodayHourlyRow {
  hour: number;
  totalTokens: number;
  /** 顶层模型标识（modelId 为空时归入 unknown）→ 该小时 token。 */
  modelTokens: Record<string, number>;
}

export interface TodayActiveWindow {
  startHour: number;
  endHour: number;
  activeHours: number;
}

export interface TodayModelRow {
  modelId: string | null;
  totalTokens: number;
  requestCount: number;
  share: number;
}

export interface TodayHourlyChartModelKey {
  modelId: string | null;
  key: string;
}

export type TodayHourlyChartRow = {
  hour: number;
  totalTokens: number;
} & Record<string, number>;

export interface TodayHourlyChartSeries {
  modelKeys: TodayHourlyChartModelKey[];
  rows: TodayHourlyChartRow[];
  maxStackedTokens: number;
  totalTokens: number;
  /** 是否存在需要合并展示的“其他模型”序列。 */
  hasOtherModels: boolean;
  hasData: boolean;
}

function toFiniteNumber(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? value : 0;
}

export function todayModelKey(modelId: string | null | undefined): string {
  const trimmed = modelId?.trim();
  return trimmed ? trimmed : TODAY_UNKNOWN_MODEL_KEY;
}

function isHourInRange(hour: number): boolean {
  return Number.isFinite(hour) && hour >= 0 && hour < TODAY_HOUR_COUNT;
}

/**
 * 把 sparse 的 `hourlyByModel` 展开为 0–23 全时段序列。
 * 字段缺失、非法小时、负 token 都按 0 处理，保证图表/汇总不会崩。
 */
export function buildTodayHourlyRows(
  hourlyByModel?: readonly AppUsageHourlyModel[] | null,
): TodayHourlyRow[] {
  const rows: TodayHourlyRow[] = Array.from({ length: TODAY_HOUR_COUNT }, (_, hour) => ({
    hour,
    totalTokens: 0,
    modelTokens: {},
  }));

  for (const entry of hourlyByModel ?? []) {
    const hour = Math.trunc(toFiniteNumber(entry?.hour));
    if (!isHourInRange(hour)) {
      continue;
    }
    const tokens = Math.max(0, toFiniteNumber(entry?.totalTokens));
    if (tokens <= 0) {
      continue;
    }
    const key = todayModelKey(entry?.modelId);
    const row = rows[hour]!;
    row.totalTokens += tokens;
    row.modelTokens[key] = (row.modelTokens[key] ?? 0) + tokens;
  }

  return rows;
}

/**
 * 从小时桶推导活跃时段：只统计 token > 0 的小时。
 * 无任何活动时返回 null，由 UI 展示空态而不是伪造 0 点。
 */
export function deriveTodayActiveWindow(
  hourlyByModel?: readonly AppUsageHourlyModel[] | null,
): TodayActiveWindow | null {
  const rows = buildTodayHourlyRows(hourlyByModel);
  let startHour: number | null = null;
  let endHour: number | null = null;
  let activeHours = 0;

  for (const row of rows) {
    if (row.totalTokens <= 0) {
      continue;
    }
    activeHours += 1;
    if (startHour === null) {
      startHour = row.hour;
    }
    endHour = row.hour;
  }

  if (startHour === null || endHour === null) {
    return null;
  }
  return { startHour, endHour, activeHours };
}

export function hasTodayUsage(snapshot: AppUsageSnapshot | null | undefined): boolean {
  if (!snapshot) {
    return false;
  }
  const summary = snapshot.summary;
  if (
    toFiniteNumber(summary?.totalTokens) > 0 ||
    toFiniteNumber(summary?.totalTurns) > 0 ||
    toFiniteNumber(summary?.totalSessions) > 0
  ) {
    return true;
  }
  if ((snapshot.models ?? []).some((model) => toFiniteNumber(model?.totalTokens) > 0)) {
    return true;
  }
  return buildTodayHourlyRows(snapshot.hourlyByModel).some((row) => row.totalTokens > 0);
}

/** 今日请求数总和：summary 没有 request 字段，按模型请求数汇总。 */
export function sumTodayRequestCounts(
  models?: readonly AppUsageModelUsage[] | null,
): number {
  return (models ?? []).reduce(
    (total, model) => total + Math.max(0, toFiniteNumber(model?.requestCount)),
    0,
  );
}

/**
 * 模型明细行：按 token 降序，占比根据 token 重算。
 * 后端 share 可能因口径/舍入与展示 token 不一致；重算后同一张表的占比合计为 1。
 */
export function buildTodayModelRows(
  models?: readonly AppUsageModelUsage[] | null,
): TodayModelRow[] {
  const rows = (models ?? [])
    .map((model) => ({
      modelId: model?.modelId ?? null,
      totalTokens: Math.max(0, toFiniteNumber(model?.totalTokens)),
      requestCount: Math.max(0, toFiniteNumber(model?.requestCount)),
      share: Math.max(0, toFiniteNumber(model?.share)),
    }))
    .filter((model) => model.totalTokens > 0 || model.requestCount > 0);

  rows.sort((left, right) => right.totalTokens - left.totalTokens);
  const totalTokens = rows.reduce((total, model) => total + model.totalTokens, 0);

  return rows.map((model) => ({
    ...model,
    share:
      totalTokens > 0
        ? model.totalTokens / totalTokens
        : Math.min(1, Math.max(0, model.share)),
  }));
}

/** 今日会话取 token 最多的前 N 条，字段缺失时返回空数组。 */
export function selectTodaySessions(
  sessions?: readonly AppUsageSessionUsage[] | null,
  limit = TODAY_SESSION_LIMIT,
): AppUsageSessionUsage[] {
  return [...(sessions ?? [])]
    .filter((session) => Boolean(session?.sessionId))
    .sort((left, right) => {
      const tokenDiff = toFiniteNumber(right.totalTokens) - toFiniteNumber(left.totalTokens);
      if (tokenDiff !== 0) {
        return tokenDiff;
      }
      return toFiniteNumber(right.lastActivityAt) - toFiniteNumber(left.lastActivityAt);
    })
    .slice(0, Math.max(0, limit));
}

/**
 * 构建 24 小时堆叠图序列：固定 24 行、按模型拆分。
 * 超过 topModels 的模型合并到“其他模型”，保证堆叠总量与今日总量一致。
 */
export function buildTodayHourlyChartSeries(
  hourlyByModel?: readonly AppUsageHourlyModel[] | null,
  topModels = TODAY_HOURLY_TOP_MODELS,
): TodayHourlyChartSeries {
  const rows = buildTodayHourlyRows(hourlyByModel);
  const modelTotals = new Map<string, number>();

  for (const row of rows) {
    for (const [key, tokens] of Object.entries(row.modelTokens)) {
      modelTotals.set(key, (modelTotals.get(key) ?? 0) + tokens);
    }
  }

  const rankedModels = [...modelTotals.entries()]
    .filter(([, tokens]) => tokens > 0)
    .sort((left, right) => right[1] - left[1]);
  const visibleModels = rankedModels.slice(0, Math.max(0, topModels));
  const otherModelIds = new Set(rankedModels.slice(visibleModels.length).map(([key]) => key));
  const modelKeys: TodayHourlyChartModelKey[] = visibleModels.map(([modelId], index) => ({
    modelId: modelId === TODAY_UNKNOWN_MODEL_KEY ? null : modelId,
    key: `todayModel${index}`,
  }));
  const modelKeyByModelId = new Map(
    visibleModels.map(([modelId], index) => [modelId, modelKeys[index]!.key]),
  );

  const chartRows: TodayHourlyChartRow[] = rows.map((row) => {
    const chartRow: TodayHourlyChartRow = {
      hour: row.hour,
      totalTokens: row.totalTokens,
    };
    for (const model of modelKeys) {
      chartRow[model.key] = 0;
    }
    if (otherModelIds.size > 0) {
      chartRow[TODAY_OTHER_MODEL_KEY] = 0;
    }
    for (const [modelId, tokens] of Object.entries(row.modelTokens)) {
      if (otherModelIds.has(modelId)) {
        chartRow[TODAY_OTHER_MODEL_KEY] = (chartRow[TODAY_OTHER_MODEL_KEY] ?? 0) + tokens;
        continue;
      }
      const key = modelKeyByModelId.get(modelId);
      if (key) {
        chartRow[key] = (chartRow[key] ?? 0) + tokens;
      }
    }
    return chartRow;
  });

  const maxStackedTokens = chartRows.reduce(
    (maximum, row) => Math.max(maximum, row.totalTokens),
    0,
  );
  const totalTokens = chartRows.reduce((total, row) => total + row.totalTokens, 0);

  return {
    modelKeys,
    rows: chartRows,
    maxStackedTokens,
    totalTokens,
    hasOtherModels: otherModelIds.size > 0,
    hasData: totalTokens > 0,
  };
}

function clampHour(hour: number): number {
  if (!Number.isFinite(hour)) {
    return 0;
  }
  return Math.min(TODAY_HOUR_COUNT - 1, Math.max(0, Math.trunc(hour)));
}

/** 小时刻度文案，例如 en-US "3 AM"、zh-CN "03时"。 */
export function formatTodayHourLabel(locale: string, hour: number): string {
  const date = new Date(2024, 0, 1, clampHour(hour), 0, 0, 0);
  return new Intl.DateTimeFormat(locale, { hour: "numeric" }).format(date);
}

/** 今日时间点（最后活动时间），只显示本地时分。 */
export function formatTodayClock(locale: string, timestampMs: number): string {
  if (!Number.isFinite(timestampMs) || timestampMs <= 0) {
    return "--";
  }
  const date = new Date(timestampMs);
  if (Number.isNaN(date.getTime())) {
    return "--";
  }
  return new Intl.DateTimeFormat(locale, {
    hour: "2-digit",
    minute: "2-digit",
  }).format(date);
}

/** 完整时间（title/tooltip），日期 + 时分。 */
export function formatTodayDateTime(locale: string, timestampMs: number): string {
  if (!Number.isFinite(timestampMs) || timestampMs <= 0) {
    return "--";
  }
  const date = new Date(timestampMs);
  if (Number.isNaN(date.getTime())) {
    return "--";
  }
  return new Intl.DateTimeFormat(locale, {
    year: "numeric",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  }).format(date);
}