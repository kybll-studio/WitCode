import { formatCompactTokenNumber } from "@/lib/tokenNumberFormat.js";
import { normalizeUsageStatusBarContextWindow } from "@/v4/usage/usageStatusBarPreferences.js";

/**
 * 输入框底部用量状态条的数据模型（对齐参考插件 Zcode-Status-TypeBar 的口径）。
 *
 * 事实来源（全部是后端已落库/已下发的真实数据，不在渲染期猜数）：
 * - `getTaskTokenUsage().details`：由 SQLite `model_usage` / `turn_usage` / `tool_usage`
 *   聚合出的上一轮速度、首字、缓存、工具、错误明细（见 witcode-storage usage_store）；
 * - `getTaskTokenUsage()` 的会话级 token 汇总与 `contextWindow`（宿主模型目录解析）；
 * - v4 ConversationSnapshot 的 rows / usage（进行中状态、原生上下文窗口与累计兜底）；
 * - `getAppUsageSnapshot({range:"today"})` 的 summary（今日所有会话合计）。
 *
 * 口径（与参考插件一致）：
 * - 生成速度 = 输出 tokens ÷ 生成时长（first_token_at → completed_at），只累计模型真正
 *   吐字的窗口；本轮无可用首字时间戳时依次回退末次请求纯生成速度 / 端到端（明确标注）；
 * - 首字延迟取 turn 级 `turn_usage.time_to_first_token_ms`，轮进行中时取本轮第一条请求
 *   近似值并标记 partial；
 * - 缓存命中率 = cache_read ÷ input（分母只能是 input），展示保留两位小数；
 * - 一轮结束超过 2 分钟没有新请求时保留上一轮数据并显示相对时间；
 * - 会话错误 = 轮次真报错 + 工具失败 + 模型重试；主动中断（cancelled）不计入。
 */

export interface UsageStatusBarTurnHeaderLike {
  rowId?: number;
  kind?: string;
  turnId?: string;
  createdAt?: number;
  endedAt?: number;
  state?: string;
  outputTokens?: number;
  modelDurationMs?: number;
  historyRoundCount?: number;
}

export interface UsageStatusBarContextCacheLike {
  inputTokens?: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
  hitRate?: number | null;
  totalInputTokens?: number;
  totalCacheReadTokens?: number;
  totalCacheWriteTokens?: number;
}

export interface UsageStatusBarSessionUsageLike {
  contextWindow?: {
    usedTokens?: number;
    maxTokens?: number;
    cache?: UsageStatusBarContextCacheLike | null;
  } | null;
  cumulative?: {
    inputTokens?: number;
    outputTokens?: number;
    cacheReadTokens?: number;
    cacheWriteTokens?: number;
  } | null;
}

export interface UsageStatusBarTaskUsageLike {
  used?: number;
  size?: number;
}

export interface UsageStatusBarSessionTotals {
  totalTokens: number;
  modelErrorCount: number;
  inputTokens?: number;
  outputTokens?: number;
  cacheReadTokens?: number;
}

export interface UsageStatusBarDetailsLast {
  tpsGen?: number | null;
  tpsLast?: number | null;
  tpsE2e?: number | null;
  tpsRequest?: number | null;
  genMs?: number;
  genOutputTokens?: number;
  genRequests?: number;
  outputCoverage?: number | null;
  turnOutputTokens?: number;
  turnDurationMs?: number;
  ttftMs?: number | null;
  ttftPartial?: boolean;
  clientMs?: number | null;
  apiTtftMs?: number | null;
  inputTokens?: number;
  outputTokens?: number;
  reasoningTokens?: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
  cacheFreshTokens?: number;
  modelId?: string | null;
  providerId?: string | null;
  at?: number | null;
}

export interface UsageStatusBarDetailsLastTurn {
  turnId?: string | null;
  status?: string | null;
  requests?: number;
  retries?: number;
  toolCalls?: number;
  toolErrors?: number;
  inputTokens?: number;
  outputTokens?: number;
  reasoningTokens?: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
  totalTokens?: number;
  durationMs?: number;
  ttftMs?: number | null;
}

export interface UsageStatusBarDetailsToolRow {
  name?: string;
  count?: number;
  errors?: number;
  durationMs?: number;
}

export interface UsageStatusBarDetails {
  completedRequestCount?: number;
  turnCount?: number;
  toolCallCount?: number;
  retryCount?: number;
  lastRequestInput?: number;
  lastCompletedAt?: number | null;
  contextExceededAt?: number | null;
  contextExceeded?: boolean;
  latestModel?: { providerId?: string; modelId?: string } | null;
  errors?: { turns?: number; tools?: number; retries?: number; total?: number } | null;
  tools?: readonly UsageStatusBarDetailsToolRow[] | null;
  last?: UsageStatusBarDetailsLast | null;
  lastTurn?: UsageStatusBarDetailsLastTurn | null;
  codeAdditions?: number | null;
  codeDeletions?: number | null;
  codeFiles?: number | null;
}

