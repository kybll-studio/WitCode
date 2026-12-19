import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import {
  CalendarDays,
  CircleAlert,
  Database,
  MessageSquare,
  Wrench,
  Zap,
} from "lucide-react";
import type { ConversationSnapshot } from "@witcode/shared/witcode-protocol-v4";
import { useWitCodeIntl, type IntlInstance } from "@/i18n/IntlProvider.js";
import { LOCALE_MESSAGES } from "@/i18n/localeMessages.js";
import { useWitCodeStore } from "@/store/StoreProvider.js";
import { useAppUsageStats } from "@/hooks/useUsageStats.js";
import { useLiveTokenUsage } from "@/hooks/useLiveTokenUsage.js";
import {
  DEFAULT_USAGE_STATUS_BAR_DISPLAY,
  hasVisibleUsageStatusBarItem,
  type UsageStatusBarDisplay,
  type UsageStatusBarLanguage,
} from "@/v4/usage/usageStatusBarPreferences.js";
import {
  formatCacheHitRate,
  formatCompactUsageNumber,
  formatContextPercent,
  formatInlineCachePercent,
  formatLocalClockTime,
  formatSeconds,
  formatTokensPerSecond,
  resolveIdleAge,
  resolveUsageStatusBarStall,
  type UsageStatusBarIdleAge,
  type UsageStatusBarModel,
  type UsageStatusBarTodayInput,
  type UsageStatusBarTone,
  type UsageStatusBarToolError,
} from "@/v4/usage/usageStatusBarModel.js";

export interface UsageStatusBarProps {
  snapshot: ConversationSnapshot | null;
  sessionId?: string | null;
  workspacePath: string;
  workspaceIdentity?: string;
}

export interface UsageStatusBarViewProps {
  model: UsageStatusBarModel;
  enabled: boolean;
  locale: string;
  now: number;
  intl: IntlInstance;
  /** 五项显示开关；缺省全开。 */
  display?: UsageStatusBarDisplay;
}

const TONE_TEXT_CLASS: Record<UsageStatusBarTone, string> = {
  ok: "text-success",
  warm: "text-warning",
  hot: "text-destructive",
  exc: "text-destructive animate-pulse motion-reduce:animate-none",
  dim: "text-muted-foreground/70",
};

const ITEM_CLASS =
  "group relative inline-flex shrink-0 items-center gap-1 whitespace-nowrap rounded-md px-1.5 py-0.5 outline-none transition-colors hover:bg-hover focus-visible:ring-1 focus-visible:ring-ring";
const INNER_SEP_CLASS = "mx-1 h-2.5 w-px shrink-0 bg-border/60";
const OUTER_SEP_CLASS = "mx-0.5 h-3.5 w-px shrink-0 bg-border/70";
const ICON_CLASS = "size-3 shrink-0 opacity-80";
const TIP_CLASS =
  "pointer-events-none invisible absolute bottom-[calc(100%+8px)] left-0 z-50 w-max max-w-[420px] whitespace-pre-line rounded-[10px] border border-border bg-popover/95 px-3 py-2 text-left font-mono text-[12px] leading-[1.6] font-normal text-popover-foreground opacity-0 shadow-lg backdrop-blur-md transition-opacity duration-100 group-hover:visible group-hover:opacity-100 group-focus-visible:visible group-focus-visible:opacity-100";

function tx(intl: IntlInstance, id: string, values?: Record<string, string | number>): string {
  return intl.formatMessage({ id }, values);
}

function formatAge(intl: IntlInstance, age: UsageStatusBarIdleAge): string {
  switch (age.unit) {
    case "now":
      return tx(intl, "usageStatusBar.justNow");
    case "minute":
      return tx(intl, "usageStatusBar.minutesAgo", { count: age.value });
    case "hour":
      return tx(intl, "usageStatusBar.hoursAgo", { count: age.value });
    case "day":
      return tx(intl, "usageStatusBar.daysAgo", { count: age.value });
  }
}

