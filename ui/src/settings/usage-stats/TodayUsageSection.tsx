import { Clock, Coins, Gauge, RefreshCcw, Repeat2, Send } from "lucide-react";
import { lazy, type ReactNode } from "react";
import type { AppUsageSnapshot } from "@witcode/shared";
import { Button } from "@/components/ui/button.js";
import { cn } from "@/components/lib/utils.js";
import { useWitCodeIntl, type IntlInstance } from "@/i18n/IntlProvider.js";
import { useAppUsageStats } from "@/hooks/useUsageStats.js";
import { UsageChartLoadBoundary } from "@/settings/usage-stats/UsageChartLoadBoundary.js";
import { UsageStatsErrorNotice } from "@/settings/usage-stats/UsageStatsErrorNotice.js";
import {
  deriveTodayActiveWindow,
  formatTodayHourLabel,
  hasTodayUsage,
  sumTodayRequestCounts,
} from "@/settings/usage-stats/todayUsageModel.js";
import { TodayUsageModelTable } from "@/settings/usage-stats/TodayUsageModelTable.js";
import { TodayUsageSessionTable } from "@/settings/usage-stats/TodayUsageSessionTable.js";
import {
  UsageEmptyState,
  UsageMetricCard,
  formatCompactNumber,
  formatPercent,
  formatSummaryCompactTokenUsage,
} from "@/settings/usage-stats/usageStatsUiParts.js";

// 与 AppUsagePanel 一致：Recharts 在模块初始化阶段会触发 decimal.js-light 校验，
// 图表必须按需加载，且由局部边界隔离失败，不能拖垮整个用量页。
const TodayUsageHourlyModelChart = lazy(() =>
  import("@/settings/usage-stats/TodayUsageHourlyModelChart.js").then((module) => ({
    default: module.TodayUsageHourlyModelChart,
  })),
);

export function TodayUsageSection() {
  const { intl, locale } = useWitCodeIntl();
  const { snapshot, loading, error, refresh } = useAppUsageStats("today");

  // 图表独立 lazy + 错误边界：图表加载/渲染失败只显示占位，模型与会话表格仍然可用。
  const chart =
    snapshot && hasTodayUsage(snapshot) ? (
      <UsageChartLoadBoundary
        scope="settings.usage.today-hourly-model-chart"
        resetKeys={[snapshot.generatedAt]}
        loadingDescription={intl.formatMessage({
          id: "settings.usage.today.loadingDescription",
        })}
      >
        <TodayUsageHourlyModelChart snapshot={snapshot} />
      </UsageChartLoadBoundary>
    ) : null;

  return (
    <TodayUsageSectionView
      snapshot={snapshot}
      loading={loading}
      error={error}
      chart={chart}
      intl={intl}
      locale={locale}
      onRefresh={refresh}
    />
  );
}

export interface TodayUsageSectionViewProps {
  snapshot: AppUsageSnapshot | null;
  loading: boolean;
  error: string | null;
  chart: ReactNode;
  intl: IntlInstance;
  locale: string;
  onRefresh?: () => void;
}

export function TodayUsageSectionView({
  snapshot,
  loading,
  error,
  chart,
  intl,
  locale,
  onRefresh,
}: TodayUsageSectionViewProps) {
  const hasData = hasTodayUsage(snapshot);

  return (
    <section data-testid="today-usage-section" className="space-y-4">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="min-w-0">
          <h2 className="text-ui-base font-medium text-foreground">
            {intl.formatMessage({ id: "settings.usage.today.title" })}
          </h2>
          <p className="mt-0.5 text-ui-base text-foreground-subtle">
            {intl.formatMessage({ id: "settings.usage.today.description" })}
          </p>
        </div>
        {onRefresh ? (
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-8 shrink-0 rounded-md bg-background"
            disabled={loading}
            onClick={() => {
              void onRefresh();
            }}
          >
            <RefreshCcw className={cn("size-3.5", loading && "animate-spin")} />
            {intl.formatMessage({ id: "settings.usage.refresh" })}
          </Button>
        ) : null}
      </div>

      {error ? <UsageStatsErrorNotice error={error} /> : null}

      {!snapshot ? (
        <UsageEmptyState
          title={intl.formatMessage({
            id: loading ? "settings.usage.loadingTitle" : "settings.usage.today.emptyTitle",
          })}
          description={intl.formatMessage({
            id: loading
              ? "settings.usage.today.loadingDescription"
              : "settings.usage.today.emptyDescription",
          })}
        />
      ) : !hasData ? (
        <UsageEmptyState
          title={intl.formatMessage({ id: "settings.usage.today.emptyTitle" })}
          description={intl.formatMessage({
            id: "settings.usage.today.emptyDescription",
          })}
        />
      ) : (
        <>
          <TodayUsageSummaryStrip snapshot={snapshot} intl={intl} locale={locale} />
          {chart}
          <div className="grid gap-4 xl:grid-cols-2">
            <TodayUsageModelTable models={snapshot.models} />
            <TodayUsageSessionTable sessions={snapshot.sessions} />
          </div>
        </>
      )}
    </section>
  );
}

function TodayUsageSummaryStrip({
  snapshot,
  intl,
  locale,
}: {
  snapshot: AppUsageSnapshot;
  intl: IntlInstance;
  locale: string;
}) {
  const activeWindow = deriveTodayActiveWindow(snapshot.hourlyByModel);
  const requestCount = sumTodayRequestCounts(snapshot.models);

  const items: Array<{
    icon: typeof Coins;
    label: string;
    value: string;
    helper?: string;
  }> = [
    {
      icon: Coins,
      label: intl.formatMessage({ id: "settings.usage.today.totalTokens" }),
      value: formatSummaryCompactTokenUsage(locale, snapshot.summary.totalTokens),
    },
    {
      icon: Send,
      label: intl.formatMessage({ id: "settings.usage.today.requests" }),
      value: formatCompactNumber(locale, requestCount),
    },
    {
      icon: Repeat2,
      label: intl.formatMessage({ id: "settings.usage.today.turns" }),
      value: formatCompactNumber(locale, snapshot.summary.totalTurns),
    },
    {
      icon: Gauge,
      label: intl.formatMessage({ id: "settings.usage.today.cacheHitRate" }),
      value: formatPercent(locale, snapshot.summary.cacheHitRate),
    },
    {
      icon: Clock,
      label: intl.formatMessage({ id: "settings.usage.today.activeWindow" }),
      value: activeWindow
        ? `${formatTodayHourLabel(locale, activeWindow.startHour)} – ${formatTodayHourLabel(locale, activeWindow.endHour)}`
        : "--",
      helper: activeWindow
        ? intl.formatMessage(
            { id: "settings.usage.today.activeHoursValue" },
            { count: formatCompactNumber(locale, activeWindow.activeHours) },
          )
        : intl.formatMessage({ id: "settings.usage.today.noActivity" }),
    },
  ];

  return (
    <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-5">
      {items.map((item) => (
        <UsageMetricCard
          key={item.label}
          icon={item.icon}
          label={item.label}
          value={item.value}
          helper={item.helper}
          valueSize="base"
        />
      ))}
    </div>
  );
}

