import { type ComponentProps, useCallback, useMemo } from "react";
import { Bar, BarChart, CartesianGrid, XAxis, YAxis } from "recharts";
import type { AppUsageSnapshot } from "@witcode/shared";
import {
  ChartContainer,
  ChartTooltip,
  ChartTooltipContent,
  type ChartConfig,
} from "@/components/ui/chart.js";
import { useWitCodeIntl } from "@/i18n/IntlProvider.js";
import { getAppUsageModelChartColor } from "@/settings/usage-stats/appUsageChartPalette.js";
import {
  TODAY_OTHER_MODEL_KEY,
  buildTodayHourlyChartSeries,
  formatTodayHourLabel,
  type TodayHourlyChartRow,
} from "@/settings/usage-stats/todayUsageModel.js";
import {
  UsageEmptyState,
  formatCompactTokenUsage,
  resolveModelLabel,
} from "@/settings/usage-stats/usageStatsUiParts.js";

const TODAY_CHART_MARGIN = { top: 8, right: 16, left: 16 } as const;
const HOUR_TICK_INTERVAL = 2;

type ChartTooltipContentProps = ComponentProps<typeof ChartTooltipContent>;

function filterZeroTooltipPayload<T extends { value?: unknown }>(
  payload: readonly T[] | undefined,
): T[] {
  // 堆叠柱的 tooltip payload 包含全部模型序列；0 值模型没有可见柱体，
  // 继续展示会让用户误以为该小时有对应模型用量。
  return (payload ?? []).filter((item) => {
    const value = typeof item.value === "number" ? item.value : Number(item.value);
    return Number.isFinite(value) && value > 0;
  });
}

function TodayHourlyTooltipContent(props: ChartTooltipContentProps) {
  const filteredPayload = useMemo(
    () => filterZeroTooltipPayload(props.payload),
    [props.payload],
  );
  if (!props.active || filteredPayload.length === 0) {
    return null;
  }
  return <ChartTooltipContent {...props} payload={filteredPayload} />;
}