function buildFirstTooltip(
  intl: IntlInstance,
  locale: string,
  model: UsageStatusBarModel,
  now: number,
): string {
  const f = model.first;
  if (!f.hasData) return tx(intl, "usageStatusBar.noData");
  const lines: string[] = [tx(intl, "usageStatusBar.speedTip")];
  if (f.requests > 0 && f.measurableRequests > 0) {
    lines.push(
      tx(intl, "usageStatusBar.speedCoverage", {
        requests: f.requests,
        measurable: f.measurableRequests,
        coverage: Math.round((f.outputCoverage ?? 0) * 100),
      }),
    );
  }
  if (f.speedBasis === "endToEnd") lines.push(tx(intl, "usageStatusBar.speedEndToEndNote"));

  const compareParts = [
    tx(intl, "usageStatusBar.compareEndToEnd", {
      value:
        f.endToEndTps !== null ? formatTokensPerSecond(locale, f.endToEndTps) : "–",
    }),
  ];
  if (f.speedBasis === "generation" && f.lastRequestTps !== null) {
    compareParts.push(
      tx(intl, "usageStatusBar.lastRequestSpeed", {
        value: formatTokensPerSecond(locale, f.lastRequestTps),
      }),
    );
  }
  if (f.turnOutputTokens > 0) {
    compareParts.push(
      tx(intl, "usageStatusBar.turnOutputLine", {
        output: formatCompactUsageNumber(locale, f.turnOutputTokens),
      }) +
        (f.turnDurationMs > 0
          ? ` / ${tx(intl, "usageStatusBar.totalDurationLine", { value: formatSeconds(f.turnDurationMs) })}`
          : ""),
    );
  }
  lines.push(compareParts.join(" · "));

  let ttftLine = tx(intl, "usageStatusBar.ttftTip");
  if (f.apiTtftMs !== null && f.clientMs !== null && f.clientMs > 0) {
    ttftLine += ` ${tx(intl, "usageStatusBar.ttftBreakdown", {
      api: formatSeconds(f.apiTtftMs),
      client: formatSeconds(f.clientMs),
    })}`;
  }
  lines.push(ttftLine);
  if (f.ttftPartial) lines.push(tx(intl, "usageStatusBar.ttftPartialNote"));
  if (f.at !== null) {
    const age = resolveIdleAge(now, f.at);
    if (age) {
      lines.push(
        tx(intl, "usageStatusBar.lastTurnCompleted", {
          ago: formatAge(intl, age),
          time: formatLocalClockTime(f.at),
        }),
      );
    }
  }

  const cacheText = tx(intl, "usageStatusBar.cacheTip", {
    read: formatCompactUsageNumber(locale, f.cacheReadTokens),
    input: formatCompactUsageNumber(locale, f.inputTokens),
    rate: f.cacheHitRate !== null ? formatCacheHitRate(locale, f.cacheHitRate) : "–",
  });
  lines.push(cacheText);
  if (f.cacheWriteTokens > 0) {
    lines.push(
      tx(intl, "usageStatusBar.cacheWriteLine", {
        value: formatCompactUsageNumber(locale, f.cacheWriteTokens),
      }),
    );
  }
  if (f.modelId) {
    lines.push(tx(intl, "usageStatusBar.modelLabel", { model: f.modelId }));
  }
  lines.push(tx(intl, "usageStatusBar.thresholdsTip"));
  return lines.join("\n");
}

function buildContextTooltip(intl: IntlInstance, locale: string, model: UsageStatusBarModel): string {
  const c = model.context;
  const lines: string[] = [tx(intl, "usageStatusBar.contextTip")];
  if (c.used !== null && c.window !== null && c.window > 0) {
    lines.push(
      tx(intl, "usageStatusBar.contextUsedLine", {
        used: formatCompactUsageNumber(locale, c.used),
        window: formatCompactUsageNumber(locale, c.window),
      }),
    );
    lines.push(
      tx(
        intl,
        c.window >= 1_000_000
          ? "usageStatusBar.contextThresholdsBig"
          : "usageStatusBar.contextThresholds",
      ),
    );
    lines.push(tx(intl, `usageStatusBar.contextWindowSource.${c.windowSource}`));
    if (c.exceeded) {
      lines.push(
        tx(intl, "usageStatusBar.contextExceededTip", {
          time: formatLocalClockTime(c.exceededAt) || "?",
        }),
      );
    }
  } else {
    lines.push(tx(intl, "usageStatusBar.contextNoData"));
  }
  return lines.join("\n");
}

function formatToolErrorList(byTool: readonly UsageStatusBarToolError[]): string {
  return byTool.map((tool) => `${tool.name} ${tool.errors}`).join(" · ");
}