export interface UsageStatusBarTaskUsageResultLike {
  totalTokens?: number;
  inputTokens?: number;
  outputTokens?: number;
  reasoningTokens?: number;
  cacheCreationTokens?: number;
  cacheReadTokens?: number;
  modelRequestCount?: number;
  modelErrorCount?: number;
  contextWindow?: number | null;
  details?: UsageStatusBarDetails | null;
}

export interface UsageStatusBarTodaySummaryLike {
  totalTokens?: number;
  inputTokens?: number;
  outputTokens?: number;
  reasoningTokens?: number;
  cacheCreationTokens?: number;
  cacheReadTokens?: number;
  requestCount?: number;
  retryCount?: number;
}

export interface UsageStatusBarTodayInput {
  summary?: UsageStatusBarTodaySummaryLike | null;
  dailyModelUsage?: readonly {
    date?: string;
    models?: readonly { totalTokens?: number }[];
  }[];
}

export interface UsageStatusBarModelInput {
  rows: readonly UsageStatusBarTurnHeaderLike[] | null | undefined;
  usage: UsageStatusBarSessionUsageLike | null | undefined;
  /** store 中兼容旧链路的上下文用量；快照缺 usage 时兜底。 */
  taskUsage?: UsageStatusBarTaskUsageLike | null;
  /** 会话累计（getTaskTokenUsage 完整结果，含 details/contextWindow）；读取失败时为 null。 */
  taskTokenUsage?: UsageStatusBarTaskUsageResultLike | null;
  /** 兼容旧调用：只含会话累计与模型错误数。 */
  sessionTotals?: UsageStatusBarSessionTotals | null;
  /** 今日合计（getAppUsageSnapshot("today") 的 summary）。 */
  today?: UsageStatusBarTodayInput | null;
  /** 兼容旧调用：只含今日 token 总数。 */
  todayTokens?: number | null;
  /** 设置里的手动上下文窗口覆盖值；null/未设置 = 自动。 */
  contextWindowOverride?: number | null;
  /** snapshot.control.lastError 的展示文案。 */
  lastError?: string | null;
}

export type UsageStatusBarTone = "ok" | "warm" | "hot" | "dim" | "exc";
export type UsageStatusBarSpeedBasis = "generation" | "lastRequest" | "endToEnd" | "turnHeader";
export type UsageStatusBarContextWindowSource = "override" | "native" | "catalog" | "fallback" | "none";

export const USAGE_STATUS_BAR_STALE_MS = 2 * 60 * 1000;
export const USAGE_STATUS_BAR_FALLBACK_CONTEXT_WINDOW = 1_000_000;

export interface UsageStatusBarFirstItem {
  /** 主显示速度：优先纯生成速度，其次端到端（speedBasis 标明）。 */
  tokensPerSecond: number | null;
  speedBasis: UsageStatusBarSpeedBasis | null;
  speedTone: UsageStatusBarTone;
  /** turn 级首字延迟（ms）。 */
  ttftMs: number | null;
  ttftPartial: boolean;
  ttftTone: UsageStatusBarTone;
  /** 0..1；分母为 input tokens。 */
  cacheHitRate: number | null;
  cacheTone: UsageStatusBarTone;
  /** 本轮模型请求数（来自 turn_usage，缺省回退可算请求数）。 */
  requests: number;
  measurableRequests: number;
  outputCoverage: number | null;
  endToEndTps: number | null;
  lastRequestTps: number | null;
  turnOutputTokens: number;
  turnDurationMs: number;
  generationMs: number;
  clientMs: number | null;
  apiTtftMs: number | null;
  inputTokens: number;
  outputTokens: number;
  reasoningTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  cacheFreshTokens: number;
  modelId: string | null;
  /** 最近一次完成请求的完成时刻（epoch ms）。 */
  at: number | null;
  hasData: boolean;
}

export interface UsageStatusBarContextInfo {
  used: number | null;
  window: number | null;
  percent: number | null;
  tone: UsageStatusBarTone;
  exceeded: boolean;
  exceededAt: number | null;
  windowSource: UsageStatusBarContextWindowSource;
}

export interface UsageStatusBarSessionInfo {
  tokens: number | null;
  turns: number | null;
  toolCalls: number;
  inputTokens: number;
  outputTokens: number;
  reasoningTokens: number;
  cacheReadTokens: number;
  cacheWriteTokens: number;
  requests: number;
  retries: number;
  codeAdditions: number | null;
  codeDeletions: number | null;
  codeFiles: number | null;
  hasData: boolean;
}

export interface UsageStatusBarToolError {
  name: string;
  errors: number;
  count: number;
}