export function TodayUsageHourlyModelChart({ snapshot }: { snapshot: AppUsageSnapshot }) {
  const { intl, locale } = useWitCodeIntl();
  const hourlyByModel = snapshot.hourlyByModel;
  const series = useMemo(
    // Recharts 会把 data/config 镜像到内部 store，稳定派生结果避免设置页刷新时重复派发。
    () => buildTodayHourlyChartSeries(hourlyByModel),
    [hourlyByModel],
  );
  const chartConfig = useMemo(() => {
    const config: ChartConfig = series.modelKeys.reduce<ChartConfig>((result, model, index) => {
      result[model.key] = {
        label: resolveModelLabel(intl, model.modelId),
        color: getAppUsageModelChartColor(index),
      };
      return result;
    }, {});
    if (series.hasOtherModels) {
      config[TODAY_OTHER_MODEL_KEY] = {
        label: intl.formatMessage({ id: "settings.usage.modelChart.other" }),
        color: getAppUsageModelChartColor(series.modelKeys.length),
      };
    }
    return config;
  }, [intl, series.hasOtherModels, series.modelKeys]);

  const tokenUnit = intl.formatMessage({ id: "settings.usage.tokenUnit" });
  const formatTooltipLabel = useCallback(
    (_: unknown, payload: readonly { payload?: unknown }[]) => {
      const row = payload[0]?.payload as TodayHourlyChartRow | undefined;
      const hour = typeof row?.hour === "number" ? row.hour : 0;
      const total = typeof row?.totalTokens === "number" ? row.totalTokens : 0;
      return `${formatTodayHourLabel(locale, hour)} - ${formatCompactTokenUsage(locale, total)} ${tokenUnit}`;
    },
    [locale, tokenUnit],
  );
  const formatTooltipItem = useCallback(
    (value: unknown, name: unknown, item: { color?: string }) => {
      const itemName = String(name);
      const label =
        chartConfig[itemName]?.label ??
        (itemName === TODAY_OTHER_MODEL_KEY ? itemName : resolveModelLabel(intl, itemName));
      const color = item.color ?? `var(--color-${itemName})`;
      return (
        <>
          <span
            className="size-2 shrink-0 self-center rounded-full"
            style={{ backgroundColor: color }}
          />
          <div className="flex flex-1 items-center justify-between gap-3">
            <span className="text-foreground-subtle">{label}</span>
            <span className="flex items-baseline gap-1 text-foreground">
              <span className="font-mono font-medium tabular-nums">
                {formatCompactTokenUsage(locale, Number(value))}
              </span>
              <span className="text-foreground-subtle">{tokenUnit}</span>
            </span>
          </div>
        </>
      );
    },
    [chartConfig, intl, locale, tokenUnit],
  );
  const tooltipContent = useMemo(
    () => (
      <TodayHourlyTooltipContent
        indicator="dot"
        labelFormatter={formatTooltipLabel}
        formatter={formatTooltipItem}
      />
    ),
    [formatTooltipItem, formatTooltipLabel],
  );

  return (
    <section className="space-y-3 rounded-xl bg-surface p-4">
      <h3 className="text-ui-base font-medium text-foreground">
        {intl.formatMessage({ id: "settings.usage.today.hourlyChartTitle" })}
      </h3>
      {!series.hasData ? (
        <UsageEmptyState
          title={intl.formatMessage({ id: "settings.usage.today.emptyTitle" })}
          description={intl.formatMessage({
            id: "settings.usage.today.emptyDescription",
          })}
        />
      ) : (
        <div className="px-2 py-3">
          <div className="mb-3 flex flex-wrap items-center gap-x-3 gap-y-2" role="list">
            {series.modelKeys.map((model, index) => (
              <div
                key={model.key}
                className="flex min-w-0 items-center gap-2 text-ui-sm"
                role="listitem"
              >
                <span
                  className="size-2.5 shrink-0 rounded-sm"
                  style={{ backgroundColor: getAppUsageModelChartColor(index) }}
                />
                <span className="truncate text-foreground-subtle">
                  {resolveModelLabel(intl, model.modelId)}
                </span>
              </div>
            ))}
            {series.hasOtherModels ? (
              <div className="flex min-w-0 items-center gap-2 text-ui-sm" role="listitem">
                <span
                  className="size-2.5 shrink-0 rounded-sm"
                  style={{
                    backgroundColor: getAppUsageModelChartColor(series.modelKeys.length),
                  }}
                />
                <span className="truncate text-foreground-subtle">
                  {intl.formatMessage({ id: "settings.usage.modelChart.other" })}
                </span>
              </div>
            ) : null}
          </div>
          <ChartContainer config={chartConfig} className="h-60 w-full">
            <BarChart accessibilityLayer data={series.rows} margin={TODAY_CHART_MARGIN}>
              <CartesianGrid vertical={false} strokeDasharray="3 3" />
              <XAxis
                dataKey="hour"
                tickLine={false}
                axisLine={false}
                tickMargin={8}
                minTickGap={8}
                interval={HOUR_TICK_INTERVAL}
                tickFormatter={(hour) => formatTodayHourLabel(locale, Number(hour))}
              />
              <YAxis hide domain={[0, Math.max(1, series.maxStackedTokens)]} />
              <ChartTooltip cursor={false} content={tooltipContent} />
              {series.modelKeys.map((model) => (
                <Bar
                  key={model.key}
                  dataKey={model.key}
                  stackId="today"
                  fill={`var(--color-${model.key})`}
                />
              ))}
              {series.hasOtherModels ? (
                <Bar
                  dataKey={TODAY_OTHER_MODEL_KEY}
                  stackId="today"
                  fill={`var(--color-${TODAY_OTHER_MODEL_KEY})`}
                />
              ) : null}
            </BarChart>
          </ChartContainer>
        </div>
      )}
    </section>
  );
}