function buildSessionTooltip(intl: IntlInstance, locale: string, model: UsageStatusBarModel): string {
  const s = model.session;
  const io =
    tx(intl, "usageStatusBar.ioLine", {
      input: formatCompactUsageNumber(locale, s.inputTokens),
      output: formatCompactUsageNumber(locale, s.outputTokens),
      cacheRead: formatCompactUsageNumber(locale, s.cacheReadTokens),
    }) +
    (s.cacheWriteTokens > 0
      ? tx(intl, "usageStatusBar.cacheWritePart", {
          value: formatCompactUsageNumber(locale, s.cacheWriteTokens),
        })
      : "") +
    (s.reasoningTokens > 0
      ? tx(intl, "usageStatusBar.thinkingPart", {
          value: formatCompactUsageNumber(locale, s.reasoningTokens),
        })
      : "");
  const counts =
    tx(intl, "usageStatusBar.sessionCountsLine", {
      turns: s.turns ?? 0,
      requests: s.requests,
      toolCalls: s.toolCalls,
    }) + (s.retries > 0 ? tx(intl, "usageStatusBar.retriesInline", { count: s.retries }) : "");
  const lines = [tx(intl, "usageStatusBar.sessionTip"), io, counts];
  if (s.codeAdditions !== null || s.codeDeletions !== null) {
    lines.push(
      tx(intl, "usageStatusBar.codeChangesLine", {
        add: s.codeAdditions ?? 0,
        del: s.codeDeletions ?? 0,
      }) +
        (s.codeFiles !== null && s.codeFiles > 0
          ? tx(intl, "usageStatusBar.codeFilesPart", { files: s.codeFiles })
          : ""),
    );
  }
  return lines.join("\n");
}

function buildErrorsTooltip(intl: IntlInstance, model: UsageStatusBarModel): string {
  const e = model.errors;
  const lines = [
    tx(intl, "usageStatusBar.errorsTip"),
    tx(intl, "usageStatusBar.errorsLine", {
      turns: e.turns,
      tools: e.tools,
      retries: e.retries,
    }),
  ];
  if (e.total === 0) lines.push(tx(intl, "usageStatusBar.noErrors"));
  if (e.byTool.length > 0) {
    lines.push(tx(intl, "usageStatusBar.byToolLine", { list: formatToolErrorList(e.byTool) }));
  }
  if (e.lastErrorLabel) {
    lines.push(tx(intl, "usageStatusBar.lastErrorLine", { message: e.lastErrorLabel }));
  }
  return lines.join("\n");
}

function buildTodayTooltip(intl: IntlInstance, locale: string, model: UsageStatusBarModel): string {
  const t = model.today;
  const lines = [tx(intl, "usageStatusBar.todayTip")];
  if (t.totalTokens === null && !t.hasData) {
    lines.push(tx(intl, "usageStatusBar.todayNoData"));
    return lines.join("\n");
  }
  lines.push(
    tx(intl, "usageStatusBar.ioLine", {
      input: formatCompactUsageNumber(locale, t.inputTokens),
      output: formatCompactUsageNumber(locale, t.outputTokens),
      cacheRead: formatCompactUsageNumber(locale, t.cacheReadTokens),
    }) +
      (t.cacheWriteTokens !== null && t.cacheWriteTokens > 0
        ? tx(intl, "usageStatusBar.cacheWritePart", {
            value: formatCompactUsageNumber(locale, t.cacheWriteTokens),
          })
        : "") +
      (t.reasoningTokens !== null && t.reasoningTokens > 0
        ? tx(intl, "usageStatusBar.thinkingPart", {
            value: formatCompactUsageNumber(locale, t.reasoningTokens),
          })
        : ""),
  );
  lines.push(
    tx(intl, "usageStatusBar.todayRequestsLine", { requests: t.requests ?? 0 }) +
      (t.retries !== null && t.retries > 0
        ? tx(intl, "usageStatusBar.retriesInline", { count: t.retries })
        : ""),
  );
  return lines.join("\n");
}

function ItemTip({ text }: { text: string }) {
  return (
    <span role="tooltip" className={TIP_CLASS}>
      {text}
    </span>
  );
}