export interface UsageStatusBarErrorInfo {
  total: number;
  turns: number;
  tools: number;
  retries: number;
  byTool: UsageStatusBarToolError[];
  lastErrorLabel: string | null;
}

export interface UsageStatusBarTodayInfo {
  totalTokens: number | null;
  inputTokens: number | null;
  outputTokens: number | null;
  reasoningTokens: number | null;
  cacheReadTokens: number | null;
  cacheWriteTokens: number | null;
  requests: number | null;
  retries: number | null;
  hasData: boolean;
}

export interface UsageStatusBarModel {
  first: UsageStatusBarFirstItem;
  context: UsageStatusBarContextInfo;
  session: UsageStatusBarSessionInfo;
  errors: UsageStatusBarErrorInfo;
  today: UsageStatusBarTodayInfo;
  active: boolean;
  /** 最近活动（完成）时刻；停滞判断与相对时间基准。 */
  lastActivityAt: number | null;
  hasAnyData: boolean;
}

export interface UsageStatusBarIdleAge {
  unit: "now" | "minute" | "hour" | "day";
  value: number;
}

export interface UsageStatusBarStallInfo {
  age: UsageStatusBarIdleAge | null;
  /** 一轮结束超过 2 分钟没有新请求：保留上一轮并显示相对时间。 */
  stale: boolean;
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function isNonNegativeNumber(value: unknown): value is number {
  return isFiniteNumber(value) && value >= 0;
}

function nonNegativeOrNull(value: unknown): number | null {
  return isNonNegativeNumber(value) ? value : null;
}

function positiveOrNull(value: unknown): number | null {
  return isFiniteNumber(value) && value > 0 ? value : null;
}

function nonNegativeInt(value: unknown): number {
  return isNonNegativeNumber(value) ? Math.floor(value) : 0;
}

function clampUnitRate(value: unknown): number | null {
  if (!isFiniteNumber(value)) return null;
  return Math.min(1, Math.max(0, value));
}

function rowSortValue(row: UsageStatusBarTurnHeaderLike): number {
  if (isFiniteNumber(row.rowId)) return row.rowId;
  return isFiniteNumber(row.createdAt) ? row.createdAt : -1;
}

/** 取窗口内最新一条 turnHeader；rows 为空或没有轮头时返回 null。 */
export function collectLatestTurnHeader(
  rows: readonly UsageStatusBarTurnHeaderLike[] | null | undefined,
): UsageStatusBarTurnHeaderLike | null {
  if (!rows || rows.length === 0) return null;
  let latest: UsageStatusBarTurnHeaderLike | null = null;
  let latestSort = Number.NEGATIVE_INFINITY;
  for (const row of rows) {
    if (!row || row.kind !== "turnHeader") continue;
    const sortValue = rowSortValue(row);
    if (latest === null || sortValue >= latestSort) {
      latest = row;
      latestSort = sortValue;
    }
  }
  return latest;
}

/** 旧快照的轮头可能缺 historyRoundCount；取窗口内最近一条带该字段的轮头。 */
export function collectLatestHistoryRoundCount(
  rows: readonly UsageStatusBarTurnHeaderLike[] | null | undefined,
): number | null {
  if (!rows || rows.length === 0) return null;
  let latestSort = Number.NEGATIVE_INFINITY;
  let latestCount: number | null = null;
  for (const row of rows) {
    if (!row || row.kind !== "turnHeader") continue;
    if (!isNonNegativeNumber(row.historyRoundCount)) continue;
    const sortValue = rowSortValue(row);
    if (sortValue >= latestSort) {
      latestSort = sortValue;
      latestCount = Math.floor(row.historyRoundCount);
    }
  }
  return latestCount;
}

export function countTurnHeaders(
  rows: readonly UsageStatusBarTurnHeaderLike[] | null | undefined,
): number | null {
  if (!rows || rows.length === 0) return null;
  let count = 0;
  for (const row of rows) {
    if (row && row.kind === "turnHeader") count += 1;
  }
  return count > 0 ? count : null;
}

/** 优先使用 provider 归一化的 hitRate；否则用累计缓存读写比例，并 clamp 到 0..1。 */
export function resolveCacheHitRate(
  cache: UsageStatusBarContextCacheLike | null | undefined,
  cumulative: UsageStatusBarSessionUsageLike["cumulative"],
): number | null {
  if (cache) {
    const direct = clampUnitRate(cache.hitRate);
    if (direct !== null) return direct;
    if (
      isNonNegativeNumber(cache.totalInputTokens) &&
      cache.totalInputTokens > 0 &&
      isNonNegativeNumber(cache.totalCacheReadTokens)
    ) {
      return clampUnitRate(cache.totalCacheReadTokens / cache.totalInputTokens);
    }
  }
  if (
    cumulative &&
    isNonNegativeNumber(cumulative.inputTokens) &&
    cumulative.inputTokens > 0 &&
    isNonNegativeNumber(cumulative.cacheReadTokens)
  ) {
    return clampUnitRate(cumulative.cacheReadTokens / cumulative.inputTokens);
  }
  return null;
}

function classifySpeedTone(value: number | null): UsageStatusBarTone {
  if (!isFiniteNumber(value) || value <= 0) return "dim";
  if (value >= 100) return "ok";
  if (value >= 50) return "warm";
  return "hot";
}

function classifyTtftTone(ms: number | null): UsageStatusBarTone {
  if (!isFiniteNumber(ms) || ms <= 0) return "dim";
  if (ms <= 5_000) return "ok";
  if (ms <= 15_000) return "warm";
  return "hot";
}

function classifyCacheTone(rate: number | null): UsageStatusBarTone {
  if (rate === null) return "dim";
  if (rate >= 0.9) return "ok";
  if (rate >= 0.5) return "warm";
  return "hot";
}

export function resolveSpeedTone(value: number | null): UsageStatusBarTone {
  return classifySpeedTone(value);
}

export function resolveTtftTone(ms: number | null): UsageStatusBarTone {
  return classifyTtftTone(ms);
}

export function resolveCacheTone(rate: number | null): UsageStatusBarTone {
  return classifyCacheTone(rate);
}

export function classifyContextTone(
  percent: number | null,
  window: number | null,
  exceeded: boolean,
): UsageStatusBarTone {
  if (exceeded) return "exc";
  if (percent === null || !isFiniteNumber(percent) || window === null || !isFiniteNumber(window) || window <= 0) {
    return "dim";
  }
  const big = window >= 1_000_000;
  if (percent >= (big ? 60 : 85)) return "hot";
  if (percent >= (big ? 40 : 70)) return "warm";
  return "ok";
}

function resolveTokensPerSecond(turn: UsageStatusBarTurnHeaderLike | null): number | null {
  if (!turn) return null;
  const outputTokens = turn.outputTokens;
  const modelDurationMs = turn.modelDurationMs;
  if (!isNonNegativeNumber(outputTokens) || outputTokens <= 0) return null;
  if (!isFiniteNumber(modelDurationMs) || modelDurationMs <= 0) return null;
  return outputTokens / (modelDurationMs / 1000);
}

function buildFirstItem(input: {
  details: UsageStatusBarDetails | null;
  latestTurn: UsageStatusBarTurnHeaderLike | null;
  usage: UsageStatusBarSessionUsageLike | null | undefined;
}): UsageStatusBarFirstItem {
  const { details, latestTurn, usage } = input;
  const last = details?.last ?? null;
  const lastTurn = details?.lastTurn ?? null;

  const speedGeneration = positiveOrNull(last?.tpsGen);
  const speedLastRequest = positiveOrNull(last?.tpsLast);
  const speedRequestE2e = positiveOrNull(last?.tpsRequest);
  const speedTurnE2e = positiveOrNull(last?.tpsE2e);
  let tokensPerSecond: number | null = null;
  let speedBasis: UsageStatusBarSpeedBasis | null = null;
  if (speedGeneration !== null) {
    tokensPerSecond = speedGeneration;
    speedBasis = "generation";
  } else if (speedLastRequest !== null) {
    tokensPerSecond = speedLastRequest;
    speedBasis = "lastRequest";
  } else if (speedRequestE2e !== null) {
    tokensPerSecond = speedRequestE2e;
    speedBasis = "endToEnd";
  } else if (speedTurnE2e !== null) {
    tokensPerSecond = speedTurnE2e;
    speedBasis = "endToEnd";
  } else {
    const legacy = resolveTokensPerSecond(latestTurn);
    if (legacy !== null) {
      tokensPerSecond = legacy;
      speedBasis = "turnHeader";
    }
  }

  // 首字：turn 级优先；turn 未结束/未落行时后端会返回本轮第一条请求的近似值（partial）。
  const ttftFromLast = positiveOrNull(last?.ttftMs);
  const ttftFromTurn = positiveOrNull(lastTurn?.ttftMs);
  const ttftMs = ttftFromLast ?? ttftFromTurn;
  const ttftPartial = ttftMs !== null && (last?.ttftPartial === true || (ttftFromLast === null && lastTurn?.status === "running"));

  // 缓存命中率：cache_read ÷ input（分母只能是 input），两位小数展示。
  let cacheHitRate: number | null = null;
  if (
    last &&
    isNonNegativeNumber(last.inputTokens) &&
    last.inputTokens > 0 &&
    isNonNegativeNumber(last.cacheReadTokens)
  ) {
    cacheHitRate = clampUnitRate(last.cacheReadTokens / last.inputTokens);
  }
  if (cacheHitRate === null) {
    if (details) {
      const totalInput = details.lastRequestInput ?? 0;
      const cacheRead = last?.cacheReadTokens ?? 0;
      if (totalInput > 0 && cacheRead >= 0) {
        cacheHitRate = clampUnitRate(cacheRead / totalInput);
      }
    }
  }
  if (cacheHitRate === null) {
    cacheHitRate = resolveCacheHitRate(usage?.contextWindow?.cache, usage?.cumulative);
  }

  const inputTokens = nonNegativeInt(last?.inputTokens);
  const outputTokens = nonNegativeInt(last?.outputTokens);
  const reasoningTokens = nonNegativeInt(last?.reasoningTokens);
  const cacheReadTokens = nonNegativeInt(last?.cacheReadTokens);
  const cacheWriteTokens = nonNegativeInt(last?.cacheWriteTokens);
  const cacheFreshTokens =
    isNonNegativeNumber(last?.cacheFreshTokens)
      ? Math.floor(last.cacheFreshTokens)
      : Math.max(0, inputTokens - cacheReadTokens);
  const measurableRequests = nonNegativeInt(last?.genRequests);
  const requests = nonNegativeInt(lastTurn?.requests) || measurableRequests;
  const genRequests = measurableRequests;
  const at = positiveOrNull(last?.at) ?? positiveOrNull(details?.lastCompletedAt);
  const turnOutputTokens = nonNegativeInt(last?.turnOutputTokens) || nonNegativeInt(lastTurn?.outputTokens);
  const turnDurationMs = nonNegativeInt(last?.turnDurationMs) || nonNegativeInt(lastTurn?.durationMs);
  const modelId =
    (last?.modelId && last.modelId.trim()) ||
    (details?.latestModel?.modelId && details.latestModel.modelId.trim()) ||
    null;

  return {
    tokensPerSecond,
    speedBasis,
    speedTone: classifySpeedTone(tokensPerSecond),
    ttftMs,
    ttftPartial,
    ttftTone: classifyTtftTone(ttftMs),
    cacheHitRate,
    cacheTone: classifyCacheTone(cacheHitRate),
    requests,
    measurableRequests: genRequests,
    outputCoverage: nonNegativeOrNull(last?.outputCoverage),
    endToEndTps: speedTurnE2e ?? speedRequestE2e,
    lastRequestTps: speedLastRequest,
    turnOutputTokens,
    turnDurationMs,
    generationMs: nonNegativeInt(last?.genMs),
    clientMs: nonNegativeOrNull(last?.clientMs),
    apiTtftMs: nonNegativeOrNull(last?.apiTtftMs),
    inputTokens,
    outputTokens,
    reasoningTokens,
    cacheReadTokens,
    cacheWriteTokens,
    cacheFreshTokens,
    modelId,
    at: at ?? null,
    hasData: tokensPerSecond !== null || ttftMs !== null || inputTokens > 0 || at !== null,
  };
}

function buildContextInfo(input: {
  details: UsageStatusBarDetails | null;
  usage: UsageStatusBarSessionUsageLike | null | undefined;
  taskUsage: UsageStatusBarTaskUsageLike | null | undefined;
  taskTokenUsage: UsageStatusBarTaskUsageResultLike | null | undefined;
  contextWindowOverride: number | null;
}): UsageStatusBarContextInfo {
  const { details, usage, taskUsage, taskTokenUsage, contextWindowOverride } = input;
  const last = details?.last ?? null;

  let used: number | null = null;
  if (details) {
    used = nonNegativeOrNull(details.lastRequestInput) ?? nonNegativeOrNull(last?.inputTokens) ?? 0;
  } else if (last && isNonNegativeNumber(last.inputTokens)) {
    used = last.inputTokens;
  } else if (isNonNegativeNumber(usage?.contextWindow?.usedTokens)) {
    used = usage.contextWindow.usedTokens;
  } else if (isNonNegativeNumber(taskUsage?.used)) {
    used = taskUsage.used;
  }

  const override = normalizeUsageStatusBarContextWindow(contextWindowOverride);
  let window: number | null = null;
  let windowSource: UsageStatusBarContextWindowSource = "none";
  if (override !== null) {
    window = override;
    windowSource = "override";
  } else {
    const snapshotWindow = positiveOrNull(usage?.contextWindow?.maxTokens);
    const runtimeWindow =
      taskUsage && isFiniteNumber(taskUsage.size) && taskUsage.size > 0
        ? Math.round(taskUsage.size)
        : null;
    const catalogWindow = positiveOrNull(taskTokenUsage?.contextWindow);
    if (snapshotWindow !== null) {
      window = snapshotWindow;
      windowSource = "native";
    } else if (runtimeWindow !== null) {
      window = runtimeWindow;
      windowSource = "native";
    } else if (catalogWindow !== null) {
      window = catalogWindow;
      windowSource = "catalog";
    } else {
      window = USAGE_STATUS_BAR_FALLBACK_CONTEXT_WINDOW;
      windowSource = "fallback";
    }
  }

  const percent =
    used !== null && window !== null && window > 0 ? (used / window) * 100 : null;
  const exceeded = details?.contextExceeded === true;
  return {
    used,
    window,
    percent,
    tone: classifyContextTone(percent, window, exceeded),
    exceeded,
    exceededAt: positiveOrNull(details?.contextExceededAt),
    windowSource,
  };
}

function resolveSessionTokens(
  taskTokenUsage: UsageStatusBarTaskUsageResultLike | null | undefined,
  totals: UsageStatusBarSessionTotals | null | undefined,
  usage: UsageStatusBarSessionUsageLike | null | undefined,
): number | null {
  if (taskTokenUsage && isNonNegativeNumber(taskTokenUsage.totalTokens)) {
    return taskTokenUsage.totalTokens;
  }
  if (totals && isNonNegativeNumber(totals.totalTokens)) return totals.totalTokens;
  const input = usage?.cumulative?.inputTokens;
  const output = usage?.cumulative?.outputTokens;
  if (isNonNegativeNumber(input) && isNonNegativeNumber(output)) return input + output;
  return null;
}

function buildSessionInfo(input: {
  details: UsageStatusBarDetails | null;
  taskTokenUsage: UsageStatusBarTaskUsageResultLike | null | undefined;
  sessionTotals: UsageStatusBarSessionTotals | null | undefined;
  usage: UsageStatusBarSessionUsageLike | null | undefined;
  rows: readonly UsageStatusBarTurnHeaderLike[] | null | undefined;
}): UsageStatusBarSessionInfo {
  const { details, taskTokenUsage, sessionTotals, usage, rows } = input;
  const tokens = resolveSessionTokens(taskTokenUsage, sessionTotals, usage);
  const turns = details
    ? nonNegativeInt(details.turnCount)
    : (collectLatestHistoryRoundCount(rows) ?? countTurnHeaders(rows));
  const inputTokens =
    nonNegativeOrNull(taskTokenUsage?.inputTokens) ??
    nonNegativeOrNull(usage?.cumulative?.inputTokens) ??
    nonNegativeOrNull(sessionTotals?.inputTokens) ??
    0;
  const outputTokens =
    nonNegativeOrNull(taskTokenUsage?.outputTokens) ??
    nonNegativeOrNull(usage?.cumulative?.outputTokens) ??
    nonNegativeOrNull(sessionTotals?.outputTokens) ??
    0;
  const reasoningTokens = nonNegativeOrNull(taskTokenUsage?.reasoningTokens) ?? 0;
  const cacheReadTokens =
    nonNegativeOrNull(taskTokenUsage?.cacheReadTokens) ??
    nonNegativeOrNull(usage?.cumulative?.cacheReadTokens) ??
    nonNegativeOrNull(sessionTotals?.cacheReadTokens) ??
    0;
  const cacheWriteTokens =
    nonNegativeOrNull(taskTokenUsage?.cacheCreationTokens) ??
    nonNegativeOrNull(usage?.cumulative?.cacheWriteTokens) ??
    0;
  const requests = details
    ? nonNegativeInt(details.completedRequestCount)
    : nonNegativeOrNull(taskTokenUsage?.modelRequestCount) ?? 0;
  const retries = details ? nonNegativeInt(details.retryCount) : 0;
  return {
    tokens,
    turns,
    toolCalls: details ? nonNegativeInt(details.toolCallCount) : 0,
    inputTokens,
    outputTokens,
    reasoningTokens,
    cacheReadTokens,
    cacheWriteTokens,
    requests,
    retries,
    codeAdditions: nonNegativeOrNull(details?.codeAdditions),
    codeDeletions: nonNegativeOrNull(details?.codeDeletions),
    codeFiles: nonNegativeOrNull(details?.codeFiles),
    hasData: tokens !== null || turns !== null || (details?.completedRequestCount ?? 0) > 0,
  };
}

function buildErrorInfo(input: {
  details: UsageStatusBarDetails | null;
  taskTokenUsage: UsageStatusBarTaskUsageResultLike | null | undefined;
  sessionTotals: UsageStatusBarSessionTotals | null | undefined;
  lastError: string | null | undefined;
}): UsageStatusBarErrorInfo {
  const { details, taskTokenUsage, sessionTotals, lastError } = input;
  const lastErrorLabel = lastError?.trim() || null;
  if (details) {
    const errors = details.errors;
    const turns = nonNegativeInt(errors?.turns);
    const tools = nonNegativeInt(errors?.tools);
    const retries = nonNegativeInt(errors?.retries);
    const declaredTotal = nonNegativeInt(errors?.total);
    const total = declaredTotal > 0 ? declaredTotal : turns + tools + retries;
    const byTool: UsageStatusBarToolError[] = [];
    for (const tool of details.tools ?? []) {
      if (!tool) continue;
      const toolErrors = nonNegativeInt(tool.errors);
      if (toolErrors <= 0) continue;
      byTool.push({
        name: tool.name?.trim() || "?",
        errors: toolErrors,
        count: nonNegativeInt(tool.count),
      });
    }
    return {
      total,
      turns,
      tools,
      retries,
      byTool,
      lastErrorLabel: total > 0 ? lastErrorLabel : null,
    };
  }
  const legacyCount =
    nonNegativeOrNull(sessionTotals?.modelErrorCount) ??
    nonNegativeOrNull(taskTokenUsage?.modelErrorCount) ??
    (lastErrorLabel ? 1 : 0);
  const total = Math.floor(legacyCount);
  return {
    total,
    turns: total,
    tools: 0,
    retries: 0,
    byTool: [],
    lastErrorLabel: total > 0 ? lastErrorLabel : null,
  };
}

function buildTodayInfo(input: {
  today: UsageStatusBarTodayInput | null | undefined;
  todayTokens: number | null | undefined;
}): UsageStatusBarTodayInfo {
  const summary = input.today?.summary ?? null;
  let totalTokens: number | null = null;
  if (summary && isNonNegativeNumber(summary.totalTokens)) {
    totalTokens = summary.totalTokens;
  } else if (isNonNegativeNumber(input.todayTokens)) {
    totalTokens = input.todayTokens;
  }
  const hasSummary = summary !== null && summary !== undefined;
  return {
    totalTokens,
    inputTokens: nonNegativeOrNull(summary?.inputTokens),
    outputTokens: nonNegativeOrNull(summary?.outputTokens),
    reasoningTokens: nonNegativeOrNull(summary?.reasoningTokens),
    cacheReadTokens: nonNegativeOrNull(summary?.cacheReadTokens),
    cacheWriteTokens: nonNegativeOrNull(summary?.cacheCreationTokens),
    requests: nonNegativeOrNull(summary?.requestCount),
    retries: nonNegativeOrNull(summary?.retryCount),
    hasData: totalTokens !== null || hasSummary,
  };
}

export function buildUsageStatusBarModel(input: UsageStatusBarModelInput): UsageStatusBarModel {
  const details = input.taskTokenUsage?.details ?? null;
  const latestTurn = collectLatestTurnHeader(input.rows);
  const first = buildFirstItem({ details, latestTurn, usage: input.usage });
  const context = buildContextInfo({
    details,
    usage: input.usage,
    taskUsage: input.taskUsage,
    taskTokenUsage: input.taskTokenUsage,
    contextWindowOverride: input.contextWindowOverride ?? null,
  });
  const session = buildSessionInfo({
    details,
    taskTokenUsage: input.taskTokenUsage,
    sessionTotals: input.sessionTotals,
    usage: input.usage,
    rows: input.rows,
  });
  const errors = buildErrorInfo({
    details,
    taskTokenUsage: input.taskTokenUsage,
    sessionTotals: input.sessionTotals,
    lastError: input.lastError,
  });
  const today = buildTodayInfo({ today: input.today, todayTokens: input.todayTokens });

  const active = latestTurn?.state === "running";
  const legacyActivityAt = latestTurn
    ? isFiniteNumber(latestTurn.endedAt)
      ? latestTurn.endedAt
      : isFiniteNumber(latestTurn.createdAt)
        ? latestTurn.createdAt
        : null
    : null;
  const lastActivityAt = first.at ?? legacyActivityAt;

  return {
    first,
    context,
    session,
    errors,
    today,
    active,
    lastActivityAt,
    hasAnyData:
      first.hasData ||
      session.hasData ||
      errors.total > 0 ||
      today.totalTokens !== null ||
      today.hasData ||
      context.exceeded,
  };
}

/** 相对时间只到“天”；未来时间或无效基准返回 null，避免出现负数。 */
export function resolveIdleAge(
  now: number,
  lastActivityAt: number | null | undefined,
): UsageStatusBarIdleAge | null {
  if (!isFiniteNumber(now) || !isFiniteNumber(lastActivityAt)) return null;
  const elapsedMs = now - lastActivityAt;
  if (elapsedMs < 0) return null;
  if (elapsedMs < 60_000) return { unit: "now", value: 0 };
  const minutes = Math.floor(elapsedMs / 60_000);
  if (minutes < 60) return { unit: "minute", value: minutes };
  const hours = Math.floor(elapsedMs / 3_600_000);
  if (hours < 24) return { unit: "hour", value: hours };
  return { unit: "day", value: Math.floor(elapsedMs / 86_400_000) };
}

/**
 * 停滞判定：运行中不显示相对时间；一轮结束超过 2 分钟没有新请求时保留上一轮数据并标注。
 */
export function resolveUsageStatusBarStall(
  now: number,
  lastActivityAt: number | null | undefined,
  active: boolean,
): UsageStatusBarStallInfo {
  if (active) return { age: null, stale: false };
  const age = resolveIdleAge(now, lastActivityAt);
  if (!age || !isFiniteNumber(lastActivityAt)) return { age, stale: false };
  const elapsedMs = now - lastActivityAt;
  return { age, stale: elapsedMs > USAGE_STATUS_BAR_STALE_MS };
}

/** 本地时区的 YYYY-MM-DD；不能使用 toISOString（那是 UTC 日期）。 */
export function formatLocalDateKey(timestamp: number): string | null {
  if (!isFiniteNumber(timestamp)) return null;
  const date = new Date(timestamp);
  if (Number.isNaN(date.getTime())) return null;
  const year = date.getFullYear();
  const month = String(date.getMonth() + 1).padStart(2, "0");
  const day = String(date.getDate()).padStart(2, "0");
  return `${year}-${month}-${day}`;
}

/** 7d 快照的 dailyModelUsage 中与本地今天匹配的合计；没有快照时返回 null。 */
export function resolveTodayTokenTotal(
  snapshot:
    | {
        dailyModelUsage?: readonly {
          date?: string;
          models?: readonly { totalTokens?: number }[];
        }[];
      }
    | null
    | undefined,
  now: number,
): number | null {
  if (!snapshot?.dailyModelUsage) return null;
  const todayKey = formatLocalDateKey(now);
  if (!todayKey) return null;
  const row = snapshot.dailyModelUsage.find((item) => item?.date === todayKey);
  if (!row) return null;
  let total = 0;
  for (const model of row.models ?? []) {
    if (isNonNegativeNumber(model?.totalTokens)) total += model.totalTokens;
  }
  return total;
}

export function formatCompactUsageNumber(locale: string, value: number | null): string {
  if (value === null || !isFiniteNumber(value)) return "—";
  const formatted = formatCompactTokenNumber(locale, value);
  return formatted || "—";
}

export function formatTokensPerSecond(locale: string, value: number | null): string {
  if (value === null || !isFiniteNumber(value)) return "—";
  return new Intl.NumberFormat(locale || undefined, {
    maximumFractionDigits: 1,
    minimumFractionDigits: 0,
  }).format(value);
}

/** 首字延迟 / 耗时：与参考插件一致的 “8.4s” 形式。 */
export function formatSeconds(ms: number | null): string {
  if (ms === null || !isFiniteNumber(ms) || ms <= 0) return "—";
  return `${(ms / 1000).toFixed(1)}s`;
}

/** 缓存命中率保留两位小数（99.968% → 99.97%，不会显示成 100%）。 */
export function formatCacheHitRate(locale: string, value: number | null): string {
  const rate = clampUnitRate(value);
  if (rate === null) return "—";
  return new Intl.NumberFormat(locale || undefined, {
    style: "percent",
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  }).format(rate);
}

export function formatContextPercent(percent: number | null): string {
  if (percent === null || !isFiniteNumber(percent)) return "—";
  return `${percent.toFixed(1)}%`;
}

export function formatContextUsage(
  locale: string,
  used: number | null,
  window: number | null,
): string {
  if (used === null || window === null || window <= 0) return "—";
  return `${formatCompactUsageNumber(locale, used)} / ${formatCompactUsageNumber(locale, window)}`;
}

export function formatTurnCount(value: number | null): string {
  return value === null || !isFiniteNumber(value) ? "—" : String(Math.max(0, Math.floor(value)));
}

/** 会话累计里跟在 token 后的缓存命中率（整数百分比，只作弱化补充）。 */
export function formatInlineCachePercent(cacheReadTokens: number, inputTokens: number): string {
  if (!isNonNegativeNumber(cacheReadTokens) || !isNonNegativeNumber(inputTokens) || inputTokens <= 0) {
    return "";
  }
  return `${Math.round(Math.min(1, cacheReadTokens / inputTokens) * 100)}%`;
}

/** 本地时间 HH:MM:SS（悬停里的完成时刻）。 */
export function formatLocalClockTime(timestamp: number | null): string {
  if (timestamp === null || !isFiniteNumber(timestamp)) return "";
  const date = new Date(timestamp);
  if (Number.isNaN(date.getTime())) return "";
  const hours = String(date.getHours()).padStart(2, "0");
  const minutes = String(date.getMinutes()).padStart(2, "0");
  const seconds = String(date.getSeconds()).padStart(2, "0");
  return `${hours}:${minutes}:${seconds}`;
}