function FirstStatusItem({
  model,
  locale,
  now,
  intl,
}: {
  model: UsageStatusBarModel;
  locale: string;
  now: number;
  intl: IntlInstance;
}) {
  const f = model.first;
  const stall = resolveUsageStatusBarStall(now, f.at, model.active);
  const stallText = stall.stale && stall.age ? formatAge(intl, stall.age) : "";
  const speedText =
    f.tokensPerSecond !== null ? formatTokensPerSecond(locale, f.tokensPerSecond) : null;
  const ttftText = formatSeconds(f.ttftMs);
  const cacheText = formatCacheHitRate(locale, f.cacheHitRate);
  const ariaLabel = tx(intl, "usageStatusBar.ariaFirst", {
    speed: speedText !== null ? `${speedText} t/s` : "–",
    ttft: f.ttftMs !== null ? ttftText : "–",
    cache: f.cacheHitRate !== null ? cacheText : "–",
  });

  return (
    <span
      className={ITEM_CLASS}
      tabIndex={0}
      aria-label={ariaLabel}
      data-testid="usage-status-bar-first"
      data-tone={f.speedTone}
    >
      <Zap className={ICON_CLASS} aria-hidden="true" />
      {speedText !== null ? (
        <>
          <span className={`font-bold tabular-nums ${TONE_TEXT_CLASS[f.speedTone]}`}>{speedText}</span>
          <span className="text-[10px] text-muted-foreground/70">t/s</span>
        </>
      ) : (
        <span className="tabular-nums text-muted-foreground/70">– t/s</span>
      )}
      <span className={INNER_SEP_CLASS} aria-hidden="true" />
      <span className="text-muted-foreground/70">{tx(intl, "usageStatusBar.ttftShort")}</span>
      <span className={`tabular-nums ${TONE_TEXT_CLASS[f.ttftTone]}`}>
        {f.ttftMs !== null ? ttftText : "–"}
      </span>
      <span className={INNER_SEP_CLASS} aria-hidden="true" />
      <Database className={ICON_CLASS} aria-hidden="true" />
      <span
        className={`tabular-nums ${TONE_TEXT_CLASS[f.cacheTone]}`}
        data-testid="usage-status-bar-cache"
      >
        {f.cacheHitRate !== null ? cacheText : "–"}
      </span>
      {stallText ? (
        <>
          <span className={INNER_SEP_CLASS} aria-hidden="true" />
          <span className="text-[10px] text-muted-foreground/70" data-testid="usage-status-bar-stale">
            {stallText}
          </span>
        </>
      ) : null}
      <ItemTip text={buildFirstTooltip(intl, locale, model, now)} />
    </span>
  );
}

function ContextStatusItem({
  model,
  locale,
  intl,
}: {
  model: UsageStatusBarModel;
  locale: string;
  intl: IntlInstance;
}) {
  const c = model.context;
  const toneClass = TONE_TEXT_CLASS[c.tone];
  const percentText = formatContextPercent(c.percent);
  const barWidth = c.percent !== null ? Math.min(100, Math.max(0, c.percent)) : 0;
  const ariaLabel = tx(intl, "usageStatusBar.ariaContext", {
    percent: c.percent !== null ? percentText : "–",
  });
  return (
    <span
      className={ITEM_CLASS}
      tabIndex={0}
      aria-label={ariaLabel}
      data-testid="usage-status-bar-context"
      data-tone={c.tone}
      data-exceeded={c.exceeded ? "true" : undefined}
    >
      {c.exceeded ? (
        <CircleAlert className={`size-3 shrink-0 ${toneClass}`} aria-hidden="true" />
      ) : null}
      {c.percent !== null ? (
        <span
          className="inline-block h-1 w-[38px] shrink-0 overflow-hidden rounded-full bg-foreground/10"
          aria-hidden="true"
        >
          <i
            className={`block h-full rounded-full bg-current ${toneClass}`}
            style={{ width: `${barWidth.toFixed(1)}%` }}
          />
        </span>
      ) : null}
      <span className={`font-bold tabular-nums ${toneClass}`}>{percentText}</span>
      <ItemTip text={buildContextTooltip(intl, locale, model)} />
    </span>
  );
}

function SessionStatusItem({
  model,
  locale,
  intl,
}: {
  model: UsageStatusBarModel;
  locale: string;
  intl: IntlInstance;
}) {
  const s = model.session;
  const tokensText = formatCompactUsageNumber(locale, s.tokens);
  const turns = s.turns ?? 0;
  const cachePct = formatInlineCachePercent(s.cacheReadTokens, s.inputTokens);
  const ariaLabel = tx(intl, "usageStatusBar.ariaSession", {
    tokens: s.tokens !== null ? tokensText : "–",
    turns,
    tools: s.toolCalls,
  });
  return (
    <span
      className={ITEM_CLASS}
      tabIndex={0}
      aria-label={ariaLabel}
      data-testid="usage-status-bar-session"
    >
      <MessageSquare className={ICON_CLASS} aria-hidden="true" />
      <span className="font-semibold tabular-nums text-foreground">
        {s.tokens !== null ? tokensText : "–"}
      </span>
      {cachePct ? <span className="tabular-nums text-muted-foreground/70">{cachePct}</span> : null}
      <span className="tabular-nums text-muted-foreground/70">
        {tx(intl, "usageStatusBar.turnsShort", { count: turns })}
      </span>
      <span className={INNER_SEP_CLASS} aria-hidden="true" />
      <Wrench className={ICON_CLASS} aria-hidden="true" />
      <span className="tabular-nums text-muted-foreground/70">
        {tx(intl, "usageStatusBar.toolCallsShort", { count: s.toolCalls })}
      </span>
      <ItemTip text={buildSessionTooltip(intl, locale, model)} />
    </span>
  );
}

function ErrorsStatusItem({
  model,
  intl,
}: {
  model: UsageStatusBarModel;
  intl: IntlInstance;
}) {
  const e = model.errors;
  const ariaLabel = tx(intl, "usageStatusBar.ariaErrors", { count: e.total });
  return (
    <span
      className={ITEM_CLASS}
      tabIndex={0}
      aria-label={ariaLabel}
      data-testid="usage-status-bar-errors"
      data-tone={e.total > 0 ? "hot" : "dim"}
    >
      <CircleAlert
        className={`size-3 shrink-0 ${e.total > 0 ? "text-destructive" : "opacity-80"}`}
        aria-hidden="true"
      />
      <span
        className={
          e.total > 0
            ? "inline-flex items-center rounded-full bg-destructive/15 px-1.5 font-semibold tabular-nums text-destructive"
            : "tabular-nums text-muted-foreground/70"
        }
      >
        {e.total}
      </span>
      <ItemTip text={buildErrorsTooltip(intl, model)} />
    </span>
  );
}

function TodayStatusItem({
  model,
  locale,
  intl,
}: {
  model: UsageStatusBarModel;
  locale: string;
  intl: IntlInstance;
}) {
  const t = model.today;
  const tokensText = formatCompactUsageNumber(locale, t.totalTokens);
  const ariaLabel = tx(intl, "usageStatusBar.ariaToday", {
    tokens: t.totalTokens !== null ? tokensText : "–",
  });
  return (
    <span
      className={ITEM_CLASS}
      tabIndex={0}
      aria-label={ariaLabel}
      data-testid="usage-status-bar-today"
    >
      <CalendarDays className={ICON_CLASS} aria-hidden="true" />
      <span className="font-semibold tabular-nums text-foreground">
        {t.totalTokens !== null ? tokensText : "–"}
      </span>
      <ItemTip text={buildTodayTooltip(intl, locale, model)} />
    </span>
  );
}

/**
 * 纯展示视图：所有事实由 model 注入，便于在无 Provider 的环境下直接渲染测试。
 * 形态与参考插件一致：紧凑胶囊条，固定五项从左到右（速度·首字·缓存 / 上下文 /
 * 会话累计 / 会话错误 / 今日合计），等宽数字，悬停显示明细。
 * 禁用时整条不出现；新会话尚无数据时仍显示五项占位（0 / –），不会整条消失。
 */
export function UsageStatusBarView({
  model,
  enabled,
  locale,
  now,
  intl,
  display,
}: UsageStatusBarViewProps) {
  if (!enabled) return null;
  const visible = display ?? DEFAULT_USAGE_STATUS_BAR_DISPLAY;
  const items: ReactNode[] = [];
  const push = (key: string, node: ReactNode) => {
    if (items.length > 0) {
      items.push(<span key={`sep-${key}`} className={OUTER_SEP_CLASS} aria-hidden="true" />);
    }
    items.push(<span key={key} className="contents">{node}</span>);
  };
  if (visible.speed) {
    push("first", <FirstStatusItem model={model} locale={locale} now={now} intl={intl} />);
  }
  if (visible.context) {
    push("context", <ContextStatusItem model={model} locale={locale} intl={intl} />);
  }
  if (visible.session) {
    push("session", <SessionStatusItem model={model} locale={locale} intl={intl} />);
  }
  if (visible.errors) {
    push("errors", <ErrorsStatusItem model={model} intl={intl} />);
  }
  if (visible.today) {
    push("today", <TodayStatusItem model={model} locale={locale} intl={intl} />);
  }
  const allHidden = !hasVisibleUsageStatusBarItem(visible);

  return (
    <div
      data-testid="usage-status-bar"
      className="relative mt-1.5 flex w-full min-w-0 justify-center px-1"
    >
      <div className="inline-flex max-w-full min-w-0 flex-wrap items-center justify-center gap-0.5 rounded-[9px] border border-border bg-card/85 px-1.5 py-0.5 font-mono text-[11px] leading-4 text-muted-foreground shadow-sm backdrop-blur-md select-none">
        {allHidden ? (
          <span className="px-1.5 py-0.5 text-muted-foreground/70">
            {tx(intl, "usageStatusBar.allItemsHidden")}
          </span>
        ) : (
          items
        )}
      </div>
    </div>
  );
}

function useIdleClock(active: boolean): number {
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => {
    setNow(Date.now());
    if (active) return;
    // 只刷新相对时间的展示刻度，不触发任何接口或数据库读取。
    const timer = window.setInterval(() => setNow(Date.now()), 60_000);
    return () => window.clearInterval(timer);
  }, [active]);

  return now;
}

function createIntlForLocale(locale: "zh-CN" | "en-US"): IntlInstance {
  const messages = LOCALE_MESSAGES[locale];
  return {
    formatMessage(descriptor, values) {
      let message = messages[descriptor.id] ?? descriptor.id;
      if (values) {
        for (const [key, value] of Object.entries(values)) {
          message = message.replaceAll(`{${key}}`, String(value));
        }
      }
      return message;
    },
  };
}

function resolveStatusBarLanguage(
  language: UsageStatusBarLanguage,
  appLocale: string,
  appIntl: IntlInstance,
): { locale: string; intl: IntlInstance } {
  if (language === "zh") return { locale: "zh-CN", intl: createIntlForLocale("zh-CN") };
  if (language === "en") return { locale: "en-US", intl: createIntlForLocale("en-US") };
  return { locale: appLocale, intl: appIntl };
}

function UsageStatusBarContent({
  snapshot,
  sessionId,
  workspacePath,
  workspaceIdentity,
}: UsageStatusBarProps) {
  const { intl: appIntl, locale: appLocale } = useWitCodeIntl();
  const display = useWitCodeStore((state) => state.usageStatusBarDisplay);
  const contextWindowOverride = useWitCodeStore((state) => state.usageStatusBarContextWindow);
  const language = useWitCodeStore((state) => state.usageStatusBarLanguage);

  const { intl, locale } = useMemo(
    () => resolveStatusBarLanguage(language, appLocale, appIntl),
    [language, appLocale, appIntl],
  );

  const { snapshot: todaySnapshot, refresh: refreshUsageStats } = useAppUsageStats("today");
  const today = useMemo<UsageStatusBarTodayInput | null>(() => {
    if (!todaySnapshot) return null;
    return { summary: todaySnapshot.summary };
  }, [todaySnapshot]);

  const { model, completionKey } = useLiveTokenUsage({
    snapshot,
    sessionId,
    workspacePath,
    workspaceIdentity,
    today,
    contextWindowOverride,
  });
  const now = useIdleClock(model.active);

  // 每个模型请求完成 / 轮次状态变化时刷新今日合计（不做空闲轮询）。
  const statsKey = `${sessionId ?? ""}\0${completionKey}`;
  const previousStatsKeyRef = useRef(statsKey);
  useEffect(() => {
    if (previousStatsKeyRef.current === statsKey) return;
    previousStatsKeyRef.current = statsKey;
    if (completionKey) void refreshUsageStats();
  }, [completionKey, statsKey, refreshUsageStats]);

  return (
    <UsageStatusBarView
      model={model}
      enabled
      locale={locale}
      now={now}
      intl={intl}
      display={display}
    />
  );
}

/**
 * 输入框正下方的用量状态条。开关/显示项/窗口/语言均为本地偏好（zustand + localStorage），
 * 设置入口在 设置 → 外观。
 */
export function UsageStatusBar(props: UsageStatusBarProps) {
  const enabled = useWitCodeStore((state) => state.usageStatusBarEnabled);
  if (!enabled || !props.snapshot) return null;
  return <UsageStatusBarContent {...props} />;
}
